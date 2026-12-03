-- ADR-0056 step 8p-6 (C-3 §1.3): the recalibration apply's guard, after the accounting step. Locks K's snapshot
-- row FOR SHARE and the month's monthly_state row FOR UPDATE, both to COMMIT. $1 tenant, $2 venue, $3 the month as
-- its first day, $4 its year, $5 its number, $6 the recalibration's apply receipt name, $7 its system stream.
WITH snapshot_row AS MATERIALIZED (
    SELECT s.published_revision, s.published_basis, s.reset_revision
    FROM public.boundary_snapshots s
    WHERE (s.tenant_id, s.venue_id, s.month) = ($1, $2, $3)
    FOR SHARE
), month_row AS MATERIALIZED (
    SELECT m.boundary_reset_at, m.capital_base, m.carried_risk
    FROM public.monthly_state m
    WHERE (m.year, m.month) = ($4, $5)
    FOR UPDATE
)
SELECT sr.published_revision, sr.published_basis, sr.reset_revision,
       mr.boundary_reset_at AS month_reset_at, mr.capital_base AS month_base, mr.carried_risk AS month_risk,
       EXISTS (SELECT 1 FROM public.projection_checkpoints c
               WHERE (c.projection_name, c.tenant_id, c.stream_key) = ($6, $1, $7)) AS receipted,
       NOT EXISTS (SELECT 1 FROM public.stream_suspensions u
                   WHERE u.tenant_id = $1 AND u.stream_key = $7 AND u.cleared_at IS NULL) AS unsuspended
FROM snapshot_row sr
LEFT JOIN month_row mr ON TRUE
