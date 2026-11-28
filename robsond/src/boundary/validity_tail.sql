SELECT a.month AS activation_month, a.basis AS activation_basis,
       s.state AS snapshot_state, s.effective_basis, s.reset_basis,
       s.reset_revision IS NOT NULL AND m.boundary_reset_at IS NOT NULL AS reset_landed,
       s.closed_by_correction_at IS NOT NULL AS correction_closed,
       s.anchor_id, s.anchor_as_of,
       coalesce((s.d_fills, s.d_flows, s.d_legs) = (d.fills, d.flows, d.legs), false) AS digest_matches,
       m.capital_base,
       coalesce(m.monthly_budget_model = 'net_from_start_non_expanding_v1', false)
           AND coalesce(g.budget_model = 'net_from_start_non_expanding_v1', false) AS model_ok,
       EXISTS (SELECT 1 FROM public.stream_suspensions h
               WHERE h.tenant_id = $1 AND h.month = $3 AND h.cleared_at IS NULL) AS suspended
FROM boundary_digest d
LEFT JOIN activation a ON true
LEFT JOIN snapshot s ON true
LEFT JOIN public.monthly_state m
  ON (m.year, m.month) = (extract(year FROM $3::date)::smallint, extract(month FROM $3::date)::smallint)
LEFT JOIN public.accounting_state g ON (g.tenant_id, g.venue_id) = ($1, $2)
