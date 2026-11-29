-- The cutover certificate's generation (ADR-0056 step 8m-4, 8m PLAN-r4 §6.3).
-- Read in the report's snapshot. $1 tenant, $2 venue, $3 this process's gate
-- counter (its epoch is already stored on the run). This statement only reads.
WITH m AS (
    SELECT d::DATE AS month, d AT TIME ZONE 'UTC' AS since, (d + INTERVAL '1 month') AT TIME ZONE 'UTC' AS until
    FROM date_trunc('month', now() AT TIME ZONE 'UTC') AS d),
accounting AS (
    SELECT version, budget_model FROM public.accounting_state WHERE tenant_id = $1 AND venue_id = $2),
g AS (
    SELECT a.version AS v1, a.budget_model, jsonb_build_object(
        'schema_version', 1,
        'month', m.month,
        'g1', jsonb_build_object('version', a.version, 'budget_model', a.budget_model),
        'g2', (SELECT to_jsonb(s) FROM public.monthly_state s
            WHERE s.year = EXTRACT(YEAR FROM m.month) AND s.month = EXTRACT(MONTH FROM m.month)),
        'g3', jsonb_build_object(
            'position_events', (SELECT count(*) FROM public.event_log e
                WHERE e.tenant_id = $1 AND e.stream_key LIKE 'position:%'
                    AND (e.occurred_at >= m.since AND e.occurred_at < m.until
                        OR e.ingested_at >= m.since AND e.ingested_at < m.until)),
            'month_rows', (SELECT count(*) FROM public.positions_current p WHERE p.tenant_id = $1
                AND (p.entry_filled_at >= m.since AND p.entry_filled_at < m.until
                    OR p.closed_at >= m.since AND p.closed_at < m.until))),
        'g4', (SELECT count(*) FROM public.event_log e WHERE e.tenant_id = $1 AND e.stream_key LIKE 'system:%'
            AND e.ingested_at >= m.since AND e.ingested_at < m.until),
        'g5', (SELECT jsonb_build_object('row_count', count(*), 'latest_row_time', max(p.updated_at))
            FROM public.positions_current p WHERE p.tenant_id = $1),
        'g6', (SELECT jsonb_build_object('row_count', count(*), 'max_last_generation', max(last_generation),
                    'unreleased', count(*) FILTER (WHERE released_at IS NULL), 'gate_counter', $3::BIGINT)
            FROM public.recovery_incidents WHERE tenant_id = $1),
        'g7', (SELECT count(*) FROM public.funding_sagas
            WHERE tenant_id = $1 AND state NOT IN ('REFRESHED', 'FAILED'))) AS doc
    FROM m LEFT JOIN accounting a ON TRUE)
SELECT g.doc::TEXT AS generation, encode(sha256(convert_to(g.doc::TEXT, 'UTF8')), 'hex') AS generation_hash,
    g.v1, g.budget_model
FROM g
