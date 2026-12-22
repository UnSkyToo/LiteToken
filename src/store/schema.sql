CREATE TABLE IF NOT EXISTS usage_events (
    source TEXT NOT NULL,
    event_key TEXT NOT NULL,
    timestamp INTEGER NOT NULL,
    model TEXT,
    input_tokens INTEGER,
    output_tokens INTEGER,
    total_tokens INTEGER,
    cache_read_tokens INTEGER,
    cache_write_tokens INTEGER,
    cache_write_extended_tokens INTEGER,
    recorded_cost_units TEXT,
    source_revision INTEGER,
    -- Flip the sign bit to store u64 counts in signed order. For an
    -- unreported total, x + y fits iff x <= ~y in this encoding. Shift
    -- the smaller operand first to avoid SQLite promotion to REAL.
    token_order INTEGER GENERATED ALWAYS AS (
        CASE
            WHEN total_tokens IS NOT NULL THEN total_tokens
            WHEN input_tokens <= ~output_tokens THEN
                (min(input_tokens, output_tokens) - (-9223372036854775808))
                + max(input_tokens, output_tokens)
        END
    ) VIRTUAL,
    PRIMARY KEY (source, event_key)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS usage_by_timestamp ON usage_events (timestamp);
CREATE INDEX IF NOT EXISTS usage_by_source_model ON usage_events (source, model);
CREATE INDEX IF NOT EXISTS usage_by_tokens ON usage_events (token_order, timestamp, source, event_key);
CREATE TABLE IF NOT EXISTS rollout_files (
    cursor_key TEXT PRIMARY KEY,
    name_key TEXT NOT NULL,
    namespace TEXT NOT NULL,
    compressed INTEGER NOT NULL,
    content_length INTEGER NOT NULL,
    content_hash INTEGER NOT NULL,
    physical_id TEXT,
    prior_scope TEXT
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS rollout_by_name ON rollout_files (name_key, compressed);
CREATE INDEX IF NOT EXISTS rollout_by_namespace ON rollout_files (namespace, compressed);
CREATE INDEX IF NOT EXISTS rollout_by_physical_id ON rollout_files (physical_id) WHERE physical_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS retired_rollout_files (
    physical_id TEXT NOT NULL,
    namespace TEXT NOT NULL,
    content_length INTEGER NOT NULL,
    content_hash INTEGER NOT NULL,
    prior_scope TEXT,
    name_key TEXT,
    PRIMARY KEY (physical_id, namespace)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS retired_rollout_by_name ON retired_rollout_files (name_key) WHERE name_key IS NOT NULL;
CREATE TABLE IF NOT EXISTS rollout_archive_prefixes (
    namespace TEXT NOT NULL,
    byte_offset INTEGER NOT NULL,
    content_hash INTEGER NOT NULL,
    PRIMARY KEY (namespace, byte_offset, content_hash)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS codex_forks (
    thread TEXT PRIMARY KEY,
    parent TEXT NOT NULL,
    cutoff INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS codex_response_observations (
    observation_key TEXT PRIMARY KEY,
    origin TEXT NOT NULL,
    ordinal INTEGER NOT NULL,
    response_id TEXT NOT NULL,
    explicit_thread INTEGER NOT NULL,
    event_key TEXT NOT NULL,
    timestamp INTEGER NOT NULL,
    model TEXT,
    input_tokens INTEGER,
    output_tokens INTEGER,
    total_tokens INTEGER,
    cache_read_tokens INTEGER,
    cache_write_tokens INTEGER,
    cache_write_extended_tokens INTEGER
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS codex_observation_slot ON codex_response_observations (origin, ordinal);
CREATE INDEX IF NOT EXISTS codex_observation_event ON codex_response_observations (event_key);
CREATE TABLE IF NOT EXISTS gemini_locations (
    path_key TEXT PRIMARY KEY,
    file_key TEXT NOT NULL,
    layer_key TEXT NOT NULL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS gemini_location_file ON gemini_locations(file_key);
CREATE INDEX IF NOT EXISTS gemini_location_layer ON gemini_locations(layer_key);
CREATE TABLE IF NOT EXISTS gemini_observations (
    cursor_key TEXT NOT NULL,
    event_key TEXT NOT NULL,
    projection INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    timestamp INTEGER NOT NULL,
    model TEXT,
    model_revision INTEGER,
    input_tokens INTEGER,
    output_tokens INTEGER,
    total_tokens INTEGER,
    cache_read_tokens INTEGER,
    cache_write_tokens INTEGER,
    PRIMARY KEY (cursor_key, event_key)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS gemini_by_event ON gemini_observations(event_key);
CREATE TABLE IF NOT EXISTS gemini_heads (
    file_key TEXT PRIMARY KEY,
    layer_key TEXT NOT NULL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS gemini_by_layer ON gemini_heads(layer_key);
CREATE TABLE IF NOT EXISTS gemini_parents (
    layer_key TEXT PRIMARY KEY,
    parent_key TEXT NOT NULL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS gemini_by_parent ON gemini_parents(parent_key);
CREATE TABLE IF NOT EXISTS gemini_conflicts (
    event_key TEXT PRIMARY KEY
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS sync_cursors (
    cursor_key TEXT PRIMARY KEY,
    byte_offset INTEGER NOT NULL CHECK (byte_offset >= 0),
    state TEXT NOT NULL,
    guard TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS opencode_observations (
    event_key TEXT NOT NULL,
    origin TEXT NOT NULL,
    source_revision INTEGER NOT NULL,
    layout INTEGER NOT NULL,
    timestamp INTEGER NOT NULL,
    model TEXT,
    input_tokens INTEGER,
    output_tokens INTEGER,
    total_tokens INTEGER,
    cache_read_tokens INTEGER,
    cache_write_tokens INTEGER,
    recorded_cost_units TEXT,
    PRIMARY KEY (event_key, origin)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS opencode_conflicts (
    event_key TEXT PRIMARY KEY
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS antigravity_origins (
    event_key TEXT PRIMARY KEY,
    origin TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS codex_replay_conflicts (
    event_key TEXT PRIMARY KEY
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS codex_event_origins (
    event_key TEXT PRIMARY KEY,
    origin TEXT NOT NULL,
    byte_offset INTEGER NOT NULL
) WITHOUT ROWID;
