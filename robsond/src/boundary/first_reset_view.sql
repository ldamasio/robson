-- ADR-0056 step 8p-6: what month K's first reset owes (8p PLAN-r3 §6.6), read under the month's stream lock before
-- any transaction. One read-only statement; no row lock. $1 tenant, $2 venue, $3 the month as its first day, $4 its
-- year, $5 its number, $6 its system stream, $7 its reset's command id.
--
-- No snapshot row gives no row. Otherwise one row: the snapshot's state and revision, its recorded reset and
-- publication pointer, the reset revision's Σ D_B; the month's monthly_state row (reset time, base, carried risk);
-- and the events stored under the month's command id on its stream: how many, and those bound to the recorded
-- reset (a month_boundary_reset of this year and month carrying exactly reset_basis and that Σ D_B), each with its
-- id and the timestamp a reset writes as boundary_reset_at.
SELECT s.state, s.revision, s.reset_revision, s.reset_basis, s.published_revision, s.published_basis,
       r.downside_total AS reset_risk,
       m.boundary_reset_at AS month_reset_at, m.capital_base AS month_base, m.carried_risk AS month_risk,
       e.events, e.bound_ids, e.bound_at
FROM public.boundary_snapshots s
LEFT JOIN public.boundary_snapshot_revisions r
  ON (r.tenant_id, r.venue_id, r.month, r.revision) = (s.tenant_id, s.venue_id, s.month, s.reset_revision)
LEFT JOIN public.monthly_state m ON (m.year, m.month) = ($4, $5)
CROSS JOIN LATERAL (
    SELECT count(*) AS events,
           array_agg(y.event_id ORDER BY y.seq) FILTER (WHERE y.bound) AS bound_ids,
           array_agg(CASE WHEN y.bound THEN (y.payload->>'timestamp')::TIMESTAMPTZ END ORDER BY y.seq)
               FILTER (WHERE y.bound) AS bound_at
    FROM (
        SELECT x.event_id, x.seq, x.payload,
               (CASE WHEN x.event_type = 'month_boundary_reset' THEN
                    (x.payload->>'capital_base')::NUMERIC = s.reset_basis
                    AND (x.payload->>'carried_positions_risk')::NUMERIC = r.downside_total
                    AND (x.payload->>'year')::INT = $4 AND (x.payload->>'month')::INT = $5
                END) IS TRUE AS bound
        FROM public.event_log x
        WHERE (x.tenant_id, x.stream_key, x.command_id) = ($1, $6, $7)
    ) y
) e
WHERE (s.tenant_id, s.venue_id, s.month) = ($1, $2, $3)
