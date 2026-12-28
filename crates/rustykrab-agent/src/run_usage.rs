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

/// The last result envelope counts the whole run. A run ended before it has
/// only its messages, each printed once per content block with its usage
/// repeated, so the last seen stands for the message.
fn claude(events: impl Iterator<Item = Value>) -> Option<PromptUsage> {
    let mut envelope = None;
    let mut messages: Vec<(String, PromptUsage)> = Vec::new();
    for (n, event) in events.enumerate() {
        match event["type"].as_str() {
            Some("result") if event["usage"].is_object() => {
                envelope = Some(PromptUsage::from_claude(&event["usage"]));
            }
            Some("assistant") if event["message"]["usage"].is_object() => {
                let message = &event["message"];
                let id = message["id"]
                    .as_str()
                    .map_or_else(|| format!("event-{n}"), str::to_string);
                let usage = PromptUsage::from_claude(&message["usage"]);
                match messages.iter_mut().find(|(seen, _)| *seen == id) {
                    Some(message) => message.1 = usage,
                    None => messages.push((id, usage)),
                }
            }
            _ => {}
        }
    }
    envelope.or_else(|| {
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
            (200, 100, 10)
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
        assert_eq!((usage.prompt, usage.cache_read), (110, 90));

        let whole = format!(
            "{cut_short}\n{}",
            r#"{"type":"result","usage":{"input_tokens":5,"cache_read_input_tokens":15,"output_tokens":2}}"#
        );
        let usage = read(WorkerKind::ClaudeCode, whole.as_bytes()).unwrap();
        assert_eq!((usage.prompt, usage.cache_read), (20, 15));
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
