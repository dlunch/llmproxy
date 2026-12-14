ALTER TABLE requests
    ADD COLUMN cached_tokens bigint CHECK (cached_tokens >= 0),
    ADD COLUMN cost_usd double precision CHECK (cost_usd >= 0);
CREATE OR REPLACE VIEW provider_statistics AS
SELECT p.account_id, p.id AS provider_id,
       count(r.id) AS request_count,
       count(r.id) FILTER (WHERE r.outcome = 'running') AS running_requests,
       count(r.id) FILTER (WHERE r.outcome = 'succeeded') AS succeeded_requests,
       count(r.id) FILTER (WHERE r.outcome = 'failed') AS failed_requests,
       count(r.id) FILTER (WHERE r.outcome = 'cancelled') AS cancelled_requests,
       count(r.id) FILTER (WHERE r.outcome = 'timed_out') AS timed_out_requests,
       count(r.id) FILTER (WHERE r.outcome = 'interrupted') AS interrupted_requests,
       sum(r.input_tokens) AS input_tokens,
       sum(r.output_tokens) AS output_tokens,
       count(r.id) FILTER (WHERE r.input_tokens IS NULL OR r.output_tokens IS NULL) AS missing_usage_requests,
       avg(extract(epoch FROM (r.finished_at - r.started_at)) * 1000)::double precision AS mean_latency_ms,
       max(r.started_at) AS last_request_at,
       sum(r.cached_tokens) AS cached_tokens,
       sum(r.cost_usd) AS cost_usd
FROM provider_instances p
LEFT JOIN requests r ON r.provider_id = p.id AND r.account_id = p.account_id
GROUP BY p.account_id, p.id;
