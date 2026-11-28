-- ADR-0056 step 8p-5: the context of month K's completion (8p PLAN-r3 §6.5 step 3), on the caller's transaction,
-- which already holds the tenant's accounting rows and the certificate's shared key. One statement; it locks the
-- target snapshot row only (FOR UPDATE OF s). $1 tenant, $2 venue, $3 the month as its first day.
--
-- One row per certified activation basis of the venue (the partial unique index allows at most one; none gives one
-- row of NULLs): the snapshot's as_of B, state, revision and reopen_count; the accounting row's budget model; the
-- certified activation and its cutover anchor; revision n's stored mark (a recomputation reuses it); and A, the
-- latest observed anchor with as_of < B, as E(B) selects it (an anchor at exactly B counts from the next boundary),
-- with its kind and cutover. The caller qualifies every column; no snapshot row gives no row.
SELECT s.as_of, s.state, s.revision, s.reopen_count, a.budget_model,
       v.cutover_id, v.month AS activation_month, v.as_of AS activation_as_of, v.basis AS activation_basis,
       c.anchor_id AS cutover_anchor_id, c.as_of AS cutover_anchor_as_of,
       r.mark_price AS stored_mark,
       n.anchor_id, n.as_of AS anchor_as_of, n.kind AS anchor_kind, n.cutover_id AS anchor_cutover_id
FROM public.boundary_snapshots s
JOIN public.accounting_state a ON (a.tenant_id, a.venue_id) = (s.tenant_id, s.venue_id)
LEFT JOIN public.activation_bases v
  ON (v.tenant_id, v.venue_id, v.state) = (s.tenant_id, s.venue_id, 'certified')
LEFT JOIN public.cash_anchors c ON (c.tenant_id, c.venue_id, c.cutover_id) = (v.tenant_id, v.venue_id, v.cutover_id)
LEFT JOIN public.boundary_snapshot_revisions r
  ON (r.tenant_id, r.venue_id, r.month, r.revision) = (s.tenant_id, s.venue_id, s.month, s.revision)
LEFT JOIN LATERAL (
    SELECT x.anchor_id, x.as_of, x.kind, x.cutover_id FROM public.cash_anchors x
    WHERE (x.tenant_id, x.venue_id) = (s.tenant_id, s.venue_id) AND x.as_of < s.as_of
    ORDER BY x.as_of DESC LIMIT 1
) n ON true
WHERE (s.tenant_id, s.venue_id, s.month) = ($1, $2, $3)
FOR UPDATE OF s
