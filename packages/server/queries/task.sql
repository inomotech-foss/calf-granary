--! start_task
INSERT INTO task (kind, requested_by, state, attempts, worker, lease_expires_at)
VALUES (
    :kind::text,
    :requested_by::text,
    'running',
    1,
    :worker::text,
    now() + make_interval(secs => :lease_seconds::float8)
)
RETURNING id;

--! request_task : (id?)
INSERT INTO task (kind, requested_by)
SELECT :kind::text, :requested_by::text
WHERE NOT EXISTS (
    SELECT FROM task WHERE kind = :kind::text AND state = 'pending'
)
RETURNING id;

--! set_schedule_period
UPDATE schedule
SET period = make_interval(secs => :seconds::float8),
    due_at = least(due_at, now() + make_interval(secs => :seconds::float8))
WHERE kind = :kind::text;

--! enqueue_due_schedules
WITH due AS (
    UPDATE schedule
    SET due_at = now() + period
    WHERE due_at <= now()
    RETURNING kind
)
INSERT INTO task (kind, requested_by)
SELECT kind, 'schedule' FROM due
RETURNING id, kind;

--! claim_task
UPDATE task
SET state = 'running',
    attempts = attempts + 1,
    worker = :worker::text,
    lease_expires_at = now() + make_interval(secs => :lease_seconds::float8)
WHERE id = (
    SELECT id FROM task
    WHERE kind = any(:kinds::text[])
        AND (
            (state = 'pending' AND due_at <= now())
            OR (state = 'running' AND lease_expires_at < now())
        )
    ORDER BY due_at
    LIMIT 1
    FOR UPDATE SKIP LOCKED
)
RETURNING id, kind, attempts;

--! fail_abandoned_tasks
UPDATE task
SET state = 'failed',
    finished_at = now(),
    lease_expires_at = NULL,
    failure = 'the lease expired too often'
WHERE state = 'running'
    AND lease_expires_at < now()
    AND attempts >= :max_attempts::integer
RETURNING id;

--! renew_lease
UPDATE task
SET lease_expires_at = now() + make_interval(secs => :lease_seconds::float8)
WHERE id = :id::bigint AND worker = :worker::text AND state = 'running';

--! complete_task
UPDATE task
SET state = 'done', finished_at = now(), lease_expires_at = NULL, failure = NULL
WHERE id = :id::bigint AND worker = :worker::text AND state = 'running';

--! fail_task
UPDATE task
SET state = CASE WHEN attempts >= :max_attempts::integer THEN 'failed'::task_state ELSE 'pending'::task_state END,
    due_at = now() + make_interval(secs => :retry_seconds::float8),
    finished_at = CASE WHEN attempts >= :max_attempts::integer THEN now() END,
    lease_expires_at = NULL,
    failure = :failure::text
WHERE id = :id::bigint AND worker = :worker::text AND state = 'running';

--! release_task
UPDATE task
SET state = 'pending', attempts = attempts - 1, lease_expires_at = NULL
WHERE id = :id::bigint AND worker = :worker::text AND state = 'running';

--! next_deadline : (seconds?)
SELECT extract(epoch FROM least(
    (SELECT min(due_at) FROM schedule),
    (SELECT min(due_at) FROM task WHERE state = 'pending'),
    (SELECT min(lease_expires_at) FROM task WHERE state = 'running')
) - now())::float8 AS seconds;

--! delete_finished_tasks
DELETE FROM task
WHERE state IN ('done', 'failed')
    AND finished_at < now() - make_interval(secs => :retention_seconds::float8);
