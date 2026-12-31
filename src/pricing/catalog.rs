//! Provider names, model aliases and published rates. No event arithmetic or display rounding.
use super::{CODEX_AUTO_REVIEW_LUNA_MODEL, CODEX_AUTO_REVIEW_MODEL, Rates};

// A tool may use multiple vendors. Only an explicit provider ID can supply
// a missing model, and never replace an actual model or a logged amount.
pub(crate) fn provider_default(provider: &str) -> Option<&'static str> {
    match provider.trim().to_ascii_lowercase().as_str() {
        "openai" => Some("gpt-5.6-luna"),
        "anthropic" => Some("claude-haiku-5-5"),
        "google" | "google-ai" | "gemini" => Some("gemini-3.5-flash-lite"),
        "moonshotai" | "moonshot" => Some("kimi-k3.2-flash"),
        "deepseek" | "deepseek-ai" => Some("deepseek-v4.1-flash"),
        "zai" | "z-ai" | "zhipuai" => Some("glm-4.7-flashx"),
        "minimax" => Some("minimax-m3"),
        "qwen" | "alibaba" => Some("qwen4-35b-a3b"),
        "xai" | "x-ai" => Some("grok-4.3"),
        "xiaomi" | "xiaomi-mimo" => Some("mimo-v2.6-flash"),
        "mistral" | "mistralai" => Some("mistral-5-nano"),
        "meta" => Some("muse-ember-1.0"),
        "tencent" => Some("hy4-flash"),
        "amazon" => Some("global.amazon.ergo-1.0"),
        _ => None,
    }
}

// An explicit vendor namespace wins over any family-like name behind a
// gateway. Never use the logging tool alone to infer a model vendor.
fn vendor_namespace(id: &str) -> Option<&str> {
    let id = id.strip_prefix("opencode/").unwrap_or(id);
    let vendor = if let Some((namespace, id)) = id.split_once('/') {
        match namespace {
            "models" if id.starts_with("gemini-") => "google",
            name => name,
        }
    } else {
        match id.split('-').next()? {
            "gpt" | "o1" | "o3" | "o4" => "openai",
            "claude" => "anthropic",
            "gemini" => "google",
            "kimi" => "moonshot",
            "deepseek" => "deepseek",
            "glm" => "zai",
            "minimax" => "minimax",
            "grok" => "xai",
            "mimo" => "xiaomi",
            "mistral" => "mistral",
            "muse" => "meta",
            "hy4" => "tencent",
            name if name.starts_with("qwen") => "qwen",
            "amazon" | "us.amazon.ergo" | "global.amazon.ergo" => "amazon",
            _ => return None,
        }
    };
    Some(vendor)
}

pub(super) fn vendor_rates(model: &str) -> Option<Rates> {
    published_rates(model_provider_default(model)?)
}

pub(crate) fn model_provider_default(model: &str) -> Option<&'static str> {
    let lower = model.trim().to_ascii_lowercase();
    provider_default(vendor_namespace(&lower)?)
}

// The event table stores a model ID, not a provider column. Keep the vendor
// on an opaque, unlisted ID only when losing it would lose the fallback rate.
pub(crate) fn model_with_vendor(model: Option<&str>, fallback: Option<&str>) -> Option<String> {
    let Some(id) = model else {
        return fallback.map(str::to_owned);
    };
    if let Some(vendor) = fallback.and_then(vendor_namespace)
        && id != CODEX_AUTO_REVIEW_MODEL
        && !id.contains('/')
        && vendor_namespace(id).is_none()
        && model_rates(id).is_none()
        && vendor_rates(id).is_none()
    {
        return Some(format!("{vendor}/{id}"));
    }
    Some(id.to_owned())
}

pub fn model_rates(model: &str) -> Option<Rates> {
    let model = model.trim();
    // Some providers publish mixed-case IDs (MiniMax-M4, DeepSeek-V4.1-Flash,
    // GLM-5.3-FlashX). Keep the original ID for grouping and export.
    let lowercase;
    let model = if model.bytes().any(|byte| byte.is_ascii_uppercase()) {
        lowercase = model.to_ascii_lowercase();
        lowercase.as_str()
    } else {
        model
    };
    let model = match model.split_once('/') {
        // A provider's Fast offering need not be the model vendor's
        // Highspeed offering. Keep the namespace for Console-only prices.
        Some(("opencode", id)) => return opencode_console_rates(id),
        Some(("openai", id))
            if id.starts_with("gpt-")
                || id.starts_with("o3")
                || id.starts_with("o4-")
                || id.starts_with("codex-") =>
        {
            id
        }
        Some(("anthropic", id)) if id.starts_with("claude-") => id,
        Some(("google" | "models", id)) if id.starts_with("gemini-") => id,
        Some(("moonshotai" | "moonshot", id)) if id.starts_with("kimi-") => id,
        Some(("deepseek" | "deepseek-ai", id)) if id.starts_with("deepseek-") => id,
        Some(("zai" | "z-ai" | "zhipuai", id)) if id.starts_with("glm-") => id,
        Some(("minimax", id)) if id.starts_with("minimax-") => id,
        Some(("qwen" | "alibaba", id)) if id.starts_with("qwen") => id,
        Some(("xai" | "x-ai", id)) if id.starts_with("grok-") => id,
        Some(("xiaomi" | "xiaomi-mimo", id)) if id.starts_with("mimo-") => id,
        Some(("mistral" | "mistralai", id)) if id.starts_with("mistral-") => id,
        Some(("meta", id)) if id.starts_with("muse-") => id,
        Some(("tencent", id)) if id.starts_with("hy4") => id,
        Some(_) => return None,
        None => model,
    };
    published_rates(without_snapshot_date(model)).or_else(|| {
        let base = without_reasoning_effort(model)?;
        published_rates(without_snapshot_date(base))
    })
}

// Published standard short-context text API rates (see docs/pricing.md).
// Input, output, cache read, standard write, extended write. A zero is a
// missing rate, never a free token. Match whole IDs before stripping effort.
pub(super) fn published_rates(model: &str) -> Option<Rates> {
    let (input, output, cache_read, cache_write, cache_write_extended) = match model {
        "gpt-6.3-astra" | "gpt-6.2-astra" => {
            (8_000_000, 40_000_000, 400_000, 10_000_000, 20_000_000)
        }
        "gpt-6.2-sol" | "gpt-6.1-sol" => (2_000_000, 10_000_000, 100_000, 2_500_000, 5_000_000),
        "gpt-6-astra" => (10_000_000, 50_000_000, 1_000_000, 12_500_000, 25_000_000),
        "gpt-6.1-terra" => (1_000_000, 5_000_000, 50_000, 1_250_000, 2_500_000),
        "gpt-6-luna" => (100_000, 500_000, 10_000, 125_000, 250_000),
        "gpt-6-sol" => (2_000_000, 10_000_000, 200_000, 2_500_000, 5_000_000),
        "gpt-5.6" | "gpt-5.6-sol" => (5_000_000, 30_000_000, 500_000, 6_250_000, 12_500_000),
        "gpt-5.6-terra" => (2_000_000, 12_000_000, 200_000, 2_500_000, 5_000_000),
        CODEX_AUTO_REVIEW_LUNA_MODEL => (200_000, 1_200_000, 20_000, 250_000, 500_000),
        "gpt-5.5" => (5_000_000, 30_000_000, 500_000, 0, 0),
        "gpt-5.5-pro" | "gpt-5.4-pro" => (30_000_000, 180_000_000, 0, 0, 0),
        "gpt-5.4" => (2_500_000, 15_000_000, 250_000, 0, 0),
        "gpt-5.4-mini" => (750_000, 4_500_000, 75_000, 0, 0),
        "gpt-5.4-nano" => (200_000, 1_250_000, 20_000, 0, 0),
        "gpt-5.3-codex" | "gpt-5.2-codex" | "gpt-5.2" => (1_750_000, 14_000_000, 175_000, 0, 0),
        "gpt-5.2-pro" => (21_000_000, 168_000_000, 0, 0, 0),
        "gpt-5.1" | "gpt-5.1-codex" | "gpt-5.1-codex-max" | "gpt-5-codex" | "gpt-5" => {
            (1_250_000, 10_000_000, 125_000, 0, 0)
        }
        "gpt-5-pro" => (15_000_000, 120_000_000, 0, 0, 0),
        "gpt-5-mini" | "gpt-5.1-codex-mini" => (250_000, 2_000_000, 25_000, 0, 0),
        "gpt-5-nano" => (50_000, 400_000, 5_000, 0, 0),
        "gpt-4.1" | "o3" => (2_000_000, 8_000_000, 500_000, 0, 0),
        "gpt-4.1-mini" => (400_000, 1_600_000, 100_000, 0, 0),
        "gpt-4.1-nano" => (100_000, 400_000, 25_000, 0, 0),
        "gpt-4o" => (2_500_000, 10_000_000, 1_250_000, 0, 0),
        "gpt-4o-mini" => (150_000, 600_000, 75_000, 0, 0),
        "o4-mini" => (1_100_000, 4_400_000, 275_000, 0, 0),
        "codex-mini-latest" => (1_500_000, 6_000_000, 375_000, 0, 0),
        // Antigravity turns display names such as "Gemini Carbon (High)"
        // into hyphenated IDs. Argon now routes to Carbon.
        "gemini-4-carbon" | "gemini-carbon" | "gemini-4-argon" | "gemini-argon" => {
            (4_000_000, 20_000_000, 200_000, 0, 0)
        }
        "gemini-4-neon" | "gemini-neon" => (3_000_000, 15_000_000, 150_000, 0, 0),
        "gemini-helium" | "gemini-4-hydrogen" | "gemini-hydrogen" => {
            (1_500_000, 7_500_000, 75_000, 0, 0)
        }
        // Google lists these discounted rates through December 31, 2026.
        "gemini-3.8-flash" | "gemini-3.7-flash" | "gemini-3.6-flash" => {
            (750_000, 3_750_000, 75_000, 0, 0)
        }
        "gemini-3.5-flash" => (1_500_000, 9_000_000, 150_000, 0, 0),
        "gemini-3.5-flash-lite" => (300_000, 2_500_000, 30_000, 0, 0),
        "gemini-3.1-pro-preview" | "gemini-3.1-pro-preview-customtools" => {
            (2_000_000, 12_000_000, 200_000, 0, 0)
        }
        "gemini-3.1-flash-lite" => (250_000, 1_500_000, 25_000, 0, 0),
        "gemini-3-flash-preview" => (500_000, 3_000_000, 50_000, 0, 0),
        "gemini-2.5-pro" => (1_250_000, 10_000_000, 125_000, 0, 0),
        "gemini-2.5-flash" => (300_000, 2_500_000, 30_000, 0, 0),
        "gemini-2.5-flash-lite" => (100_000, 400_000, 10_000, 0, 0),
        "kimi-k3.2-flash" => (300_000, 1_200_000, 6_000, 300_000, 600_000),
        "kimi-k3.1-pro" => (2_000_000, 10_000_000, 200_000, 2_000_000, 4_000_000),
        "kimi-k3.1-pro-highspeed" => (4_000_000, 20_000_000, 200_000, 4_000_000, 8_000_000),
        "kimi-k3" => (3_000_000, 15_000_000, 300_000, 3_000_000, 6_000_000),
        "kimi-k2.7-code" => (950_000, 4_000_000, 190_000, 0, 0),
        "kimi-k2.7-code-highspeed" => (1_900_000, 8_000_000, 380_000, 0, 0),
        "kimi-k2.6" => (950_000, 4_000_000, 160_000, 0, 0),
        "kimi-k2.5" => (600_000, 3_000_000, 100_000, 0, 0),
        // DeepSeek reference rates use the published peak tier.
        "deepseek-flash"
        | "deepseek-v4.1-flash"
        | "deepseek-v4.1-flash-1214"
        | "deepseek-v4.1-flash-1017"
        | "deepseek-v4-flash"
        | "deepseek-v4-flash-vision-exp" => (300_000, 1_200_000, 6_000, 0, 0),
        "deepseek-v4-pro" | "deepseek-v4-pro-0813" => (1_320_000, 3_960_000, 44_000, 0, 0),
        "glm-5.4" | "glm-5.3" | "glm-5.2" | "glm-5.1" => (1_400_000, 4_400_000, 260_000, 0, 0),
        "glm-5.3-flash" => (150_000, 500_000, 30_000, 0, 0),
        "glm-5.3-flashx" | "glm-5.3-flashx-legal" => (370_000, 1_250_000, 75_000, 0, 0),
        "glm-5" => (1_000_000, 3_200_000, 200_000, 0, 0),
        "glm-4.7" | "glm-4.6" | "glm-4.5" => (600_000, 2_200_000, 110_000, 0, 0),
        "glm-4.7-flashx" => (70_000, 400_000, 10_000, 0, 0),
        "glm-4.5-air" => (200_000, 1_100_000, 30_000, 0, 0),
        "glm-4.5-airx" => (1_100_000, 4_500_000, 220_000, 0, 0),
        "glm-4.5-x" => (2_200_000, 8_900_000, 450_000, 0, 0),
        "minimax-m4" => (800_000, 3_100_000, 50_000, 0, 0),
        "minimax-m4-highspeed" => (1_600_000, 6_200_000, 100_000, 0, 0),
        "minimax-m3.1-flash" => (150_000, 600_000, 15_000, 0, 0),
        "minimax-m3" | "minimax-m2.7" | "minimax-m2.5" => (300_000, 1_200_000, 60_000, 0, 0),
        "claude-fable-5-2" | "claude-mythos-5-2" => {
            (8_000_000, 40_000_000, 200_000, 10_000_000, 16_000_000)
        }
        "claude-fable-5-1" | "claude-mythos-5-1" => {
            (10_000_000, 50_000_000, 250_000, 12_500_000, 20_000_000)
        }
        "claude-fable-5" | "claude-mythos-5" => {
            (10_000_000, 50_000_000, 1_000_000, 12_500_000, 20_000_000)
        }
        "claude-opus-5-6" | "claude-opus-5.6" | "claude-opus-5-5" => {
            (4_000_000, 20_000_000, 200_000, 5_000_000, 8_000_000)
        }
        "claude-sonnet-5-6" | "claude-sonnet-5.6" | "claude-sonnet-5-5" => {
            (2_000_000, 10_000_000, 100_000, 2_500_000, 4_000_000)
        }
        "claude-haiku-5-5" => (100_000, 500_000, 10_000, 125_000, 200_000),
        "claude-opus-5" | "claude-opus-4-8" | "claude-opus-4-7" | "claude-opus-4-6"
        | "claude-opus-4-5" => (5_000_000, 25_000_000, 500_000, 6_250_000, 10_000_000),
        "claude-opus-4-1" | "claude-opus-4" => {
            (15_000_000, 75_000_000, 1_500_000, 18_750_000, 30_000_000)
        }
        "claude-sonnet-5" => (2_000_000, 10_000_000, 200_000, 2_500_000, 4_000_000),
        "claude-sonnet-4-6" | "claude-sonnet-4-5" | "claude-sonnet-4" => {
            (3_000_000, 15_000_000, 300_000, 3_750_000, 6_000_000)
        }
        "claude-haiku-4-5" => (1_000_000, 5_000_000, 100_000, 1_250_000, 2_000_000),
        // Model Studio International. Prefer implicit reads when supported.
        "qwen4-max" => (1_500_000, 4_500_000, 75_000, 1_875_000, 3_000_000),
        "qwen4-35b-a3b" => (60_000, 360_000, 3_000, 75_000, 120_000),
        "qwen3.8-max" | "qwen3.8-max-0902" => (2_000_000, 6_000_000, 250_000, 2_500_000, 0),
        "qwen3.8-flash" => (150_000, 470_000, 16_000, 200_000, 0),
        "qwen3.8-omni-flash" => (150_000, 470_000, 16_000, 0, 0),
        "qwen3.7-max" => (2_500_000, 7_500_000, 500_000, 3_125_000, 0),
        "qwen3.7-plus" => (400_000, 1_600_000, 80_000, 500_000, 0),
        "qwen3.7-flash" => (30_000, 130_000, 6_000, 38_000, 0),
        "qwen3.6-plus" => (500_000, 3_000_000, 50_000, 625_000, 0),
        "qwen3.5-plus" => (400_000, 2_400_000, 40_000, 500_000, 0),
        "grok-4.7" | "grok-4.7-latest" | "grok-4.6" | "grok-4.6-latest" => {
            (2_000_000, 6_000_000, 500_000, 0, 0)
        }
        "grok-4.5" | "grok-4.5-latest" | "grok-build-latest" => {
            (2_000_000, 6_000_000, 300_000, 0, 0)
        }
        "grok-4.3" | "grok-4.3-latest" => (1_250_000, 2_500_000, 200_000, 0, 0),
        "mimo-v2.6-pro" | "mimo-v2.5-pro" => (435_000, 870_000, 3_600, 0, 0),
        "mimo-v2.6-pro-ultraspeed" => (4_350_000, 8_700_000, 36_000, 0, 0),
        "mimo-v2.6-flash" | "mimo-v2.5" => (140_000, 280_000, 2_800, 0, 0),
        "mistral-5-flash" | "mistral-5-0-flash" => (210_000, 600_000, 25_000, 0, 0),
        "mistral-5-nano" | "mistral-5-0-nano" => (105_000, 300_000, 12_500, 0, 0),
        "mistral-large-4" | "mistral-large-4-0" => (700_000, 2_100_000, 70_000, 0, 0),
        "mistral-small-4" => (150_000, 600_000, 0, 0, 0),
        "muse-ember-1.1" => (70_000, 350_000, 2_000, 0, 0),
        "muse-ember-1.0" => (100_000, 500_000, 4_000, 0, 0),
        "muse-spark-1.3" | "muse-spark-1.2" | "muse-spark-1.1" => {
            (1_250_000, 4_250_000, 150_000, 0, 0)
        }
        "muse-wonder-1.0" => (4_000_000, 20_000_000, 200_000, 0, 0),
        "hy4" | "hy4-preview" => (834_000, 2_501_000, 42_000, 0, 0),
        "hy4-flash" => (70_000, 281_000, 3_000, 0, 0),
        "global.amazon.ergo-1.0" => (1_000_000, 3_000_000, 30_000, 1_250_000, 0),
        "us.amazon.ergo-1.0" | "amazon-ergo-1.0" => (1_100_000, 3_300_000, 33_000, 1_375_000, 0),
        _ => return None,
    };
    Some(Rates {
        input,
        output,
        cache_read,
        cache_write,
        cache_write_extended,
    })
}

// Only for explicit OpenCode Console routes without a vendor reference
// under this ID. OpenCode as the logging tool alone is insufficient.
pub(crate) fn opencode_console_rates(id: &str) -> Option<Rates> {
    let (input, output, cache_read, cache_write) = match id {
        "gpt-5.3-codex-spark" => (1_750_000, 14_000_000, 175_000, 0),
        "deepseek-v4.1-flash-fast" => (600_000, 2_400_000, 12_000, 0),
        "deepseek-v4.1-flash-ultra-fast" => (1_200_000, 4_800_000, 24_000, 0),
        "glm-5.3-fast" => (2_800_000, 8_800_000, 520_000, 0),
        "kimi-k3.1-pro-fast" => (4_000_000, 20_000_000, 400_000, 4_000_000),
        "grok-build-0.1" => (1_000_000, 2_000_000, 200_000, 0),
        "nemotron-3.5-super-vl" => (150_000, 500_000, 20_000, 0),
        _ => return None,
    };
    Some(Rates {
        input,
        output,
        cache_read,
        cache_write,
        cache_write_extended: 0,
    })
}

fn without_reasoning_effort(model: &str) -> Option<&str> {
    let (base, effort) = model.rsplit_once([':', '@']).or_else(|| {
        if model.starts_with("gpt-") || model.starts_with("gemini-") || model.starts_with("claude-")
        {
            model.rsplit_once('-')
        } else {
            None
        }
    })?;
    matches!(
        effort,
        "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
    )
    .then_some(base)
}

fn without_snapshot_date(model: &str) -> &str {
    for (length, format) in [(8, "%Y%m%d"), (10, "%Y-%m-%d")] {
        let Some(split) = model.len().checked_sub(length) else {
            continue;
        };
        if let Some((base, suffix)) = model.split_at_checked(split)
            && let Some(base) = base.strip_suffix('-')
            && suffix.starts_with("20")
            && chrono::NaiveDate::parse_from_str(suffix, format).is_ok()
        {
            return base;
        }
    }
    model
}
