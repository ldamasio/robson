-- ADR-0056 step 8l-6b: the economic facts of a balance-account venue's legs of cohort month M (8l PLAN-r4 §6.1;
-- v16 C7, §3.7.2), the input of 8l-6a's E1-E4. One read-only statement on the caller's connection; it takes no row
-- lock. $1 tenant, $2 venue, $3 M as its first day, $4/$5 per symbol the quote asset a sell's commission carries.
--
-- One row: the transaction's isolation (the net is an answer only inside the caller's snapshot that also read 8l-2's
-- barrier); whether the venue has its accounting row (an unknown venue has no answer, never an empty cohort); and,
-- by position, every leg of the venue with cohort_month = M with:
--   its partition Q, C, B, finality and X as exact decimal text (each column fits a ledger amount, M36);
--   its entry orders of the current admission: their count, fill completeness, whether every one is terminal with
--   nothing executed, and the last fill's venue time (the date of E1 + E2);
--   every fill of its stop and sell orders, their fill completeness, and whether every commission is in the
--   symbol's quote asset;
--   whether it is closed, and its dust row with whether D is the partition's Q - B - X (exact NUMERIC).
-- Only the leg's own orders count: owner 'leg', of its tenant, venue, scope, symbol and position. A symbol listed
-- twice makes the quote lookup fail, which is no answer. The venue's own order times are never selected (source
-- guard `cohort_facts_never_select_venue_times`).
WITH legs AS MATERIALIZED (
    SELECT l.position_id, l.account_scope, l.symbol, l.admission_intent_id, l.closed_at IS NOT NULL AS closed,
        CASE WHEN l.gross_qty IS NOT NULL THEN jsonb_build_object('gross', l.gross_qty::TEXT,
            'cost', l.acquisition_cost::TEXT, 'base_fee', l.base_commission::TEXT,
            'base_fee_final', l.base_commission_final, 'executable', l.executable_qty::TEXT) END AS partition,
        l.gross_qty - l.base_commission - l.executable_qty AS dust,
        (SELECT a.quote FROM unnest($4::TEXT[], $5::TEXT[]) AS a(symbol, quote) WHERE a.symbol = l.symbol) AS quote
    FROM public.balance_legs l
    WHERE (l.tenant_id, l.venue_id, l.cohort_month) = ($1, $2, $3::DATE)
), orders AS MATERIALIZED (
    SELECT g.position_id, o.kind = 'entry' AS entry, o.fills_complete,
        o.phase = 'terminal' AND o.executed_cum = 0 AS unexecuted, o.venue_id, o.account_scope, o.symbol,
        o.exchange_order_id
    FROM legs g
    JOIN public.venue_orders o ON (o.tenant_id, o.venue_id, o.account_scope, o.symbol, o.position_id, o.owner)
        = ($1, $2, g.account_scope, g.symbol, g.position_id, 'leg')
    WHERE o.kind IN ('stop', 'sell') OR (o.kind = 'entry' AND o.intent_id = g.admission_intent_id)
), fills AS MATERIALIZED (
    SELECT o.position_id, o.entry, t.trade_time, t.trade_id, t.qty, t.price, t.commission, t.commission_asset
    FROM orders o
    JOIN public.order_fills t ON (t.venue_id, t.account_scope, t.symbol, t.exchange_order_id, t.tenant_id)
        = (o.venue_id, o.account_scope, o.symbol, o.exchange_order_id, $1)
)
SELECT current_setting('transaction_isolation') AS isolation,
    EXISTS (SELECT 1 FROM public.accounting_state a WHERE (a.tenant_id, a.venue_id) = ($1, $2)) AS venue_known,
    coalesce(jsonb_agg(jsonb_build_object('position_id', g.position_id, 'partition', g.partition,
        'entry_orders', e.orders, 'entry_complete', e.complete, 'entry_unexecuted', e.unexecuted,
        'entry_last_fill', e.last_fill,
        'sells', s.fills, 'sells_complete', c.complete, 'sell_assets_quote', s.quote,
        'closed', g.closed,
        'dust', CASE WHEN d.position_id IS NOT NULL THEN jsonb_build_object(
            'write_off', d.write_off::TEXT, 'close_at', d.close_at, 'verdict', d.close_clock_verdict,
            'pools_d', d.entry_dust IS NOT DISTINCT FROM g.dust) END)
        ORDER BY g.position_id), '[]') AS legs
FROM legs g
LEFT JOIN public.dust_ledger d ON (d.position_id, d.tenant_id, d.venue_id) = (g.position_id, $1, $2)
CROSS JOIN LATERAL (
    SELECT count(*) AS orders, coalesce(bool_and(o.fills_complete), true) AS complete,
        coalesce(bool_and(o.unexecuted), false) AS unexecuted,
        (SELECT max(f.trade_time) FROM fills f WHERE f.position_id = g.position_id AND f.entry) AS last_fill
    FROM orders o WHERE o.position_id = g.position_id AND o.entry) e
CROSS JOIN LATERAL (
    SELECT coalesce(bool_and(o.fills_complete), true) AS complete
    FROM orders o WHERE o.position_id = g.position_id AND NOT o.entry) c
CROSS JOIN LATERAL (
    SELECT coalesce(jsonb_agg(jsonb_build_object('trade_time', f.trade_time, 'qty', f.qty::TEXT,
            'price', f.price::TEXT, 'commission', f.commission::TEXT) ORDER BY f.trade_time, f.trade_id), '[]')
            AS fills,
        coalesce(bool_and(f.commission_asset IS NOT DISTINCT FROM g.quote), true) AS quote
    FROM fills f WHERE f.position_id = g.position_id AND NOT f.entry) s
