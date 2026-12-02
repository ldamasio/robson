-- ADR-0056 step 8l-6d2: the facts that value a balance-account venue's open legs (8l PLAN-r4 §6.1; v16 §3.3.2,
-- §3.5.2, §3.7.3, §3.7.4, §3.8.3, §4.2), the input of robson-exec's `value_open_legs`, and the venue's written-off
-- pools. One read-only statement on the caller's connection; it takes no row lock. $1 tenant, $2 venue.
--
-- One row: the transaction's isolation (an answer only inside the caller's REPEATABLE READ snapshot, 8l-8); whether
-- the venue has its accounting row (an unknown venue has no answer, never an empty book); and
--   legs: at most 65 open legs of the tenant's venue, every scope and symbol, by position (65 refuses as the cap):
--     cohort, recovery state and target trigger; the partition Q, C and X and consumed_cum as exact decimal text
--     (each column fits a ledger amount, M36); the current admission's cost terms, reserve and charge; whether the
--     leg's own entry order of its current admission is terminal (an intent names at most one order,
--     idx_venue_orders_intent); whether the leg is proven never to have executed (8l-6d1's rule: no partition,
--     nothing consumed, that entry present, and every order of the leg terminal with nothing executed and no fill);
--     the trigger of at most 9 non-terminal stops of the leg (9 refuses as the cap);
--   pooled_open: open legs with a dust row (8l-6c writes both in one statement: a broken ledger);
--   unpooled_closed: closed legs without a dust row, except one proven never to have executed (8l-6d1's rule);
--   pools: per scope and symbol, at most 65 groups (65 refuses), the closed legs' Σ pooled (W_pool, v16 §3.7.4).
--     This is the one amount aggregated in SQL (closed legs only accumulate, so listing them would grow without
--     bound): PostgreSQL's NUMERIC sum is exact, and it is given only when a ledger amount holds it, otherwise NULL,
--     which refuses the read (never rounded).
-- Only a leg's own orders, fills and dust count: owner 'leg', on the leg's full key (position, tenant, venue, scope,
-- symbol). The venue's own order times are never selected.
WITH legs AS MATERIALIZED (
    SELECT l.position_id, l.tenant_id, l.venue_id, l.account_scope, l.symbol, l.admission_intent_id,
        l.gross_qty, l.consumed_cum, l.cohort_month, l.closed_at IS NOT NULL AS closed,
        EXISTS (SELECT 1 FROM public.dust_ledger d
            WHERE (d.position_id, d.tenant_id, d.venue_id, d.account_scope, d.symbol)
                = (l.position_id, l.tenant_id, l.venue_id, l.account_scope, l.symbol)) AS has_dust
    FROM public.balance_legs l
    WHERE (l.tenant_id, l.venue_id) = ($1, $2)
), proven AS MATERIALIZED (
    SELECT l.position_id,
        -- 8l-8a2 (DESIGN-r6 §2.4): the durable proven-unsent admission, the exact precondition balance_leg_admit
        -- (migration 36) requires to supersede it: never handed off, nothing acquired or consumed, no order of the
        -- position, its own admission intent not_sent with no outcome, uncertainty or disposition.
        (l.gross_qty IS NULL AND l.consumed_cum = 0 AND l.cohort_month IS NULL
            AND NOT EXISTS (SELECT 1 FROM public.venue_orders o WHERE o.position_id = l.position_id)
            AND EXISTS (SELECT 1 FROM public.order_intents i
                WHERE i.intent_id = l.admission_intent_id AND i.kind = 'entry' AND i.position_id = l.position_id
                    AND i.not_sent AND i.venue_outcome IS NULL AND i.uncertain_at IS NULL
                    AND i.disposition_kind IS NULL))
        OR (l.gross_qty IS NULL AND l.consumed_cum = 0
        AND EXISTS (SELECT 1 FROM public.venue_orders o
            WHERE (o.position_id, o.tenant_id, o.venue_id, o.account_scope, o.symbol, o.owner)
                    = (l.position_id, l.tenant_id, l.venue_id, l.account_scope, l.symbol, 'leg')
                AND o.kind = 'entry' AND o.intent_id = l.admission_intent_id)
        AND NOT EXISTS (SELECT 1 FROM public.venue_orders o
            WHERE (o.position_id, o.tenant_id, o.venue_id, o.account_scope, o.symbol, o.owner)
                    = (l.position_id, l.tenant_id, l.venue_id, l.account_scope, l.symbol, 'leg')
                AND (o.phase <> 'terminal' OR o.executed_cum <> 0
                    OR EXISTS (SELECT 1 FROM public.order_fills t
                        WHERE (t.venue_id, t.account_scope, t.symbol, t.exchange_order_id, t.tenant_id)
                            = (o.venue_id, o.account_scope, o.symbol, o.exchange_order_id, o.tenant_id)))))
            AS never_executed
    FROM legs l
    WHERE NOT l.closed OR NOT l.has_dust
), open_legs AS MATERIALIZED (
    SELECT l.*, p.never_executed
    FROM legs l JOIN proven p USING (position_id)
    WHERE NOT l.closed
    ORDER BY l.position_id
    LIMIT 65
), pools AS MATERIALIZED (
    SELECT l.account_scope, l.symbol, sum(d.pooled) AS w_pool
    FROM legs l
    JOIN public.dust_ledger d ON (d.position_id, d.tenant_id, d.venue_id, d.account_scope, d.symbol)
        = (l.position_id, l.tenant_id, l.venue_id, l.account_scope, l.symbol)
    WHERE l.closed
    GROUP BY l.account_scope, l.symbol
    ORDER BY l.account_scope, l.symbol
    LIMIT 65
)
SELECT current_setting('transaction_isolation') AS isolation,
    EXISTS (SELECT 1 FROM public.accounting_state s WHERE (s.tenant_id, s.venue_id) = ($1, $2)) AS venue_known,
    (SELECT coalesce(jsonb_agg(jsonb_build_object('position_id', l.position_id, 'symbol', l.symbol,
            'cohort_month', b.cohort_month, 'recovery_state', b.recovery_state,
            'target_trigger', b.target_trigger::TEXT,
            'partition', CASE WHEN b.gross_qty IS NOT NULL THEN jsonb_build_object('gross', b.gross_qty::TEXT,
                'cost', b.acquisition_cost::TEXT, 'executable', b.executable_qty::TEXT) END,
            'consumed', b.consumed_cum::TEXT,
            'terms', jsonb_build_object('taker_bps', a.taker_bps::TEXT, 'gap_bps', a.gap_bps::TEXT,
                'remainder_reserve', a.remainder_reserve::TEXT, 'admission_charge', a.admission_charge::TEXT),
            'entry_terminal', e.terminal IS TRUE, 'never_executed', l.never_executed IS TRUE,
            'stop_triggers', s.triggers) ORDER BY l.position_id), '[]')
        FROM open_legs l
        JOIN public.balance_legs b ON b.position_id = l.position_id
        JOIN public.balance_leg_admissions a ON a.entry_intent_id = b.admission_intent_id
        LEFT JOIN LATERAL (
            SELECT o.phase = 'terminal' AS terminal
            FROM public.venue_orders o
            WHERE (o.position_id, o.tenant_id, o.venue_id, o.account_scope, o.symbol, o.owner)
                    = (l.position_id, l.tenant_id, l.venue_id, l.account_scope, l.symbol, 'leg')
                AND o.kind = 'entry' AND o.intent_id = l.admission_intent_id) e ON TRUE
        CROSS JOIN LATERAL (
            SELECT coalesce(jsonb_agg(x.stop_price::TEXT ORDER BY x.exchange_order_id), '[]') AS triggers
            FROM (SELECT o.stop_price, o.exchange_order_id
                FROM public.venue_orders o
                WHERE (o.position_id, o.tenant_id, o.venue_id, o.account_scope, o.symbol, o.owner)
                        = (l.position_id, l.tenant_id, l.venue_id, l.account_scope, l.symbol, 'leg')
                    AND o.kind = 'stop' AND NOT o.terminal
                ORDER BY o.exchange_order_id
                LIMIT 9) x) s) AS legs,
    (SELECT count(*) FROM legs l WHERE NOT l.closed AND l.has_dust) AS pooled_open,
    (SELECT count(*) FROM legs l JOIN proven p USING (position_id)
        WHERE l.closed AND NOT l.has_dust AND p.never_executed IS NOT TRUE) AS unpooled_closed,
    (SELECT coalesce(jsonb_agg(jsonb_build_object('scope', p.account_scope, 'symbol', p.symbol, 'w_pool',
            CASE WHEN public.ledger_amount_fits(p.w_pool) THEN p.w_pool::TEXT END)
            ORDER BY p.account_scope, p.symbol), '[]')
        FROM pools p) AS pools
