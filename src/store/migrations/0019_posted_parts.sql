-- Schema v19 (additive): order replies by confirmation, not by outbox insertion or wall clock.
-- No backfill: an existing row's updated_ms may be from retention, not confirmation.
CREATE TABLE posted_parts (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    relay       TEXT NOT NULL,
    room        TEXT NOT NULL,
    message     TEXT NOT NULL,
    source      TEXT NOT NULL,
    idx         INTEGER NOT NULL,
    turn        INTEGER NOT NULL,
    destination TEXT NOT NULL,
    at_ms       INTEGER NOT NULL,
    pending     INTEGER NOT NULL DEFAULT 1 CHECK (pending IN (0, 1)),
    UNIQUE (relay, room, source, idx)
) STRICT;

CREATE INDEX posted_parts_destination ON posted_parts (relay, destination, id);
CREATE INDEX posted_parts_age ON posted_parts (at_ms);
CREATE INDEX posted_parts_pending ON posted_parts (id) WHERE pending = 1;
CREATE INDEX posted_parts_origin_pending ON posted_parts (relay, room, message, id) WHERE pending = 1;

CREATE TRIGGER outbox_posted_part
AFTER UPDATE OF state ON outbox_parts
WHEN OLD.state <> 'confirmed' AND NEW.state = 'confirmed' AND NEW.destination IS NOT NULL
BEGIN
    INSERT INTO posted_parts (relay, room, message, source, idx, turn, destination, at_ms)
    VALUES (NEW.relay, NEW.room,
            CASE WHEN instr(NEW.source, '~') > 0 THEN substr(NEW.source, 1, instr(NEW.source, '~') - 1)
                 ELSE NEW.source END,
            NEW.source, NEW.idx, NEW.turn, NEW.destination, NEW.updated_ms)
    ON CONFLICT (relay, room, source, idx) DO NOTHING;
END;

-- Notices of newly watched promises, owed to the owner where the promising answer went. The ID is
-- the receipt that anchored the answer, so one answer queues at most one notice.
CREATE TABLE promise_notices (
    id          INTEGER PRIMARY KEY,
    relay       TEXT NOT NULL,
    destination TEXT NOT NULL,
    text        TEXT NOT NULL CHECK (text <> ''),
    at_ms       INTEGER NOT NULL
) STRICT;

CREATE INDEX promise_notices_relay ON promise_notices (relay, id);
CREATE INDEX promise_notices_age ON promise_notices (at_ms);

-- A reset from an older writer also forgets receipts and notices for the account it unbinds.
CREATE TRIGGER binding_forgets_posted_parts
AFTER DELETE ON bindings
BEGIN
    DELETE FROM posted_parts WHERE relay = OLD.relay;
    DELETE FROM promise_notices WHERE relay = OLD.relay;
END;
