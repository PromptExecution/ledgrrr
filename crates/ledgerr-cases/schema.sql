-- The case gate's ledger in Postgres. Idempotent: safe to run more than once.
--
-- The gate shares the neondb database with other services (e.g. Vikunja) but never
-- touches their objects. Everything the gate owns lives in the schema `ledgrrr_gate`,
-- owned by the gate's own role (`ledgrrr_gate`), which has no access elsewhere.
--
-- Columns mirror the SQLite store (gate.rs history): timestamps and dates are TEXT in
-- the same formats (RFC 3339 with millis; ISO dates), so comparisons stay lexicographic
-- and a one-shot migration can copy rows verbatim. `seq` stays monotonic and accepts
-- explicit values (BIGSERIAL), which the SQLite->Postgres migration relies on.
--
-- IAC applies this file as the database owner or an admin, then grants the role its own
-- objects. The gate program itself only needs DML once the objects exist; when it runs
-- first (development), this same DDL is its bootstrap and the role needs CREATE.

CREATE SCHEMA IF NOT EXISTS ledgrrr_gate;

CREATE TABLE IF NOT EXISTS ledgrrr_gate.request (
  seq BIGSERIAL PRIMARY KEY,
  caller TEXT NOT NULL,
  request_id TEXT NOT NULL,
  digest TEXT NOT NULL,
  received_at TEXT NOT NULL,
  expires_on TEXT NOT NULL,
  ticket TEXT,
  maybe_sent INTEGER NOT NULL DEFAULT 0 CHECK (maybe_sent >= 0),
  backend_id TEXT,
  case_number TEXT UNIQUE,
  attempts INTEGER NOT NULL DEFAULT 0,
  next_at TEXT,
  UNIQUE (caller, request_id),
  CHECK (case_number IS NULL OR backend_id IS NOT NULL)
);

CREATE TABLE IF NOT EXISTS ledgrrr_gate.event (
  seq BIGSERIAL PRIMARY KEY,
  at TEXT NOT NULL,
  request BIGINT NOT NULL,
  what TEXT NOT NULL
);

-- Append-only, as in SQLite. A person editing history is a different kind of event.
CREATE OR REPLACE FUNCTION ledgrrr_gate.assert_append_only() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
  RAISE EXCEPTION 'append-only';
END;
$$;

CREATE OR REPLACE FUNCTION ledgrrr_gate.assert_case_number_final() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
  RAISE EXCEPTION 'a case number is final';
END;
$$;

DROP TRIGGER IF EXISTS event_no_update ON ledgrrr_gate.event;
CREATE TRIGGER event_no_update BEFORE UPDATE ON ledgrrr_gate.event
  FOR EACH ROW EXECUTE FUNCTION ledgrrr_gate.assert_append_only();

DROP TRIGGER IF EXISTS event_no_delete ON ledgrrr_gate.event;
CREATE TRIGGER event_no_delete BEFORE DELETE ON ledgrrr_gate.event
  FOR EACH ROW EXECUTE FUNCTION ledgrrr_gate.assert_append_only();

DROP TRIGGER IF EXISTS case_number_is_final ON ledgrrr_gate.request;
CREATE TRIGGER case_number_is_final BEFORE UPDATE OF case_number ON ledgrrr_gate.request
  FOR EACH ROW WHEN (OLD.case_number IS NOT NULL)
  EXECUTE FUNCTION ledgrrr_gate.assert_case_number_final();

-- ---------------------------------------------------------------------------
-- Grants for the gate's own role, for IAC. Run as the database owner (or the role
-- that created these objects), not as `ledgrrr_gate` itself:
--
--   GRANT CONNECT ON DATABASE "pe-vikunja" TO ledgrrr_gate;
--   GRANT USAGE ON SCHEMA ledgrrr_gate TO ledgrrr_gate;
--   -- Only when the gate bootstraps its own objects (development):
--   GRANT CREATE ON SCHEMA ledgrrr_gate TO ledgrrr_gate;
--   -- Ownership is the cleanest isolation; alternatively grant per object:
--   ALTER SCHEMA ledgrrr_gate OWNER TO ledgrrr_gate;
--   GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA ledgrrr_gate TO ledgrrr_gate;
--   GRANT USAGE, SELECT, UPDATE ON ALL SEQUENCES IN SCHEMA ledgrrr_gate TO ledgrrr_gate;
--   ALTER DEFAULT PRIVILEGES FOR ROLE ledgrrr_gate IN SCHEMA ledgrrr_gate
--     GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO ledgrrr_gate;
--   ALTER DEFAULT PRIVILEGES FOR ROLE ledgrrr_gate IN SCHEMA ledgrrr_gate
--     GRANT USAGE, SELECT, UPDATE ON SEQUENCES TO ledgrrr_gate;
--
-- The gate needs no DELETE: expiry purges text by UPDATE. Nothing here grants access
-- to any other schema or object in the database.
-- ---------------------------------------------------------------------------