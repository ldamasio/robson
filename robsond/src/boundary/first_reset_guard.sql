-- 8p PLAN-r3 §6.6: lock only K's snapshot, and qualify its revision under
-- the accounting bump and the shared certificate key.
WITH locked AS (
    SELECT s.tenant_id, s.venue_id, s.as_of, s.state, s.revision,
           s.effective_basis, s.reset_revision, r.anchor_id, r.anchor_as_of,
           r.quote_b, r.downside_total, r.d_fills, r.d_flows, r.d_legs
    FROM public.boundary_snapshots s
    LEFT JOIN public.boundary_snapshot_revisions r
      ON (r.tenant_id, r.venue_id, r.month, r.revision) = (s.tenant_id, s.venue_id, s.month, s.revision)
    WHERE (s.tenant_id, s.venue_id, s.month) = ($1, $2, $3)
    FOR UPDATE OF s
), digest_scope AS (
    SELECT tenant_id, venue_id, as_of AS b, anchor_as_of AS anchor_cut FROM locked
)
