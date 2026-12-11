-- ADR-0056 step 8p-6 (C-3 §1.1): what month K's publication owes, read under the month's stream lock before any
-- transaction. One read-only statement; no row lock. $1 tenant, $2 venue, $3 the month as its first day, $4 its
-- year, $5 its number, $6 its system stream, $7 its reset's command id, $8 the prefix of its apply receipts'
-- names (`boundary_publication:<venue>:<YYYY-MM>:`).
--
-- No snapshot row gives no row. Otherwise one row: the snapshot's state, revision and effective basis, its
-- recorded reset and publication pointer, the reset revision's Σ D_B; the month's monthly_state tuple; the events
-- stored under the reset's command id and those bound to the recorded reset (first_reset_view.sql's lookup); the
-- stream's last two events, latest first, as {event_id, command_id, payload}; and whether the latest has its
-- apply receipt.
SELECT s.state, s.revision, s.effective_basis, s.reset_revision, s.reset_basis, s.published_revision,
       s.published_basis, r.downside_total AS reset_risk,
       m.boundary_reset_at AS month_reset_at, m.capital_base AS month_base, m.carried_risk AS month_risk,
       e.events, e.bound_ids, e.bound_at, t.tail, COALESCE(t.receipted, FALSE) AS receipted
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
CROSS JOIN LATERAL (
    SELECT jsonb_agg(jsonb_build_object('event_id', z.event_id, 'command_id', z.command_id,
                                        'payload', z.payload) ORDER BY z.seq DESC) AS tail,
           bool_or(z.latest AND EXISTS (
               SELECT 1 FROM public.projection_checkpoints c
               WHERE (c.projection_name, c.tenant_id, c.stream_key) = ($8 || z.event_id::TEXT, $1, $6)
           )) AS receipted
    FROM (
        SELECT x.event_id, x.seq, x.command_id, x.payload, row_number() OVER (ORDER BY x.seq DESC) = 1 AS latest
        FROM public.event_log x
        WHERE (x.tenant_id, x.stream_key) = ($1, $6)
        ORDER BY x.seq DESC
        LIMIT 2
    ) z
) t
WHERE (s.tenant_id, s.venue_id, s.month) = ($1, $2, $3)
