//! 8l-7a on PostgreSQL: a balance entry's strict commit bumps the accounting
//! version only from its budget decision's `v` (v16 §3.7.3 step 1). A moved
//! version refuses with nothing written; the entry's later outcome bumps
//! unconditionally.
use super::*;

async fn version(pool: &PgPool, tenant: Uuid) -> i64 {
    decision(pool, tenant).await.version
}

async fn intent_rows(pool: &PgPool, tenant: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM order_intents WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = "../migrations")]
#[ignore = "requires DATABASE_URL"]
async fn the_entry_commit_bumps_only_from_its_decision(pool: PgPool) {
    let tenant = Uuid::now_v7();
    seed_account(&pool, tenant, SPOT).await;
    let journal = journal_on(&pool, tenant, true, true, SPOT);
    let op = journal.begin_operation();
    op.scope(async {
        // At the decided version: it lands and the row is v + 1.
        let position = Uuid::now_v7();
        seed_route(&pool, tenant, position).await;
        let v = version(&pool, tenant).await;
        let landed = journal
            .open_balance_entry(
                IntentSpec { position_id: Some(position), ..spec("landed", IntentKind::Entry) },
                terms(position),
                decision(&pool, tenant).await,
            )
            .unwrap();
        journal.before_send(&landed, WriteClass::Strict).await.unwrap();
        assert_eq!(version(&pool, tenant).await, v + 1);
        assert_eq!(intent_rows(&pool, tenant).await, 1);

        // Another writer moves the version after the decision: refused, a
        // proven no-send, and nothing of the batch is written.
        let position = Uuid::now_v7();
        seed_route(&pool, tenant, position).await;
        let stale = journal
            .open_balance_entry(
                IntentSpec { position_id: Some(position), ..spec("stale", IntentKind::Entry) },
                terms(position),
                decision(&pool, tenant).await,
            )
            .unwrap();
        sqlx::query("UPDATE accounting_state SET version = version + 1 WHERE tenant_id = $1")
            .bind(tenant)
            .execute(&pool)
            .await
            .unwrap();
        let moved = version(&pool, tenant).await;
        let refused = journal.before_send(&stale, WriteClass::Strict).await;
        assert!(
            matches!(&refused, Err(SendRefusal::NotSent(why)) if why.contains("moved since the budget decision")),
            "{refused:?}"
        );
        assert_eq!(version(&pool, tenant).await, moved, "the refused commit bumped nothing");
        assert_eq!(intent_rows(&pool, tenant).await, 1, "no intent row of the refused entry");
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM balance_leg_admissions WHERE position_id = $1")
                .bind(position)
                .fetch_one(&pool)
                .await
                .unwrap(),
            0
        );

        // The landed entry's outcome after the version moved: unconditional.
        journal.finish_failed(&landed).await;
        assert_eq!(version(&pool, tenant).await, moved + 1);
        assert!(sqlx::query_scalar::<_, bool>("SELECT not_sent FROM order_intents WHERE intent_id = $1")
            .bind(landed.intent_id())
            .fetch_one(&pool)
            .await
            .unwrap());
    })
    .await;
}
