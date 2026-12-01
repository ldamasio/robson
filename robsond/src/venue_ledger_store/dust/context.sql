-- ADR-0056 step 8l-6c: the facts of one balance-account leg that the dust close writer decides on (8l PLAN-r4 §4.3,
-- §6.1; v16 §3.7.2, §3.7.4, §3.8.3). One read-only statement, run after the writer locked the tenant's accounting
-- rows, which every writer of these facts bumps first. $1 tenant, $2 venue, $3 scope, $4 symbol, $5 position,
-- $6 the base asset (a buy's commission), $7 the quote asset (a sell's), $8 the caller's mark and $9 the venue's
-- current minNotional (both NULL without an envelope).
--
-- Always one row. Amounts are exact NUMERIC: D = Q - B - X, R = X - consumed_cum, W = D + R; AF = t x (1 - gap),
-- the price is max(mark, AF), and a write-off is unsellable when R x price x (1 - m) < the persisted minNotional; the
-- leg's loss including the write-off is C + its sells' quote commissions - their proceeds, within a when <= a.
-- Every leg-month net is at most C + fees + proceeds in magnitude, so net_bounded (that sum within Decimal's maximum
-- less one unit) keeps 8l-6a's floored net representable. Scaling by 0.0001 multiplies exactly; nothing divides. The current entry is the leg's entry order of its current
-- admission (8l-6b's reader needs exactly one, with a fill). Only the leg's own orders (its tenant, venue, scope,
-- symbol and position, owner 'leg') and their fills (the order's full key and the tenant) are read.
WITH leg AS MATERIALIZED (
    SELECT l.position_id, l.admission_intent_id, l.cohort_month, l.recovery_state, l.closed_at, l.consumed_cum,
           l.gross_qty, l.base_commission, l.base_commission_final, l.executable_qty, l.acquisition_cost,
           l.gross_qty - l.base_commission - l.executable_qty AS dust,
           l.executable_qty - l.consumed_cum AS remainder,
           l.target_trigger * (1 - a.gap_bps * 0.0001) AS adverse_fill,
           a.admission_charge, a.min_notional, a.notional_margin_bps
    FROM public.balance_legs l
    JOIN public.balance_leg_admissions a ON a.entry_intent_id = l.admission_intent_id
    WHERE (l.position_id, l.tenant_id, l.venue_id, l.account_scope, l.symbol) = ($5, $1, $2, $3, $4)
), orders AS MATERIALIZED (
    SELECT o.venue_id, o.account_scope, o.symbol, o.exchange_order_id, o.side, o.kind, o.phase, o.fills_complete,
           o.kind = 'entry' AND o.intent_id = (SELECT g.admission_intent_id FROM leg g) AS current_entry
    FROM public.venue_orders o
    WHERE (o.tenant_id, o.venue_id, o.account_scope, o.symbol, o.position_id, o.owner) = ($1, $2, $3, $4, $5, 'leg')
), fills AS MATERIALIZED (
    SELECT o.side, o.kind IN ('stop', 'sell') AS sell, o.current_entry, t.trade_time, t.qty, t.price, t.commission, t.commission_asset
    FROM orders o
    JOIN public.order_fills t ON (t.venue_id, t.account_scope, t.symbol, t.exchange_order_id, t.tenant_id)
                               = (o.venue_id, o.account_scope, o.symbol, o.exchange_order_id, $1)
), sold AS (
    SELECT coalesce(sum(f.qty), 0) AS qty, coalesce(sum(f.qty * f.price), 0) AS proceeds,
           coalesce(sum(f.commission), 0) AS fees
    FROM fills f WHERE f.sell
), priced AS (
    SELECT g.*, greatest($8::NUMERIC, g.adverse_fill) AS price, (SELECT max(f.trade_time) FROM fills f) AS last_fill_at
    FROM leg g
)
SELECT
    EXISTS (SELECT 1 FROM public.accounting_state s WHERE (s.tenant_id, s.venue_id) = ($1, $2)) AS venue_known,
    g.position_id IS NOT NULL AS found,
    g.gross_qty IS NOT NULL AS partitioned,
    g.gross_qty > 0 AND g.acquisition_cost > 0 AS positive,
    g.cohort_month IS NOT NULL AS cohort,
    coalesce(g.base_commission_final, false) AS fee_final,
    g.recovery_state,
    g.closed_at,
    (SELECT count(*) FROM orders o WHERE o.current_entry) AS entry_orders,
    EXISTS (SELECT 1 FROM fills f WHERE f.current_entry) AS entry_filled,
    EXISTS (SELECT 1 FROM orders o WHERE o.phase <> 'terminal') AS order_open,
    EXISTS (SELECT 1 FROM orders o WHERE NOT o.fills_complete) AS incomplete,
    EXISTS (SELECT 1 FROM fills f
            WHERE f.commission_asset IS DISTINCT FROM CASE f.side WHEN 'BUY' THEN $6 ELSE $7 END) AS odd_asset,
    EXISTS (SELECT 1 FROM public.order_intents i
            WHERE (i.tenant_id, i.venue_id, i.account_scope, i.position_id) = ($1, $2, $3, $5) AND i.kind <> 'cancel'
              AND NOT i.not_sent AND i.venue_outcome IS DISTINCT FROM 'rejected'
              AND NOT EXISTS (SELECT 1 FROM public.venue_orders o
                              WHERE o.intent_id = i.intent_id AND o.owner = 'leg'
                                AND (o.tenant_id, o.venue_id, o.account_scope, o.position_id)
                                    = (i.tenant_id, i.venue_id, i.account_scope, i.position_id))) AS unrowed_intent,
    EXISTS (SELECT 1 FROM public.stream_suspensions s
            WHERE (s.tenant_id, s.stream_key) = ($1, 'position:' || $5::text) AND s.cleared_at IS NULL) AS suspended,
    g.consumed_cum > g.executable_qty AS deficit,
    g.consumed_cum IS DISTINCT FROM (SELECT qty FROM sold) AS sold_mismatch,
    g.acquisition_cost + (SELECT fees FROM sold) + (SELECT proceeds FROM sold)
        <= 79228162514264337593543950334 AS net_bounded,
    g.last_fill_at,
    g.executable_qty::TEXT AS executable,
    g.consumed_cum::TEXT AS consumed,
    g.base_commission::TEXT AS base_fee,
    g.dust::TEXT AS entry_dust,
    g.remainder::TEXT AS write_off,
    (g.dust + g.remainder)::TEXT AS pooled,
    $9::NUMERIC = g.min_notional AS min_unchanged,
    g.min_notional::TEXT AS min_notional,
    g.price::TEXT AS price,
    ledger_amount_fits(g.price) AS price_fits,
    g.remainder * g.price * (1 - g.notional_margin_bps * 0.0001) < g.min_notional AS unsellable,
    g.acquisition_cost + (SELECT fees FROM sold) - (SELECT proceeds FROM sold) <= g.admission_charge AS within_charge,
    d.position_id IS NOT NULL AS dust_row,
    d.close_at AS dust_close_at,
    d.min_notional::TEXT AS dust_min_notional,
    d.write_off_price::TEXT AS dust_price,
    d.close_clock_verdict AS dust_verdict,
    (d.entry_dust, d.write_off, d.pooled, d.last_fill_at, d.close_at, d.close_clock_verdict)
        IS NOT DISTINCT FROM (g.dust, g.remainder, g.dust + g.remainder, g.last_fill_at, g.closed_at, 'valid') AS replays
FROM (SELECT 1) AS one
LEFT JOIN priced g ON true
LEFT JOIN public.dust_ledger d ON (d.position_id, d.tenant_id, d.venue_id, d.account_scope, d.symbol)
                                 = (g.position_id, $1, $2, $3, $4)
