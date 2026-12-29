//! An agent session, whichever program wrote it, as one list of entries.
//!
//! Five shapes are read, told apart line by line, so a log that holds more
//! than one (a run log's marker line, then the agent's own stream) needs no
//! declared format:
//!
//! - a RustyKrab run log: `rustykrab.*` lines around one of the next three;
//! - a local worker's messages (`rustykrab_core::types::Message`);
//! - Claude Code, both `--output-format stream-json` and the session file it
//!   keeps under `projects/`;
//! - `codex exec --json` events;
//! - the rollout file Codex keeps under `sessions/`.
//!
//! What cannot be carried is counted, never dropped silently: reasoning a
//! provider withheld (Claude signs its thinking and sends no text, Codex
//! encrypts it) and lines of a type this reader does not know.

use std::collections::{BTreeMap, HashSet};

use rustykrab_core::types::{ContentBlock, Message, MessageContent, Role};
use serde_json::Value;

/// One thing that happened in a session.
#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    /// Instructions the program gave its model.
    System(String),
    User(String),
    Assistant(String),
    /// Reasoning whose text the provider did return.
    Reasoning(String),
    /// What the agent wrote of everything before it when its context filled.
    Summary(String),
    Call {
        id: String,
        tool: String,
        args: Value,
    },
    Result {
        /// The [`Entry::Call`] it answers.
        id: String,
        text: String,
        /// `None` when the program did not say.
        ok: Option<bool>,
        exit: Option<i64>,
    },
    /// An error or notice of the program itself.
    Note(String),
}

/// A whole session.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Session {
    pub worker: Option<String>,
    pub kind: Option<String>,
    /// Where the agent worked, when its log says.
    pub cwd: Option<String>,
    pub entries: Vec<Entry>,
    /// Reasoning blocks whose text the provider withheld.
    pub withheld_reasoning: usize,
    /// Lines of each type that carried no entry and are not known to be
    /// bookkeeping, so a reader sees what the transcript leaves out.
    pub unread: BTreeMap<String, usize>,
    /// The capture was cut short: the run was stopped or timed out.
    pub incomplete: bool,
    /// The agent's task list as it last stood: text, and whether done.
    pub tasks: Vec<(String, bool)>,
}

/// Line types that hold bookkeeping only (usage, rate limits, UI state).
const BOOKKEEPING: [&str; 29] = [
    "rustykrab.native_observations",
    "thread.started",
    "turn.started",
    "turn.completed",
    "rate_limit_event",
    "stream_event",
    "queue-operation",
    "last-prompt",
    "file-history-snapshot",
    "atis-latch",
    "api-request-shape",
    "api-request-blob",
    "api-request",
    "cost-state",
    "summary",
    "ai-title",
    "custom-title",
    "agent-name",
    "mode",
    "permission-mode",
    "pr-link",
    "progress",
    "event_msg",
    "world_state",
    "turn_context",
    "token_usage_record",
    "tool_progress",
    "tool_use_summary",
    "control_response",
];

/// How Claude Code opens the summary it continues a full context from.
const CONTINUED: &str = "This session is being continued from a previous conversation";

impl Session {
    pub fn parse(log: &str) -> Session {
        let mut out = Session::default();
        // Open `codex exec` items, whose call is recorded when it starts.
        let mut open: HashSet<String> = HashSet::new();
        for line in log.lines().filter(|l| !l.trim().is_empty()) {
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                *out.unread.entry("not JSON".into()).or_default() += 1;
                continue;
            };
            out.line(&v, &mut open);
        }
        out
    }

    fn line(&mut self, v: &Value, open: &mut HashSet<String>) {
        let Some(kind) = v["type"].as_str() else {
            match serde_json::from_value::<Message>(v.clone()) {
                Ok(message) => self.message(message),
                Err(_) => *self.unread.entry("untyped".into()).or_default() += 1,
            }
            return;
        };
        match kind {
            "rustykrab.invocation" => {
                self.worker = string(&v["worker"]).or(self.worker.take());
                self.kind = string(&v["kind"]).or(self.kind.take());
                self.incomplete |= v["capture_complete"] == Value::Bool(false);
            }
            "rustykrab.stderr" => self.push_text(Entry::Note, &v["text"]),
            "system" => {
                if self.cwd.is_none() {
                    self.cwd = string(&v["cwd"]);
                }
            }
            "assistant" | "user" => {
                if self.cwd.is_none() {
                    self.cwd = string(&v["cwd"]);
                }
                let content = &v["message"]["content"];
                // The session file flags it; the event stream does not.
                let text = blocks_text(content);
                if v["isCompactSummary"] == Value::Bool(true)
                    || (kind == "user" && text.starts_with(CONTINUED))
                {
                    self.entries.push(Entry::Summary(text));
                } else if v["parent_tool_use_id"].is_string() || v["isSidechain"] == true {
                    self.sub_agent(content);
                } else {
                    self.claude(kind == "assistant", content);
                }
            }
            "attachment" => self.attachment(&v["attachment"]),
            // The final text repeats the last assistant message; only a
            // failure says something new.
            "result" => {
                if v["is_error"] == Value::Bool(true) {
                    let why = string(&v["result"])
                        .or_else(|| string(&v["subtype"]))
                        .unwrap_or_default();
                    self.entries.push(Entry::Note(format!("ended: {why}")));
                }
            }
            "item.started" | "item.updated" | "item.completed" => {
                self.codex_item(&v["item"], kind == "item.completed", open)
            }
            "turn.failed" => self.push_text(Entry::Note, &v["error"]["message"]),
            "error" => self.push_text(Entry::Note, &v["message"]),
            "session_meta" => {
                self.cwd = string(&v["payload"]["cwd"]).or(self.cwd.take());
                self.kind.get_or_insert_with(|| "codex".into());
            }
            "response_item" => self.codex_response(&v["payload"]),
            "compacted" => match string(&v["payload"]["message"]) {
                Some(text) => self.entries.push(Entry::Summary(text)),
                None => self.entries.push(Entry::Note(
                    "Codex compacted its context here; its summary is encrypted.".into(),
                )),
            },
            other if BOOKKEEPING.contains(&other) => {}
            other => *self.unread.entry(other.to_string()).or_default() += 1,
        }
    }

    fn push_text(&mut self, entry: fn(String) -> Entry, text: &Value) {
        if let Some(text) = text.as_str().filter(|t| !t.trim().is_empty()) {
            self.entries.push(entry(text.to_string()));
        }
    }

    /// A local worker's message.
    fn message(&mut self, message: Message) {
        match message.content {
            MessageContent::Text(text) => self.say(message.role, text),
            MessageContent::MultiPart(blocks) => {
                let text = blocks
                    .into_iter()
                    .map(|b| match b {
                        ContentBlock::Text { text } => text,
                        _ => "[non-text content]".to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                self.say(message.role, text);
            }
            MessageContent::ToolCall(call) => self.call(call.id, call.name, call.arguments),
            MessageContent::MultiToolCall(calls) => {
                for call in calls {
                    self.call(call.id, call.name, call.arguments);
                }
            }
            MessageContent::ToolResult(result) => {
                let exit = result.output["exit_code"].as_i64();
                self.entries.push(Entry::Result {
                    id: result.call_id,
                    text: output_text(&result.output),
                    ok: Some(!result.is_error && exit.unwrap_or(0) == 0),
                    exit,
                });
            }
        }
    }

    fn say(&mut self, role: Role, text: String) {
        if text.trim().is_empty() {
            return;
        }
        self.entries.push(match role {
            Role::System => Entry::System(text),
            Role::Assistant => Entry::Assistant(text),
            _ => Entry::User(text),
        });
    }

    fn call(&mut self, id: String, tool: String, args: Value) {
        // Both agents rewrite their whole list on each change.
        let list = args["todos"].as_array().or_else(|| args["plan"].as_array());
        if let Some(list) = list {
            self.tasks = list
                .iter()
                .filter_map(|t| {
                    let text = string(&t["content"]).or_else(|| string(&t["step"]))?;
                    Some((text, t["status"] == "completed"))
                })
                .collect();
        }
        self.entries.push(Entry::Call { id, tool, args });
    }

    /// What reached Claude Code while it worked: the person's own messages,
    /// other agents' and background tasks' reports. Its other attachments
    /// are context the program adds.
    fn attachment(&mut self, a: &Value) {
        if a["type"] != "queued_command" {
            return;
        }
        let text = blocks_text(&a["prompt"]);
        if text.trim().is_empty() {
            return;
        }
        let from = a["origin"]["kind"].as_str().unwrap_or("human");
        if a["commandMode"] == "prompt" && from == "human" {
            self.entries.push(Entry::User(text));
        } else {
            self.entries
                .push(Entry::Note(format!("message from {from}: {text}")));
        }
    }

    /// A sub-agent's turn inside the session. Its calls are the session's
    /// work; its words are neither the person's nor the agent's.
    fn sub_agent(&mut self, content: &Value) {
        let from = self.entries.len();
        self.claude(true, content);
        for entry in &mut self.entries[from..] {
            if let Entry::Assistant(text) = entry {
                *entry = Entry::Note(format!("in a sub-agent: {text}"));
            }
        }
    }

    /// Claude Code's content: a string, or blocks.
    fn claude(&mut self, assistant: bool, content: &Value) {
        let role = if assistant {
            Role::Assistant
        } else {
            Role::User
        };
        if let Some(text) = content.as_str() {
            return self.say(role, text.to_string());
        }
        for block in content.as_array().into_iter().flatten() {
            match block["type"].as_str().unwrap_or_default() {
                "text" => self.say(role, string(&block["text"]).unwrap_or_default()),
                "thinking" => match string(&block["thinking"]) {
                    Some(text) => self.entries.push(Entry::Reasoning(text)),
                    None => self.withheld_reasoning += 1,
                },
                "redacted_thinking" => self.withheld_reasoning += 1,
                "tool_use" | "server_tool_use" => self.call(
                    string(&block["id"]).unwrap_or_default(),
                    string(&block["name"]).unwrap_or_default(),
                    block["input"].clone(),
                ),
                "tool_result" => {
                    let text = blocks_text(&block["content"]);
                    let failed = block["is_error"] == Value::Bool(true);
                    let exit = failed
                        .then(|| text.strip_prefix("Exit code "))
                        .flatten()
                        .and_then(|t| t.lines().next()?.trim().parse().ok());
                    self.entries.push(Entry::Result {
                        id: string(&block["tool_use_id"]).unwrap_or_default(),
                        text,
                        ok: Some(!failed),
                        exit,
                    });
                }
                other => *self.unread.entry(format!("block {other}")).or_default() += 1,
            }
        }
    }

    /// A `codex exec --json` item. One that never completed keeps its call
    /// and has no result.
    fn codex_item(&mut self, item: &Value, done: bool, open: &mut HashSet<String>) {
        let id = string(&item["id"]).unwrap_or_default();
        let kind = item["type"].as_str().unwrap_or_default();
        let (tool, args) = match kind {
            "agent_message" | "reasoning" | "error" => {
                if done {
                    match kind {
                        "agent_message" => self.push_text(Entry::Assistant, &item["text"]),
                        "reasoning" => self.push_text(Entry::Reasoning, &item["text"]),
                        _ => self.push_text(Entry::Note, &item["message"]),
                    }
                }
                return;
            }
            "todo_list" => {
                self.tasks = item["items"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|t| {
                        Some((string(&t["text"])?, t["completed"] == Value::Bool(true)))
                    })
                    .collect();
                return;
            }
            "command_execution" => (
                "shell".to_string(),
                serde_json::json!({"command": unwrap_shell(&item["command"])}),
            ),
            "file_change" => (
                "file_change".to_string(),
                serde_json::json!({"changes": item["changes"]}),
            ),
            "mcp_tool_call" => (
                format!(
                    "{}/{}",
                    item["server"].as_str().unwrap_or("mcp"),
                    item["tool"].as_str().unwrap_or("tool")
                ),
                item["arguments"].clone(),
            ),
            "web_search" => (
                "web_search".to_string(),
                serde_json::json!({"query": item["query"]}),
            ),
            other => {
                if done {
                    *self.unread.entry(format!("item {other}")).or_default() += 1;
                }
                return;
            }
        };
        if open.insert(id.clone()) {
            self.call(id.clone(), tool, args);
        }
        if !done {
            return;
        }
        open.remove(&id);
        let text = match kind {
            "command_execution" => string(&item["aggregated_output"]).unwrap_or_default(),
            "mcp_tool_call" if !item["error"].is_null() => output_text(&item["error"]),
            "mcp_tool_call" => blocks_text(&item["result"]["content"]),
            _ => String::new(),
        };
        self.entries.push(Entry::Result {
            id,
            text,
            ok: item["status"].as_str().map(|s| s == "completed"),
            exit: item["exit_code"].as_i64(),
        });
    }

    /// One item of a Codex rollout file.
    fn codex_response(&mut self, p: &Value) {
        let id = string(&p["call_id"])
            .or_else(|| string(&p["id"]))
            .unwrap_or_default();
        match p["type"].as_str().unwrap_or_default() {
            "message" => {
                let text = blocks_text(&p["content"]);
                self.say(
                    match p["role"].as_str() {
                        Some("assistant") => Role::Assistant,
                        Some("user") => Role::User,
                        _ => Role::System,
                    },
                    text,
                );
            }
            "reasoning" => {
                let text = blocks_text(&p["summary"]);
                if text.trim().is_empty() {
                    self.withheld_reasoning += 1;
                } else {
                    self.entries.push(Entry::Reasoning(text));
                }
            }
            "function_call" => {
                let raw = p["arguments"].as_str().unwrap_or_default();
                let args = serde_json::from_str(raw).unwrap_or_else(|_| Value::from(raw));
                self.call(id, string(&p["name"]).unwrap_or_default(), args);
            }
            "custom_tool_call" => self.call(
                id,
                string(&p["name"]).unwrap_or_default(),
                p["input"].clone(),
            ),
            "local_shell_call" => self.call(id, "shell".into(), p["action"].clone()),
            "web_search_call" => self.call(id, "web_search".into(), p["action"].clone()),
            "function_call_output" | "custom_tool_call_output" => {
                let text = match &p["output"] {
                    Value::Array(_) => blocks_text(&p["output"]),
                    other => output_text(other),
                };
                let (ok, exit) = codex_status(&text);
                self.entries.push(Entry::Result { id, text, ok, exit });
            }
            other => {
                *self
                    .unread
                    .entry(format!("response item {other}"))
                    .or_default() += 1
            }
        }
    }
}

/// How a Codex call ended, from the text its session file keeps: older ones
/// say "Process exited with code 1", current ones "Script failed" or
/// "Script completed" and, for a command, its exit code in the output's
/// JSON.
fn codex_status(text: &str) -> (Option<bool>, Option<i64>) {
    // Only what Codex itself says: a command may print the same words.
    let (head, printed) = text.split_once("Output:\n").unwrap_or((text, text));
    let exit = head
        .split("Process exited with code ")
        .nth(1)
        .and_then(|t| t.split_whitespace().next()?.parse().ok())
        .or_else(|| {
            // One object, or one after another.
            serde_json::Deserializer::from_str(printed)
                .into_iter::<Value>()
                .map_while(Result::ok)
                .filter(|v| !v["chunk_id"].is_null() || !v["wall_time_seconds"].is_null())
                .filter_map(|v| v["exit_code"].as_i64())
                .max_by_key(|code| *code != 0)
        });
    let ok = if text.starts_with("Script failed") {
        Some(false)
    } else {
        exit.map(|e| e == 0)
            .or_else(|| text.starts_with("Script completed").then_some(true))
    };
    (ok, exit)
}

fn string(v: &Value) -> Option<String> {
    v.as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
}

/// The text of a list of content blocks, or of a plain string.
fn blocks_text(v: &Value) -> String {
    match v {
        Value::Array(blocks) => blocks
            .iter()
            .map(|b| match b["text"].as_str() {
                Some(text) => text.to_string(),
                None => format!("[{}]", b["type"].as_str().unwrap_or("content")),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => output_text(other),
    }
}

/// A tool's output as a person would read it: a command's two streams, a
/// file's content, else the JSON itself.
fn output_text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Object(map) if map.contains_key("stdout") || map.contains_key("stderr") => {
            let mut parts = Vec::new();
            for (key, value) in map {
                match value.as_str() {
                    Some("") => {}
                    Some(text) if key == "stdout" => parts.insert(0, text.to_string()),
                    Some(text) => parts.push(format!("[{key}]\n{text}")),
                    None if key == "exit_code" => {}
                    None => parts.push(format!("[{key}] {value}")),
                }
            }
            parts.join("\n")
        }
        Value::Object(map) if map.len() == 1 && map["content"].is_string() => {
            map["content"].as_str().unwrap_or_default().to_string()
        }
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    }
}

/// The command inside Codex's `/bin/zsh -lc '...'` display.
fn unwrap_shell(v: &Value) -> String {
    let shown = match v {
        Value::Array(parts) => {
            return parts
                .last()
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into()
        }
        other => other.as_str().unwrap_or_default(),
    };
    for quote in ['\'', '"'] {
        if let Some((shell, rest)) = shown.split_once(&format!(" -lc {quote}")) {
            if let Some(inner) = rest.strip_suffix(quote).filter(|_| !shell.contains(' ')) {
                return match quote {
                    '\'' => inner.replace(r"'\''", "'").replace("'\"'\"'", "'"),
                    _ => inner.replace("\\\"", "\"").replace("\\$", "$"),
                };
            }
        }
    }
    shown.to_string()
}
