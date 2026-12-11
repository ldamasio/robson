-- ADR-0056 step 8l-6c: the close of one balance-account leg and its immutable dust row, in one statement after the
-- context read, the bump and the generation CAS. $1 tenant, $2 venue, $3 scope, $4 symbol, $5 position, $6 the
-- close's Robson time, $7..$9 its valid clock evidence (sample, wall and monotonic deltas), $10..$12 X, consumed_cum
-- and B as the context read them, $13 the venue time of the leg's last fill, $14 the persisted minNotional and $15
-- the price of a covered write-off (both NULL when R = 0). The leg closes only if it is still open and unchanged;
-- D, R and W come from that row, and a write-off without its evidence fails dust_ledger_covered_write_off.
WITH closed AS (
    UPDATE public.balance_legs l SET closed_at = $6
    WHERE (l.position_id, l.tenant_id, l.venue_id, l.account_scope, l.symbol) = ($5, $1, $2, $3, $4)
      AND l.closed_at IS NULL AND l.base_commission_final
      AND (l.executable_qty, l.consumed_cum, l.base_commission) = ($10::NUMERIC, $11::NUMERIC, $12::NUMERIC)
    RETURNING l.position_id, l.gross_qty - l.base_commission - l.executable_qty AS dust,
              l.executable_qty - l.consumed_cum AS remainder
)
INSERT INTO public.dust_ledger (position_id, tenant_id, venue_id, account_scope, symbol, entry_dust, write_off, pooled,
                                close_at, close_clock_sample_id, close_clock_wall_delta_ms, close_clock_mono_delta_ms,
                                close_clock_verdict, last_fill_at, loss_within_charge, unsellable_in_envelope,
                                min_notional, write_off_price)
SELECT c.position_id, $1, $2, $3, $4, c.dust, c.remainder, c.dust + c.remainder,
       $6, $7, $8, $9, 'valid', $13,
       CASE WHEN $14::NUMERIC IS NOT NULL THEN true END, CASE WHEN $15::NUMERIC IS NOT NULL THEN true END,
       $14::NUMERIC, $15::NUMERIC
FROM closed c
