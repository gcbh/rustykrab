//! What a native run's prompts cost and how much the provider had cached,
//! read from the event stream the CLI printed.
//!
//! This sits beside `RunUsage`, whose `tokens` drives routing and learned
//! effort and keeps its own definition.

use rustykrab_core::work::WorkerKind;
use rustykrab_providers::PromptUsage;
use serde_json::Value;

/// The usage of one captured invocation, `None` when it reported none.
pub(crate) fn read(kind: WorkerKind, stdout: &[u8]) -> Option<PromptUsage> {
    let text = String::from_utf8_lossy(stdout);
    let events = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok());
    match kind {
        WorkerKind::Codex => events
            .filter(|e| e["type"] == "turn.completed" && e["usage"].is_object())
            .map(|e| PromptUsage::from_codex(&e["usage"]))
            .reduce(PromptUsage::plus),
        _ => claude(events),
    }
}

/// A background subagent that finishes starts another turn, so a run can print
/// several result envelopes. `usage` covers one of them and leaves subagents
/// out; `modelUsage` is the session's running total with them in, so the last
/// one counts the run. (A resumed session would carry its earlier turns there;
/// workers always start a new one.) Without `modelUsage` the envelopes add up.
///
/// A run ended before any envelope has only its messages, each printed once
/// per content block with its usage repeated, so the last seen stands for the
/// message. Their output counts are taken early, so output is left unknown.
fn claude(events: impl Iterator<Item = Value>) -> Option<PromptUsage> {
    let mut whole = None;
    let mut envelopes: Option<PromptUsage> = None;
    let mut messages: Vec<(String, PromptUsage)> = Vec::new();
    for (n, event) in events.enumerate() {
        match event["type"].as_str() {
            Some("result") => {
                whole = PromptUsage::from_claude_models(&event["modelUsage"]).or(whole);
                if event["usage"].is_object() {
                    let usage = PromptUsage::from_claude(&event["usage"]);
                    envelopes = Some(envelopes.map_or(usage, |sum| sum.plus(usage)));
                }
            }
            Some("assistant") if event["message"]["usage"].is_object() => {
                let message = &event["message"];
                let id = message["id"]
                    .as_str()
                    .map_or_else(|| format!("event-{n}"), str::to_string);
                let usage = PromptUsage {
                    output: None,
                    ..PromptUsage::from_claude(&message["usage"])
                };
                match messages.iter_mut().find(|(seen, _)| *seen == id) {
                    Some(message) => message.1 = usage,
                    None => messages.push((id, usage)),
                }
            }
            _ => {}
        }
    }
    whole.or(envelopes).or_else(|| {
        messages
            .into_iter()
            .map(|(_, usage)| usage)
            .reduce(PromptUsage::plus)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_turns_are_added_up() {
        let out = br#"{"type":"turn.completed","usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":5}}
not json
{"type":"turn.completed","usage":{"input_tokens":100,"cached_input_tokens":80,"output_tokens":5}}"#;
        let usage = read(WorkerKind::Codex, out).unwrap();
        assert_eq!(
            (usage.prompt, usage.cache_read, usage.output),
            (200, 100, Some(10))
        );
        assert_eq!(usage.cached_percent(), Some(50));
    }

    #[test]
    fn a_claude_envelope_outranks_messages_and_messages_count_once() {
        let turn = |id: &str, read: u32| {
            format!(
                r#"{{"type":"assistant","message":{{"id":"{id}","usage":{{"input_tokens":10,"cache_read_input_tokens":{read},"output_tokens":1}}}}}}"#
            )
        };
        let cut_short = [turn("a", 0), turn("a", 0), turn("b", 90)].join("\n");
        let usage = read(WorkerKind::ClaudeCode, cut_short.as_bytes()).unwrap();
        assert_eq!(
            (usage.prompt, usage.cache_read, usage.output),
            (110, 90, None)
        );

        let whole = format!(
            "{cut_short}\n{}",
            r#"{"type":"result","usage":{"input_tokens":5,"cache_read_input_tokens":15,"output_tokens":2}}"#
        );
        let usage = read(WorkerKind::ClaudeCode, whole.as_bytes()).unwrap();
        assert_eq!((usage.prompt, usage.cache_read), (20, 15));
    }

    /// The counts of a real run whose background subagent started a second turn.
    #[test]
    fn a_claude_run_with_a_background_subagent_counts_every_segment() {
        let models = r#","modelUsage":{"m":{"inputTokens":12,"outputTokens":452,"cacheReadInputTokens":145770,"cacheCreationInputTokens":63008}}"#;
        let run = |models: &str| {
            format!(
                r#"{{"type":"result","usage":{{"input_tokens":4,"cache_creation_input_tokens":23429,"cache_read_input_tokens":66171,"output_tokens":267}}{models}}}
{{"type":"result","usage":{{"input_tokens":4,"cache_creation_input_tokens":550,"cache_read_input_tokens":45142,"output_tokens":4}}{models}}}"#
            )
        };
        let usage = read(WorkerKind::ClaudeCode, run(models).as_bytes()).unwrap();
        assert_eq!(
            (usage.prompt, usage.cache_read, usage.output),
            (208_790, 145_770, Some(452))
        );
        let usage = read(WorkerKind::ClaudeCode, run("").as_bytes()).unwrap();
        assert_eq!((usage.prompt, usage.output), (135_300, Some(271)));
    }

    #[test]
    fn a_run_that_reported_nothing_has_no_usage() {
        assert_eq!(
            read(WorkerKind::Codex, b"{\"type\":\"turn.started\"}"),
            None
        );
        assert_eq!(read(WorkerKind::ClaudeCode, b""), None);
    }
}
