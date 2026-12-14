use rusqlite::{OptionalExtension, params};

use super::{UsageBatch, decode_count, encode_count};
use crate::adapters::claude::normalize_claude_usage;
use crate::domain::Tokens;
use crate::ingestion::{has_usage, monotonic_merge};

impl UsageBatch<'_> {
    pub(super) fn merge_claude_fragments(
        &self,
        key: &str,
        usage: Tokens,
        model: Option<&str>,
    ) -> rusqlite::Result<Option<(Tokens, Option<String>)>> {
        let saved = self
            .0
            .prepare_cached(
                "SELECT input_tokens, output_tokens, reported_total, cache_read_tokens,
                    cache_write_tokens, cache_write_extended_tokens, model
             FROM claude_fragments WHERE event_key = ?1",
            )?
            .query_row([key], |row| {
                Ok((
                    Tokens {
                        input: decode_count(row.get(0)?),
                        output: decode_count(row.get(1)?),
                        total: decode_count(row.get(2)?),
                        cache_read: decode_count(row.get(3)?),
                        cache_write: decode_count(row.get(4)?),
                        cache_write_extended: decode_count(row.get(5)?),
                    },
                    row.get::<_, Option<String>>(6)?,
                ))
            })
            .optional()?;
        let merged = saved
            .as_ref()
            .map_or(usage, |(saved, _)| monotonic_merge(*saved, usage));
        let saved_model = saved.as_ref().and_then(|(_, model)| model.as_deref());
        let model = saved_model.or(model);
        if !saved.as_ref().is_some_and(|(usage, _)| *usage == merged) || saved_model != model {
            self.0
                .prepare_cached(
                    "INSERT INTO claude_fragments VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(event_key) DO UPDATE SET input_tokens = excluded.input_tokens,
                  output_tokens = excluded.output_tokens, reported_total = excluded.reported_total,
                  cache_read_tokens = excluded.cache_read_tokens,
                  cache_write_tokens = excluded.cache_write_tokens,
                  cache_write_extended_tokens = excluded.cache_write_extended_tokens,
                  model = excluded.model",
                )?
                .execute(params![
                    key,
                    encode_count(merged.input),
                    encode_count(merged.output),
                    encode_count(merged.total),
                    encode_count(merged.cache_read),
                    encode_count(merged.cache_write),
                    encode_count(merged.cache_write_extended),
                    model
                ])?;
        }
        Ok(has_usage(merged).then(|| {
            (
                normalize_claude_usage(merged).unwrap_or(Tokens {
                    input: None,
                    ..merged
                }),
                model.map(str::to_owned),
            )
        }))
    }
}
