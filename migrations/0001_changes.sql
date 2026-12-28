-- The flags of a product: one table that only grows.
--
-- A change of a key is a new row, so a change without a record cannot exist. The newest row of a
-- key is its value; a row without a value gives the default of the key file back. The schema is
-- made by the migrator of this crate, which also keeps its journal here.

CREATE TABLE flags.changes (
    -- The order of the changes. Only the table gives a number: no program may name one.
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    -- The key file allows shorter names; the table only refuses a text without an end.
    flag_key TEXT NOT NULL CONSTRAINT changes_flag_key_length CHECK (
        pg_catalog.length(flag_key) BETWEEN 1 AND 200
    ),
    -- For whom the value holds. `*` is the whole product, and nothing else can be stored until the
    -- crate reads a value per client; a later migration then drops this check, and no caller and
    -- no row changes.
    subject TEXT NOT NULL DEFAULT '*' CONSTRAINT changes_subject_whole_product CHECK (subject = '*'),
    -- NULL: back to the default of the key file.
    value JSONB,
    -- The cause of the change, as every write has one: who writes, because of which request, doing
    -- what. A flag holds for the whole product, so the cause names no client. The length bounds
    -- match `FlagCause::MAX_ACTOR_LEN` (128), `FlagCause::MAX_REQUEST_ID_LEN` (64), and
    -- `FlagCause::MAX_ACTION_LEN` (64). A test binds the three numbers to those constants.
    actor TEXT NOT NULL CONSTRAINT changes_actor_length CHECK (pg_catalog.length(actor) BETWEEN 1 AND 128),
    request_id TEXT NOT NULL CONSTRAINT changes_request_id_length CHECK (
        pg_catalog.length(request_id) BETWEEN 1 AND 64
    ),
    action TEXT NOT NULL CONSTRAINT changes_action_length CHECK (pg_catalog.length(action) BETWEEN 1 AND 64),
    -- Who asked for the change, in its own words: the actor is the program that writes, and this
    -- is the agent or the person behind it.
    changed_by TEXT NOT NULL CONSTRAINT changes_changed_by_length CHECK (
        pg_catalog.length(changed_by) <= 200
        AND pg_catalog.length(pg_catalog.btrim(changed_by, E' \t\n\r')) >= 3
    ),
    -- Why, in the words of whoever changed it.
    reason TEXT NOT NULL CONSTRAINT changes_reason_length CHECK (
        pg_catalog.length(reason) <= 500
        AND pg_catalog.length(pg_catalog.btrim(reason, E' \t\n\r')) >= 3
    ),
    -- The moment the row was written, not the start of its transaction: a change waits for the
    -- one before it, and its time must not lie before that one's.
    changed_at TIMESTAMPTZ NOT NULL DEFAULT pg_catalog.clock_timestamp(),
    CONSTRAINT changes_value_plain CHECK (
        value IS NULL OR pg_catalog.jsonb_typeof(value) IN ('boolean', 'number', 'string')
    ),
    -- Every program keeps every newest value in memory and reads it again every two seconds.
    CONSTRAINT changes_value_length CHECK (value IS NULL OR pg_catalog.length(value::text) <= 1000)
);

COMMENT ON TABLE flags.changes IS
    'Append-only record of flag changes. No tenant_id on purpose: these are settings of the product, not data of a client.';
-- The marks of personal data. Both columns are free text, and whoever writes them could name a
-- person there. The record cannot be rewritten, so nothing of a person belongs into either.
COMMENT ON COLUMN flags.changes.changed_by IS 'personal: free_text';
COMMENT ON COLUMN flags.changes.reason IS 'personal: free_text';

CREATE INDEX changes_newest_of_key ON flags.changes (subject, flag_key, id DESC);

-- No program rewrites the record, and its owner does not by mistake. A right that is not granted
-- stops the programs; this stops a statement of the owner and of a superuser as well. Whoever
-- owns the table can still take the trigger away on purpose: that is a decision, not an accident.
CREATE FUNCTION flags.refuse_rewrite() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    RAISE EXCEPTION 'flags.changes only grows: % is refused', TG_OP
        USING ERRCODE = 'restrict_violation',
              HINT = 'Add a row instead: a row without a value gives the default back.';
END
$$;

CREATE TRIGGER changes_only_grows
    BEFORE UPDATE OR DELETE OR TRUNCATE ON flags.changes
    FOR EACH STATEMENT EXECUTE FUNCTION flags.refuse_rewrite();

-- The crate fixes no role name: the caller of the migration says who reads and who adds.
CREATE FUNCTION flags.grant_reader(reader name) RETURNS void
    LANGUAGE plpgsql
    SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    EXECUTE format('GRANT USAGE ON SCHEMA flags TO %I', reader);
    EXECUTE format('GRANT SELECT ON flags.changes TO %I', reader);
END
$$;

-- A writer adds a row and names neither its number nor its time. With a right on the whole table
-- it could write a number of its own choosing, and one row with the highest number would hold
-- its key for good: every later change would get a smaller number and never be the newest.
CREATE FUNCTION flags.grant_writer(writer name) RETURNS void
    LANGUAGE plpgsql
    SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    EXECUTE format('GRANT USAGE ON SCHEMA flags TO %I', writer);
    EXECUTE format('GRANT SELECT ON flags.changes TO %I', writer);
    EXECUTE format(
        'GRANT INSERT (flag_key, subject, value, actor, request_id, action, changed_by, reason)
             ON flags.changes TO %I',
        writer
    );
END
$$;

-- PostgreSQL lets everybody run a new function. These three are for the owner alone.
REVOKE ALL ON FUNCTION flags.refuse_rewrite() FROM PUBLIC;
REVOKE ALL ON FUNCTION flags.grant_reader(name) FROM PUBLIC;
REVOKE ALL ON FUNCTION flags.grant_writer(name) FROM PUBLIC;
REVOKE ALL ON TABLE flags.changes FROM PUBLIC;
