-- PLAN-r3 §6.7. Include after a one-row digest_scope(tenant_id,venue_id,b,anchor_cut).
-- Keep the candidate-leg predicate aligned with venue_ledger_store/leg_facts.sql.
, digest_candidates AS (
    SELECT l.position_id, d.position_id IS NOT NULL AS has_dust
    FROM digest_scope s
    JOIN public.balance_legs l ON (l.tenant_id, l.venue_id) = (s.tenant_id, s.venue_id)
    JOIN public.balance_leg_admissions a ON a.entry_intent_id = l.admission_intent_id
    LEFT JOIN public.dust_ledger d ON d.position_id = l.position_id
    WHERE l.cohort_month < (s.b AT TIME ZONE 'UTC')::date
      AND (d.close_clock_verdict = 'valid' AND d.close_at <= s.b - INTERVAL '2 s'
           AND d.last_fill_at < s.b) IS NOT TRUE
), boundary_digest AS (
    SELECT
        (SELECT count(*)
         FROM public.venue_orders o
         JOIN public.order_fills f USING (venue_id, account_scope, symbol, exchange_order_id)
         WHERE (o.tenant_id, o.venue_id, o.owner) = (s.tenant_id, s.venue_id, 'leg')
           AND f.trade_time >= s.anchor_cut AND f.trade_time < s.b) AS fills,
        (SELECT count(*) FROM public.cash_attested_flows f
         WHERE (f.tenant_id, f.venue_id) = (s.tenant_id, s.venue_id)
           AND f.economic_date >= s.anchor_cut AND f.economic_date < s.b) AS flows,
        (SELECT count(*)
         FROM digest_candidates c JOIN public.venue_orders o USING (position_id)
         JOIN public.order_fills f USING (venue_id, account_scope, symbol, exchange_order_id)
         WHERE (o.tenant_id, o.venue_id) = (s.tenant_id, s.venue_id) AND f.trade_time < s.b)
        + (SELECT count(*) FROM digest_candidates WHERE has_dust) AS legs
    FROM digest_scope s
)
