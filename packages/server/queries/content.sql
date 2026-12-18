--! touch_chunk
UPDATE chunk
SET touched_at = now()
WHERE hash = :hash::bytea AND state = 'valid'
RETURNING id;

--! insert_chunk
INSERT INTO chunk (hash, size, compression, stored_size, store, object_key)
VALUES (
    :hash::bytea,
    :size::bigint,
    :compression::chunk_compression,
    :stored_size::bigint,
    :store::text,
    :object_key::text
)
ON CONFLICT (hash) WHERE state = 'valid' DO UPDATE
SET touched_at = now()
RETURNING id, old.id IS NULL AS inserted;

--! insert_blob
INSERT INTO blob (hash, size)
VALUES (:hash::bytea, :size::bigint)
ON CONFLICT (hash) DO UPDATE
SET touched_at = now()
RETURNING id, old.id IS NULL AS inserted;

--! claim_chunks
WITH claimed AS (
    SELECT id
    FROM chunk
    WHERE id = any(:ids::bigint[]) AND state = 'valid'
    ORDER BY id
    FOR NO KEY UPDATE
),
touched AS (
    UPDATE chunk
    SET touched_at = now()
    FROM claimed
    WHERE chunk.id = claimed.id
    RETURNING chunk.id
)
SELECT
    (SELECT count(*) FROM touched)
    = (SELECT count(DISTINCT id) FROM unnest(:ids::bigint[]) AS requested (id)) AS all_valid;

--! insert_blob_chunks
INSERT INTO blob_chunk (blob_id, seq, chunk_id)
SELECT :blob_id::bigint, ordinality - 1, chunk_id
FROM unnest(:chunk_ids::bigint[]) WITH ORDINALITY AS chunks (chunk_id, ordinality);

--! insert_entry
INSERT INTO entry (cache, key, blob_id)
VALUES (:cache::text, :key::text, :blob_id::bigint)
ON CONFLICT (cache, key) DO NOTHING
RETURNING created_at;

--! entry_exists
SELECT EXISTS (
    SELECT FROM entry WHERE cache = :cache::text AND key = :key::text
) AS found;

--! find_entry
SELECT entry.blob_id, blob.hash, blob.size, entry.created_at
FROM entry
JOIN blob ON blob.id = entry.blob_id
WHERE entry.cache = :cache::text AND entry.key = :key::text;

--! blob_chunks
SELECT chunk.store, chunk.object_key, chunk.compression, chunk.size
FROM blob_chunk
JOIN chunk ON chunk.id = blob_chunk.chunk_id
WHERE blob_chunk.blob_id = :blob_id::bigint
ORDER BY blob_chunk.seq;

--! record_entry_accesses
UPDATE entry
SET accessed_at = greatest(accessed_at, now()),
    promoted = promoted OR created_at <= now() - interval '1 hour'
FROM unnest(:keys::text[]) AS accessed (key)
WHERE entry.cache = :cache::text AND entry.key = accessed.key;

--! expire_entries (cutoff?, probation_cutoff?)
DELETE FROM entry
WHERE cache = :cache::text
    AND (
        accessed_at < :cutoff::timestamptz
        OR (
            NOT promoted
            AND created_at < :probation_cutoff::timestamptz
            AND NOT EXISTS (
                SELECT FROM entry AS other
                WHERE other.blob_id = entry.blob_id AND other.promoted
            )
        )
    );

--! delete_orphan_blobs
DELETE FROM blob
WHERE touched_at < now() - make_interval(secs => :grace_seconds::float8)
    AND NOT EXISTS (SELECT FROM entry WHERE entry.blob_id = blob.id);

--! mark_orphan_chunks
UPDATE chunk
SET state = 'deleting'
WHERE id > :after::bigint
    AND id <= :until::bigint
    AND state = 'valid'
    AND touched_at < now() - make_interval(secs => :grace_seconds::float8)
    AND NOT EXISTS (SELECT FROM blob_chunk WHERE blob_chunk.chunk_id = chunk.id);

--! deleting_chunks
SELECT id, store, object_key, stored_size
FROM chunk
WHERE state = 'deleting' AND id > :after::bigint
ORDER BY id
LIMIT :limit::bigint;

--! delete_chunks
DELETE FROM chunk
WHERE id = any(:ids::bigint[])
    AND state = 'deleting'
    AND NOT EXISTS (SELECT FROM blob_chunk WHERE blob_chunk.chunk_id = chunk.id);

--! known_objects
SELECT object_key
FROM chunk
WHERE store = :store::text AND object_key = any(:keys::text[])
UNION ALL
SELECT object_key
FROM retired_object
WHERE store = :store::text AND object_key = any(:keys::text[]);

--! retired_objects
SELECT id, store, object_key
FROM retired_object
WHERE id > :after::bigint
    AND retired_at < now() - make_interval(secs => :grace_seconds::float8)
ORDER BY id
LIMIT :limit::bigint;

--! forget_retired_objects
DELETE FROM retired_object
WHERE id = any(:ids::bigint[]);

--! zstd_size : (size?)
SELECT blob_zstd_size(:blob_id::bigint) AS size;

--! missing_entries
SELECT key
FROM unnest(:keys::text[]) AS requested (key)
WHERE NOT EXISTS (
    SELECT FROM entry
    WHERE entry.key = requested.key AND entry.cache = any(:caches::text[])
);

--! store_sizes
SELECT store, count(*) AS chunks, sum(stored_size)::bigint AS stored_bytes
FROM chunk
WHERE state = 'valid'
GROUP BY store;

--! max_chunk_id : (id?)
SELECT max(id) AS id FROM chunk;

--! misplaced_chunks
WITH placement (cache, store, retention) AS (
    SELECT * FROM unnest(:caches::text[], :stores::text[], :retentions::float8[])
),
wanted AS (
    SELECT
        blob_chunk.chunk_id,
        (array_agg(placement.store ORDER BY placement.retention DESC, placement.store))[1] AS store
    FROM blob_chunk
    JOIN entry ON entry.blob_id = blob_chunk.blob_id
    JOIN placement ON placement.cache = entry.cache
    WHERE blob_chunk.chunk_id > :after::bigint AND blob_chunk.chunk_id <= :until::bigint
    GROUP BY blob_chunk.chunk_id
)
SELECT chunk.id, chunk.store, chunk.object_key, chunk.stored_size, wanted.store AS target
FROM chunk
JOIN wanted ON wanted.chunk_id = chunk.id
WHERE chunk.state = 'valid' AND chunk.store != wanted.store
ORDER BY chunk.id;

--! move_chunk
WITH moved AS (
    UPDATE chunk
    SET store = :target::text, object_key = :new_key::text
    WHERE id = :id::bigint
        AND state = 'valid'
        AND store = :store::text
        AND object_key = :old_key::text
    RETURNING id
)
INSERT INTO retired_object (store, object_key)
SELECT :store::text, :old_key::text
FROM moved;

--! referenced_size
SELECT coalesce(sum(chunk.stored_size), 0)::bigint AS bytes
FROM chunk
WHERE chunk.store = :store::text
    AND chunk.state = 'valid'
    AND EXISTS (
        SELECT FROM blob_chunk
        JOIN entry ON entry.blob_id = blob_chunk.blob_id
        WHERE blob_chunk.chunk_id = chunk.id
    );

--! evict_entries
WITH blob_size AS (
    SELECT blob_chunk.blob_id, sum(chunk.stored_size) AS bytes
    FROM blob_chunk
    JOIN chunk ON chunk.id = blob_chunk.chunk_id
    WHERE chunk.store = :store::text AND chunk.state = 'valid'
    GROUP BY blob_chunk.blob_id
),
candidate AS (
    SELECT
        blob_size.blob_id,
        blob_size.bytes,
        bool_or(entry.promoted) AS promoted,
        max(entry.accessed_at) AS accessed_at
    FROM blob_size
    JOIN entry ON entry.blob_id = blob_size.blob_id
    GROUP BY blob_size.blob_id, blob_size.bytes
),
ranked AS (
    SELECT blob_id, sum(bytes) OVER (ORDER BY promoted, accessed_at, blob_id) - bytes AS before
    FROM candidate
)
DELETE FROM entry
USING ranked
WHERE entry.blob_id = ranked.blob_id AND ranked.before < :bytes::bigint;
