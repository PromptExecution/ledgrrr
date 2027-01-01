-- The deploy authority's chain-of-trust ledger in Postgres (b00t task #2 —
-- owner direction: durable store = Neon/Postgres). Idempotent: safe to run
-- more than once.
--
-- The ledger shares the neondb database with other services (e.g. the case
-- gate's `ledgerr_gate` schema, Vikunja) but never touches their objects.
-- Everything the deploy surface owns lives in the schema `ledgerr_deploy`,
-- owned by the ledger's own role (`ledgerr_deploy`), which has no access
-- elsewhere.
--
-- Columns mirror the JSONL record shape (DeployRecord serde) exactly, so a
-- one-shot migration can copy rows verbatim and the blake3 chain (prev_hash
-- → hash) stays valid across restarts. `seq` is assigned by the program
-- (monotonic; re-loaded from this table at startup so the chain continues).
--
-- IAC applies this file as the database owner or an admin, then grants the
-- role its own objects. The program itself only needs DML once the objects
-- exist; when it runs first (development), this same DDL is its bootstrap
-- and the role needs CREATE.

CREATE SCHEMA IF NOT EXISTS ledgerr_deploy;

CREATE TABLE IF NOT EXISTS ledgerr_deploy.record (
  seq BIGINT PRIMARY KEY,
  ts BIGINT NOT NULL,
  actor TEXT NOT NULL,
  peer TEXT,
  domain TEXT NOT NULL,
  decision TEXT NOT NULL,
  reason TEXT NOT NULL,
  prev_hash TEXT NOT NULL,
  hash TEXT NOT NULL
);

-- Append-only, as in the case gate: a person editing the chain of trust is
-- a different kind of event.
CREATE OR REPLACE FUNCTION ledgerr_deploy.assert_append_only() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
  RAISE EXCEPTION 'append-only';
END;
$$;

DROP TRIGGER IF EXISTS record_no_update ON ledgerr_deploy.record;
CREATE TRIGGER record_no_update BEFORE UPDATE ON ledgerr_deploy.record
  FOR EACH ROW EXECUTE FUNCTION ledgerr_deploy.assert_append_only();

DROP TRIGGER IF EXISTS record_no_delete ON ledgerr_deploy.record;
CREATE TRIGGER record_no_delete BEFORE DELETE ON ledgerr_deploy.record
  FOR EACH ROW EXECUTE FUNCTION ledgerr_deploy.assert_append_only();

-- ---------------------------------------------------------------------------
-- Grants for the ledger's own role, for IAC. Run as the database owner (or
-- the role that created these objects), not as `ledgerr_deploy` itself:
--
--   GRANT CONNECT ON DATABASE <neondb> TO ledgerr_deploy;
--   GRANT USAGE ON SCHEMA ledgerr_deploy TO ledgerr_deploy;
--   -- Only when the ledger bootstraps its own objects (development):
--   GRANT CREATE ON SCHEMA ledgerr_deploy TO ledgerr_deploy;
--   -- Ownership is the cleanest isolation; alternatively grant per object:
--   ALTER SCHEMA ledgerr_deploy OWNER TO ledgerr_deploy;
--   GRANT SELECT, INSERT ON ALL TABLES IN SCHEMA ledgerr_deploy TO ledgerr_deploy;
--
-- The ledger needs no UPDATE/DELETE: the chain is append-only. Nothing here
-- grants access to any other schema or object in the database.
-- ---------------------------------------------------------------------------