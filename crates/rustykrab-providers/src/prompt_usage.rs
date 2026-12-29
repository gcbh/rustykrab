//! What a native CLI says its prompt cost, and how much of it was cached.
//!
//! The two CLIs count differently. Claude's `input_tokens` leaves out what
//! was read from or written to its cache; Codex's includes what was read.
//! [`PromptUsage`] states both the same way, so a cache rate means the same
//! thing for either.

use serde::Serialize;
use serde_json::Value;

/// Token counts of one or more model calls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct PromptUsage {
    /// Every prompt token: uncached, read from cache and written to it.
    pub prompt: u64,
    /// The part of `prompt` read from the provider's cache.
    pub cache_read: u64,
    /// The part of `prompt` written to the cache.
    pub cache_write: u64,
    /// `None` when only early, partial counts were reported.
    pub output: Option<u64>,
}

impl PromptUsage {
    /// A Claude Code `usage` object.
    pub fn from_claude(usage: &Value) -> Self {
        let cache_read = count(usage, "cache_read_input_tokens");
        let cache_write = count(usage, "cache_creation_input_tokens");
        Self {
            prompt: count(usage, "input_tokens")
                .saturating_add(cache_read)
                .saturating_add(cache_write),
            cache_read,
            cache_write,
            output: Some(count(usage, "output_tokens")),
        }
    }

    /// A Claude Code result envelope's `modelUsage`: totals per model for the
    /// whole session, subagents included. `None` when the envelope has none.
    pub fn from_claude_models(models: &Value) -> Option<Self> {
        models
            .as_object()?
            .values()
            .map(|model| {
                let cache_read = count(model, "cacheReadInputTokens");
                let cache_write = count(model, "cacheCreationInputTokens");
                Self {
                    prompt: count(model, "inputTokens")
                        .saturating_add(cache_read)
                        .saturating_add(cache_write),
                    cache_read,
                    cache_write,
                    output: Some(count(model, "outputTokens")),
                }
            })
            .reduce(Self::plus)
    }

    /// A Codex `turn.completed` event's `usage` object.
    pub fn from_codex(usage: &Value) -> Self {
        Self {
            prompt: count(usage, "input_tokens"),
            cache_read: count(usage, "cached_input_tokens"),
            cache_write: count(usage, "cache_write_input_tokens"),
            output: Some(count(usage, "output_tokens")),
        }
    }

    #[must_use]
    pub fn plus(self, other: Self) -> Self {
        Self {
            prompt: self.prompt.saturating_add(other.prompt),
            cache_read: self.cache_read.saturating_add(other.cache_read),
            cache_write: self.cache_write.saturating_add(other.cache_write),
            output: self
                .output
                .zip(other.output)
                .map(|(a, b)| a.saturating_add(b)),
        }
    }

    /// Share of the prompt read from cache, in whole percent. `None` when no
    /// prompt was reported, which is not the same as nothing cached.
    pub fn cached_percent(&self) -> Option<u64> {
        (self.prompt > 0).then(|| self.cache_read.saturating_mul(100) / self.prompt)
    }

    /// One log line for a model turn a native CLI answered.
    pub(crate) fn log_turn(&self, provider: &str, model: Option<&str>, elapsed_ms: u64) {
        tracing::info!(
            provider,
            model,
            prompt_tokens = self.prompt,
            cache_read_tokens = self.cache_read,
            cache_write_tokens = self.cache_write,
            cached_percent = self.cached_percent(),
            output_tokens = self.output,
            elapsed_ms,
            "CLI model turn usage"
        );
    }
}

fn count(usage: &Value, key: &str) -> u64 {
    usage[key].as_u64().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn both_clis_state_the_whole_prompt_and_its_cached_part() {
        let claude = PromptUsage::from_claude(&json!({"input_tokens":10,"output_tokens":5,
            "cache_read_input_tokens":80,"cache_creation_input_tokens":10}));
        assert_eq!((claude.prompt, claude.cached_percent()), (100, Some(80)));
        let codex = PromptUsage::from_codex(
            &json!({"input_tokens":100,"cached_input_tokens":80,"cache_write_input_tokens":7,"output_tokens":5}),
        );
        assert_eq!(codex.cache_write, 7);
        assert_eq!((codex.prompt, codex.cached_percent()), (100, Some(80)));
        assert_eq!(claude.plus(codex).cache_read, 160);
    }

    #[test]
    fn no_reported_usage_is_not_a_zero_cache_rate() {
        assert_eq!(PromptUsage::from_codex(&Value::Null).cached_percent(), None);
    }
}
