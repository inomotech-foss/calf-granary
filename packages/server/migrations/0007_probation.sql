ALTER TABLE entry ADD COLUMN promoted boolean NOT NULL DEFAULT true;

ALTER TABLE entry ALTER COLUMN promoted SET DEFAULT false;

CREATE INDEX entry_probation ON entry (cache, created_at) WHERE NOT promoted;
