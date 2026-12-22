-- Maintain the generation in the same transaction as every visible change,
-- including repairs that delete or re-key events outside the default upsert.
-- A distinct database identifier prevents reuse of an unrelated cursor after
-- replacing the database. Cursor-only writes never invalidate a report.
CREATE TABLE IF NOT EXISTS report_version (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    database_id INTEGER NOT NULL,
    generation INTEGER NOT NULL
);
INSERT OR IGNORE INTO report_version VALUES (1, random(), 0);

-- Store exact, disposable UTC-hour totals. Changes invalidate the old and
-- new hours with the event, even for direct repairs outside the main upsert.
-- SQLite truncates division towards zero, so round negative hours down.
CREATE TABLE IF NOT EXISTS report_dirty (hour INTEGER PRIMARY KEY);
CREATE TABLE IF NOT EXISTS report_policy (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    policy TEXT NOT NULL
);
-- Individual price extrema, not sums. Big-endian u128 sorts exactly and
-- the empty BLOB (unpriced) sorts before a known zero in either policy.
CREATE TABLE IF NOT EXISTS report_price_ranges (
    hour INTEGER PRIMARY KEY,
    low BLOB NOT NULL, high BLOB NOT NULL,
    luna_low BLOB NOT NULL, luna_high BLOB NOT NULL
);
-- The high bits of report_hourly.basis select one ownership partition.
-- Partition 0 contains events without a link when the hour was built.
CREATE TABLE IF NOT EXISTS report_owners (
    hour INTEGER NOT NULL, source TEXT NOT NULL, model TEXT NOT NULL,
    part INTEGER NOT NULL,
    first INTEGER NOT NULL, last INTEGER NOT NULL,
    events INTEGER NOT NULL, linked INTEGER NOT NULL,
    session_key TEXT, directory_key TEXT,
    mixed_session INTEGER NOT NULL, mixed_directory INTEGER NOT NULL,
    PRIMARY KEY (hour, source, model, part)
) WITHOUT ROWID;
-- Evidence can arrive after the usage has been summarized. A first link
-- consumes exactly one unlinked event from the corresponding slice. Until
-- every link agrees a reader uses the events. Changes and withdrawals need
-- a new pass because they can remove the last contradictory observation.
CREATE TRIGGER IF NOT EXISTS link_owner AFTER INSERT ON event_attribution
WHEN EXISTS (SELECT 1 FROM report_owners)
BEGIN
    UPDATE report_owners SET
        linked=linked+1,
        mixed_session=mixed_session OR (linked>0 AND session_key IS NOT NEW.session_key),
        mixed_directory=mixed_directory OR (linked>0 AND directory_key IS NOT NEW.directory_key),
        session_key=NEW.session_key, directory_key=NEW.directory_key
    WHERE part=0 AND (hour,source,model)=(
        SELECT timestamp/3600-(timestamp%3600<0),source,coalesce(model,'')
        FROM usage_events WHERE source=NEW.source AND event_key=NEW.event_key);
END;
CREATE TRIGGER IF NOT EXISTS unlink_owner AFTER DELETE ON event_attribution
BEGIN
    INSERT INTO report_dirty SELECT timestamp/3600-(timestamp%3600<0)
        FROM usage_events WHERE source=OLD.source AND event_key=OLD.event_key
        ON CONFLICT DO NOTHING;
END;
CREATE TRIGGER IF NOT EXISTS revise_owner AFTER UPDATE ON event_attribution
WHEN (OLD.source, OLD.event_key, OLD.session_key, OLD.directory_key) IS NOT
     (NEW.source, NEW.event_key, NEW.session_key, NEW.directory_key)
BEGIN
    INSERT INTO report_dirty SELECT timestamp/3600-(timestamp%3600<0)
        FROM usage_events WHERE (source=OLD.source AND event_key=OLD.event_key)
                            OR (source=NEW.source AND event_key=NEW.event_key)
        ON CONFLICT DO NOTHING;
END;
CREATE TABLE IF NOT EXISTS report_hourly (
    hour INTEGER NOT NULL, source TEXT NOT NULL, model TEXT NOT NULL,
    basis INTEGER NOT NULL, records INTEGER NOT NULL, priced INTEGER NOT NULL,
    input_tokens INTEGER, fresh_input INTEGER, output_tokens INTEGER, total_tokens INTEGER,
    cache_read INTEGER, cache_write INTEGER, cost_units TEXT,
    unknown_model INTEGER NOT NULL, missing_counts INTEGER NOT NULL,
    invalid_counts INTEGER NOT NULL, missing_rate INTEGER NOT NULL,
    incomplete INTEGER NOT NULL,
    PRIMARY KEY (hour, source, model, basis)
) WITHOUT ROWID;

-- Same pricing and sample semantics, independent of owner cardinality.
CREATE TABLE IF NOT EXISTS report_overview (
    hour INTEGER NOT NULL, source TEXT NOT NULL, model TEXT NOT NULL,
    basis INTEGER NOT NULL, records INTEGER NOT NULL, priced INTEGER NOT NULL,
    input_tokens INTEGER, fresh_input INTEGER, output_tokens INTEGER, total_tokens INTEGER,
    cache_read INTEGER, cache_write INTEGER, cost_units TEXT,
    unknown_model INTEGER NOT NULL, missing_counts INTEGER NOT NULL,
    invalid_counts INTEGER NOT NULL, missing_rate INTEGER NOT NULL,
    incomplete INTEGER NOT NULL,
    PRIMARY KEY (hour, source, model, basis)
) WITHOUT ROWID;

CREATE TRIGGER IF NOT EXISTS report_event_added AFTER INSERT ON usage_events
BEGIN
    UPDATE report_version SET generation = generation + 1 WHERE singleton = 1;
    INSERT INTO report_dirty VALUES (NEW.timestamp/3600 - (NEW.timestamp%3600 < 0))
        ON CONFLICT DO NOTHING;
END;
CREATE TRIGGER IF NOT EXISTS report_event_removed AFTER DELETE ON usage_events
BEGIN
    UPDATE report_version SET generation = generation + 1 WHERE singleton = 1;
    INSERT INTO report_dirty VALUES (OLD.timestamp/3600 - (OLD.timestamp%3600 < 0))
        ON CONFLICT DO NOTHING;
END;
CREATE TRIGGER IF NOT EXISTS report_event_changed AFTER UPDATE ON usage_events
WHEN (OLD.source, OLD.event_key, OLD.timestamp, OLD.model, OLD.input_tokens, OLD.output_tokens,
      OLD.total_tokens, OLD.cache_read_tokens, OLD.cache_write_tokens,
      OLD.cache_write_extended_tokens, OLD.recorded_cost_units)
  IS NOT
     (NEW.source, NEW.event_key, NEW.timestamp, NEW.model, NEW.input_tokens, NEW.output_tokens,
      NEW.total_tokens, NEW.cache_read_tokens, NEW.cache_write_tokens,
      NEW.cache_write_extended_tokens, NEW.recorded_cost_units)
BEGIN
    UPDATE report_version SET generation = generation + 1 WHERE singleton = 1;
    INSERT INTO report_dirty VALUES (OLD.timestamp/3600 - (OLD.timestamp%3600 < 0)),
                                     (NEW.timestamp/3600 - (NEW.timestamp%3600 < 0))
        ON CONFLICT DO NOTHING;
END;

CREATE TRIGGER IF NOT EXISTS report_attribution_added AFTER INSERT ON event_attribution
BEGIN UPDATE report_version SET generation=generation+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS report_attribution_removed AFTER DELETE ON event_attribution
BEGIN UPDATE report_version SET generation=generation+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS report_attribution_changed AFTER UPDATE ON event_attribution
WHEN (OLD.source, OLD.event_key, OLD.session_key, OLD.directory_key) IS NOT
     (NEW.source, NEW.event_key, NEW.session_key, NEW.directory_key)
BEGIN UPDATE report_version SET generation=generation+1 WHERE singleton=1; END;
