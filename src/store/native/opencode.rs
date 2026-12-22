//! A file timestamp says when to look, never which message to publish.
use rusqlite::{OptionalExtension, Row, params};

use crate::domain::{Source, Tokens, UsageEvent};
use crate::ingestion::{IngestEvent, counter_values};
use crate::store::{
    Store, UsageBatch, encode_count, rollouts::read_rollout_event, write::EventWriter,
};

impl Store {
    pub(crate) fn opencode_conflicts(&self) -> rusqlite::Result<u64> {
        self.connection
            .query_row("SELECT count(*) FROM opencode_conflicts", [], |r| {
                r.get::<_, i64>(0)
            })
            .map(|n| n as u64)
    }
}

fn read(row: &Row<'_>) -> rusqlite::Result<UsageEvent> {
    let mut event = read_rollout_event(Source::OpenCode, row)?;
    event.recorded_cost = row
        .get::<_, Option<String>>(9)?
        .map(|cost| cost.parse().map_err(|_| rusqlite::Error::InvalidQuery))
        .transpose()?;
    event.revision = row.get(10)?;
    Ok(event)
}

fn compatible(a: &UsageEvent, b: &UsageEvent) -> bool {
    let counts = |t: Tokens| Tokens {
        cache_read: Some(t.cache_read.unwrap_or(0)),
        ..t
    };
    a.timestamp == b.timestamp && counts(a.tokens) == counts(b.tokens)
}

fn explains(event: &UsageEvent, projection: &UsageEvent) -> bool {
    compatible(event, projection)
        && event.model == projection.model
        && event.recorded_cost == projection.recorded_cost
        && (event.tokens.cache_read == projection.tokens.cache_read
            || projection.tokens.cache_read == Some(0))
}

// Prefer a whole observation. Use stable content, never directory traversal,
// file mtimes or a sum of components from disagreeing messages, to break ties.
fn rank(event: &UsageEvent, layout: u8) -> impl Ord + '_ {
    let t = event.tokens;
    (
        layout,
        t.total.is_some(),
        event.recorded_cost.is_some(),
        event.model.is_some(),
        t.total,
        counter_values(t),
        event.recorded_cost,
        &event.model,
        event.timestamp,
    )
}

impl UsageBatch<'_> {
    pub(crate) fn write_opencode(
        &self,
        origin: &str,
        records: &[(IngestEvent, u8)],
        labels_only: bool,
    ) -> rusqlite::Result<usize> {
        let mut writer = EventWriter::new(&self.0)?;
        let mut live = self.0.prepare_cached(
            "SELECT event_key,timestamp,model,input_tokens,output_tokens,total_tokens,
                    cache_read_tokens,cache_write_tokens,cache_write_extended_tokens,
                    recorded_cost_units,source_revision
               FROM usage_events WHERE source='opencode' AND event_key=?1",
        )?;
        let mut save = self.0.prepare_cached(
            "INSERT INTO opencode_observations VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
             ON CONFLICT(event_key,origin) DO UPDATE SET
                source_revision=?3, layout=?4, timestamp=?5, model=?6, input_tokens=?7,
                output_tokens=?8, total_tokens=?9, cache_read_tokens=?10,
                cache_write_tokens=?11, recorded_cost_units=?12
             WHERE ?3>=source_revision AND (source_revision,layout,timestamp,model,input_tokens,
                output_tokens,total_tokens,cache_read_tokens,cache_write_tokens,recorded_cost_units)
                IS NOT (?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        )?;
        let mut peers = self.0.prepare_cached(
            "SELECT event_key,timestamp,model,input_tokens,output_tokens,total_tokens,
                    cache_read_tokens,cache_write_tokens,NULL,recorded_cost_units,source_revision,layout
             FROM opencode_observations WHERE event_key=?1 AND source_revision=?2")?;
        let mut local = self.0.prepare_cached(
            "SELECT event_key,timestamp,model,input_tokens,output_tokens,total_tokens,
                    cache_read_tokens,cache_write_tokens,NULL,recorded_cost_units,source_revision
             FROM opencode_observations WHERE event_key=?1 AND origin=?2 AND source_revision=?3",
        )?;
        let mut changes = 0;
        for (item, layout) in records {
            let e = &item.event;
            let previous = live.query_row([&e.key], read).optional()?;
            if labels_only && previous.is_none() {
                continue;
            }
            if item.attribution.session.is_some() {
                self.merge_attribution(Source::OpenCode, &e.key, &item.attribution)?;
            }
            if previous
                .as_ref()
                .is_some_and(|old| old.revision > e.revision)
            {
                continue;
            }
            let tokens = e.tokens;
            // A real same-revision edit to the owning copy may have
            // displaced the old projection before we inspect its peers.
            let mut known = if let Some(prior) = &previous
                && prior.revision == e.revision
            {
                local
                    .query_row(params![e.key, origin, e.revision], read)
                    .optional()?
                    .is_some_and(|old| explains(&old, prior))
            } else {
                false
            };
            if save.execute(params![
                e.key,
                origin,
                e.revision,
                layout,
                e.timestamp,
                e.model,
                encode_count(tokens.input),
                encode_count(tokens.output),
                encode_count(tokens.total),
                encode_count(tokens.cache_read),
                encode_count(tokens.cache_write),
                e.recorded_cost.map(|n| n.to_string())
            ])? == 0
            {
                continue;
            }
            let mut rows = peers.query(params![e.key, e.revision])?;
            let mut winner = (e.clone(), *layout);
            let mut conflict = false;
            let mut model = None;
            let mut cost = None;
            while let Some(row) = rows.next()? {
                let other = read(row)?;
                let layout = row.get(11)?;
                known |= previous.as_ref().is_some_and(|old| explains(&other, old));
                conflict |= !compatible(&other, e);
                if let Some(name) = &other.model {
                    conflict |= model.get_or_insert_with(|| name.clone()) != name;
                }
                if let Some(amount) = other.recorded_cost {
                    conflict |= *cost.get_or_insert(amount) != amount;
                }
                if rank(&other, layout) > rank(&winner.0, winner.1) {
                    winner = (other, layout);
                }
            }
            drop(rows);
            let mut winner = winner.0;
            // An old database may contain a peer we haven't seen yet. Keep
            // the existing equal-version projection until a copy proves it.
            let unverified = !known
                && previous
                    .as_ref()
                    .is_some_and(|old| old.revision == e.revision);
            if conflict || unverified {
                self.0
                    .prepare_cached("INSERT OR IGNORE INTO opencode_conflicts VALUES (?1)")?
                    .execute([&e.key])?;
            } else {
                self.0
                    .prepare_cached("DELETE FROM opencode_conflicts WHERE event_key=?1")?
                    .execute([&e.key])?;
            }
            if unverified {
                continue;
            }
            if winner.tokens.cache_read.is_none() {
                let mut rows = peers.query(params![e.key, e.revision])?;
                while let Some(row) = rows.next()? {
                    let other = read(row)?;
                    if other.tokens.cache_read == Some(0) && compatible(&winner, &other) {
                        winner.tokens.cache_read = Some(0);
                        break;
                    }
                }
            }
            changes += writer.save_projection(&winner, true)?;
        }
        Ok(changes)
    }
}
