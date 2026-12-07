INSERT INTO task_kind (name) VALUES ('evict');

INSERT INTO schedule (kind, period) VALUES ('evict', interval '10 minutes');

CREATE TABLE eviction (
    task_id bigint NOT NULL REFERENCES task ON DELETE CASCADE,
    store store_name NOT NULL,
    evicted row_count NOT NULL,
    finished_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (task_id, store)
);
