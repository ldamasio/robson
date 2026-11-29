-- The current effective and halt bases, stored reset and the revision's
-- exact inputs. $1 tenant, $2 venue, $3 month, $4 the month's UTC boundary,
-- $5 the first reset's command, $6 its stream.
WITH activation AS (
    SELECT month, basis FROM public.activation_bases
    WHERE (tenant_id, venue_id, state) = ($1, $2, 'certified')
), snapshot AS (
    SELECT s.state, s.effective_basis, s.reset_revision, s.reset_basis,
           s.closed_by_correction_at, r.anchor_id, r.anchor_as_of, r.d_fills, r.d_flows, r.d_legs,
           reset.downside_total AS reset_risk
    FROM public.boundary_snapshots s
    LEFT JOIN public.boundary_snapshot_revisions r
      ON (r.tenant_id, r.venue_id, r.month, r.revision) = (s.tenant_id, s.venue_id, s.month, s.revision)
    LEFT JOIN public.boundary_snapshot_revisions reset
      ON (reset.tenant_id, reset.venue_id, reset.month, reset.revision) = (s.tenant_id, s.venue_id, s.month, s.reset_revision)
    WHERE (s.tenant_id, s.venue_id, s.month) = ($1, $2, $3)
), digest_scope AS (
    SELECT $1::uuid AS tenant_id, $2::text AS venue_id, $4::timestamptz AS b,
           (SELECT anchor_as_of FROM snapshot) AS anchor_cut
)
