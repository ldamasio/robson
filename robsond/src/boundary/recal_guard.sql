-- ADR-0056 step 8p-6 (C-3 §1.2): the recalibration append's guard, after the accounting step. Locks K's snapshot
-- row, then the month's monthly_state row, both to COMMIT, and qualifies the current revision. $1 tenant, $2 venue,
-- $3 the month as its first day, $4 its year, $5 its number, $6 its system stream, $7 the apply receipt's name of
-- the pointer's recalibration (NULL with the pointer at the reset).
WITH locked AS (
    SELECT s.tenant_id, s.venue_id, s.as_of, s.state, s.revision, s.effective_basis, s.reset_revision,
           s.published_revision, s.published_basis, r.anchor_id, r.anchor_as_of, r.quote_b,
           r.downside_total, r.d_fills, r.d_flows, r.d_legs, r.evidence_hash
    FROM public.boundary_snapshots s
    LEFT JOIN public.boundary_snapshot_revisions r
      ON (r.tenant_id, r.venue_id, r.month, r.revision) = (s.tenant_id, s.venue_id, s.month, s.revision)
    WHERE (s.tenant_id, s.venue_id, s.month) = ($1, $2, $3)
    FOR UPDATE OF s
), month_row AS MATERIALIZED (
    SELECT m.boundary_reset_at, m.capital_base, m.carried_risk
    FROM public.monthly_state m
    WHERE (m.year, m.month) = ($4, $5)
    FOR UPDATE
), digest_scope AS (
    SELECT tenant_id, venue_id, as_of AS b, anchor_as_of AS anchor_cut FROM locked
)
