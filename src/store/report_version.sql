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
