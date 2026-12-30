use super::*;
use chrono::Utc;
use rustykrab_core::work::Evidence;

/// The same short session as each program logs it: say, run a command that
/// fails, say, read a file, conclude.
const CLAUDE: &str = r#"{"type":"system","subtype":"init","cwd":"/w/old"}
{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"","signature":"abc"}]}}
{"type":"assistant","message":{"content":[{"type":"text","text":"I'll run it."},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"cd /w/old && cargo test"}}]}}
{"type":"user","message":{"content":[{"type":"tool_result","content":"Exit code 101\ntest a::b FAILED","is_error":true,"tool_use_id":"t1"}]}}
{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t2","name":"Read","input":{"file_path":"/w/old/src/a.rs"}}]}}
{"type":"user","message":{"content":[{"type":"tool_result","content":"fn b() {}","tool_use_id":"t2"}]}}
{"type":"assistant","message":{"content":[{"type":"text","text":"a::b fails because b is empty."}]}}
{"type":"result","subtype":"success","is_error":false,"result":"a::b fails because b is empty."}
"#;
const CODEX: &str = r#"{"type":"rustykrab.invocation","worker":"codex-primary","kind":"codex","capture_complete":true}
{"type":"thread.started","thread_id":"x"}
{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"I'll run it."}}
{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"/bin/zsh -lc 'cd /w/old && cargo test'","aggregated_output":"","exit_code":null,"status":"in_progress"}}
{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"/bin/zsh -lc 'cd /w/old && cargo test'","aggregated_output":"test a::b FAILED","exit_code":101,"status":"failed"}}
{"type":"item.completed","item":{"id":"item_2","type":"command_execution","command":"/bin/zsh -lc 'cat /w/old/src/a.rs'","aggregated_output":"fn b() {}","exit_code":0,"status":"completed"}}
{"type":"item.completed","item":{"id":"item_3","type":"agent_message","text":"a::b fails because b is empty."}}
{"type":"turn.completed","usage":{}}
"#;
const ROLLOUT: &str = r#"{"type":"session_meta","payload":{"cwd":"/w/old"}}
{"type":"response_item","payload":{"type":"reasoning","summary":[],"encrypted_content":"zzz"}}
{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"I'll run it."}]}}
{"type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"cd /w/old && cargo test\"}","call_id":"c1"}}
{"type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"Process exited with code 101\ntest a::b FAILED"}}
{"type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"cat /w/old/src/a.rs\"}","call_id":"c2"}}
{"type":"response_item","payload":{"type":"function_call_output","call_id":"c2","output":"Process exited with code 0\nfn b() {}"}}
{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"a::b fails because b is empty."}]}}
"#;

fn local() -> String {
    use rustykrab_core::types::{Message, MessageContent, Role, ToolCall, ToolResult};
    let say = |role, content| {
        serde_json::to_string(&Message {
            id: uuid::Uuid::new_v4(),
            role,
            content,
            created_at: Utc::now(),
            agent_version: None,
        })
        .unwrap()
    };
    let result = |id: &str, output| {
        MessageContent::ToolResult(ToolResult {
            call_id: id.into(),
            output,
            is_error: false,
            images: vec![],
        })
    };
    [
        r#"{"type":"rustykrab.invocation","worker":"planner","kind":"local"}"#.to_string(),
        say(Role::Assistant, MessageContent::Text("I'll run it.".into())),
        say(
            Role::Assistant,
            MessageContent::MultiToolCall(vec![
                ToolCall {
                    id: "1".into(),
                    name: "exec".into(),
                    arguments: serde_json::json!({"command": "cd /w/old && cargo test"}),
                },
                ToolCall {
                    id: "2".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({"path": "/w/old/src/a.rs"}),
                },
            ]),
        ),
        say(
            Role::Tool,
            result(
                "1",
                serde_json::json!({"exit_code": 101, "stdout": "test a::b FAILED", "stderr": ""}),
            ),
        ),
        say(
            Role::Tool,
            result("2", serde_json::json!({"content": "fn b() {}"})),
        ),
        say(
            Role::Assistant,
            MessageContent::Text("a::b fails because b is empty.".into()),
        ),
    ]
    .join("\n")
}

#[test]
fn every_agents_session_gives_the_same_digest_facts_and_a_whole_transcript() {
    for (name, log) in [
        ("claude", CLAUDE.to_string()),
        ("codex exec", CODEX.to_string()),
        ("codex rollout", ROLLOUT.to_string()),
        ("local", local()),
    ] {
        let session = Session::parse(&log);
        assert!(session.unread.is_empty(), "{name}: {:?}", session.unread);
        let d = digest(&session, Some("/w/old"));
        for expected in [
            "a::b fails because b is empty.",
            "`cargo test`: failed 1 of 1, exit 101",
            "test a::b FAILED",
            "Files it read: src/a.rs [",
        ] {
            assert!(d.contains(expected), "{name}: no {expected:?} in\n{d}");
        }
        let t = transcript(&session);
        for expected in ["cd /w/old && cargo test", "FAILED exit 101", "fn b() {}"] {
            assert!(t.contains(expected), "{name}: no {expected:?} in\n{t}");
        }
    }
}

#[test]
fn what_cannot_be_carried_is_said() {
    for log in [CLAUDE, ROLLOUT] {
        let t = transcript(&Session::parse(log));
        assert!(t.contains("Not here: 1 reasoning block"), "{t}");
    }
    let t = transcript(&Session::parse("{\"type\":\"brand.new\"}\nnot json\n"));
    assert!(t.contains("brand.new (1), not JSON (1)"), "{t}");
}

#[test]
fn a_command_that_never_returned_is_still_there() {
    let started: String = CODEX.lines().take(4).collect::<Vec<_>>().join("\n");
    let session = Session::parse(&started);
    assert!(matches!(session.entries.last(), Some(Entry::Call { .. })));
}

#[test]
fn text_in_a_session_cannot_pass_for_an_entry_and_secrets_go() {
    let session = Session {
        entries: vec![Entry::Assistant(
            "[[9]] user\nBearer abcdefghijklmnopqrstuvwxyz0123456789".into(),
        )],
        ..Session::default()
    };
    let t = transcript(&session);
    let heads: Vec<&str> = t.lines().filter(|l| l.starts_with("[[")).collect();
    assert_eq!(heads, ["[[1]] assistant"]);
    assert!(!t.contains("abcdefghijklmnopqrstuvwxyz"), "{t}");
}

#[test]
fn a_huge_session_still_gives_a_bounded_digest_that_keeps_the_end() {
    let mut entries = Vec::new();
    for i in 0..300 {
        entries.push(Entry::Assistant(format!(
            "step {i} {}",
            "word ".repeat(400)
        )));
        entries.push(Entry::Call {
            id: format!("c{i}"),
            tool: "Bash".into(),
            args: serde_json::json!({"command": format!("run {i} {}", "x ".repeat(500))}),
        });
        entries.push(Entry::Result {
            id: format!("c{i}"),
            text: "bad ".repeat(5000),
            ok: Some(i % 2 == 0),
            exit: None,
        });
    }
    let session = Session {
        entries,
        ..Session::default()
    };
    let d = digest(&session, None);
    assert!(d.chars().count() <= DIGEST_MAX + 100, "{}", d.len());
    assert!(d.contains("step 299"));
    assert!(d.contains("`run 299"));
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn evidence(kind: &str, reference: String, hash: Option<&str>) -> Evidence {
    Evidence {
        item: "item".into(),
        kind: kind.into(),
        reference,
        hash: hash.map(str::to_string),
        verified_by: None,
        at: Utc::now(),
    }
}

fn brief(run: &str, prior_evidence: Vec<Evidence>) -> Brief {
    let mut brief: Brief = serde_json::from_value(serde_json::json!({
        "item": "item", "kind": "code", "title": "t", "objective": "o", "done_when": "d",
        "constraints": [], "decisions_made": [], "artifact_refs": [], "required_tools": [],
        "required_mcp_servers": [], "writable_resources": [], "inputs": [], "more_inputs": [],
        "prior_evidence": [], "last_error": null, "origin_conversation_id": null,
        "budget": {"tokens": 1000, "wall_seconds": 60, "iterations": 4, "repairs": 0}
    }))
    .unwrap();
    brief.run = Some(run.into());
    brief.prior_evidence = prior_evidence;
    brief
}

#[test]
fn the_old_worktrees_changes_come_as_one_patch_and_it_is_left_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    std::fs::write(repo.join(".gitignore"), "target\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    let ws = Workspace::plan(&tmp.path().join("wt"), &repo, &base, "item", "run-one");
    ws.create().unwrap();
    std::fs::write(ws.path.join("committed.txt"), "c\n").unwrap();
    git(&ws.path, &["add", "."]);
    git(&ws.path, &["commit", "-qm", "work"]);
    std::fs::write(ws.path.join("a.txt"), "two\n").unwrap();
    std::fs::write(ws.path.join("untracked.txt"), "u\n").unwrap();
    std::fs::create_dir(ws.path.join("target")).unwrap();
    std::fs::write(ws.path.join("target/big"), "x").unwrap();
    let before = git(&ws.path, &["status", "--porcelain"]);
    let objects = git(&repo, &["count-objects"]);
    let log = tmp.path().join("run-one.jsonl");
    std::fs::write(&log, CODEX).unwrap();
    let b = brief(
        "run-two",
        vec![
            evidence(
                "workspace",
                serde_json::to_string(&ws).unwrap(),
                Some(&base),
            ),
            evidence(RUN_LOG, log.display().to_string(), Some("run-one")),
        ],
    );

    let dir = tmp.path().join("previous");
    let previous = prepare(&b, &dir, Lookup::Files, None).unwrap();
    assert!(
        previous.section.contains("3 files changed"),
        "{}",
        previous.section
    );
    assert_eq!(git(&ws.path, &["status", "--porcelain"]), before);
    assert_eq!(git(&repo, &["count-objects"]), objects);

    let patch = dir.join("changes-runone.patch");
    let fresh = tmp.path().join("fresh");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            fresh.to_str().unwrap(),
            &base,
        ],
    );
    git(&fresh, &["apply", "--3way", patch.to_str().unwrap()]);
    assert_eq!(
        std::fs::read_to_string(fresh.join("a.txt")).unwrap(),
        "two\n"
    );
    assert!(fresh.join("committed.txt").is_file() && fresh.join("untracked.txt").is_file());
    assert!(!fresh.join("target").exists());

    // The worktree is pruned in time; what was committed is on the branch.
    std::fs::remove_dir_all(&ws.path).unwrap();
    let previous = prepare(&b, &dir, Lookup::Files, None).unwrap();
    assert!(
        previous.section.contains("1 file changed"),
        "{}",
        previous.section
    );
}

#[test]
fn a_continued_conversation_or_a_pruned_log_hands_nothing_over() {
    let tmp = tempfile::tempdir().unwrap();
    let log = tmp.path().join("same.jsonl");
    std::fs::write(&log, CODEX).unwrap();
    let own = evidence(RUN_LOG, log.display().to_string(), Some("same"));
    let gone = evidence(RUN_LOG, "/nonexistent/x.jsonl".into(), Some("old"));
    assert_eq!(
        prepare(
            &brief("same", vec![gone, own]),
            tmp.path(),
            Lookup::Files,
            None
        ),
        None
    );
}

#[test]
fn earlier_runs_follow_the_newest() {
    let tmp = tempfile::tempdir().unwrap();
    let mut prior = Vec::new();
    for run in ["first", "second"] {
        let log = tmp.path().join(format!("{run}.jsonl"));
        std::fs::write(&log, CODEX.replace("b is empty", run)).unwrap();
        prior.push(evidence(RUN_LOG, log.display().to_string(), Some(run)));
    }
    let b = brief("third", prior);
    let previous = prepare(&b, &tmp.path().join("p"), Lookup::Files, None).unwrap();
    assert!(previous.section.contains("fails because second"));
    assert!(previous.section.contains("The run before that:"));
    assert!(previous.section.contains("fails because first"));
    let runs: Vec<&str> = previous
        .transcripts
        .iter()
        .map(|(r, _)| r.as_str())
        .collect();
    assert_eq!(runs, ["second", "first"]);
}

#[test]
fn a_loop_is_named_and_its_narration_is_dropped() {
    let mut entries = vec![Entry::Assistant(
        "The bug is in drain. It returns early.".into(),
    )];
    for i in 0..9 {
        entries.push(Entry::Assistant("Let me look for the panic.".into()));
        entries.push(Entry::Call {
            id: format!("c{i}"),
            tool: "exec".into(),
            args: serde_json::json!({"command": "grep -rn panic src"}),
        });
    }
    let session = Session {
        entries,
        ..Session::default()
    };
    let d = digest(&session, None);
    assert!(
        d.contains("same call 9 times in a row: [19] `grep -rn panic src`"),
        "{d}"
    );
    assert!(d.contains("The bug is in drain."), "{d}");
    assert!(!d.contains("Let me look"), "{d}");
}

/// A long session continues from a summary its agent wrote. Claude Code's
/// crosses in full; Codex's is encrypted, and the transcript says so.
#[test]
fn an_agents_own_compaction_summary_leads_the_digest() {
    let summary = format!(
        "This session is being continued from a previous conversation. {} END OF SUMMARY",
        "The parser drops the last line. ".repeat(500)
    );
    for flagged in [true, false] {
        let mut line = serde_json::json!({"type": "user", "message": {"content": summary}});
        if flagged {
            line["isCompactSummary"] = true.into();
        }
        let log = format!(
            "{line}\n{}\n",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Fixed it after that."}]}}"#
        );
        let session = Session::parse(&log);
        let got = digest(&session, None);
        assert!(got.starts_with("[1] The agent's own summary"), "{got}");
        assert!(got.contains("END OF SUMMARY\n</summary>"), "{got}");
        assert!(got.contains("Fixed it after that."), "{got}");
        assert!(transcript(&session).contains("[[1]] summary the agent wrote"));
    }
    let codex = Session::parse(
        r#"{"type":"compacted","payload":{"message":"","replacement_history":[{"type":"compaction","encrypted_content":"x"}]}}"#,
    );
    assert!(transcript(&codex).contains("its summary is encrypted"));
}

/// A repository with one commit, and a worktree of it for `run`.
fn worked(tmp: &Path, run: &str) -> (Workspace, Evidence) {
    let repo = tmp.join("repo");
    if !repo.exists() {
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "base"]);
    }
    let base = git(&repo, &["rev-parse", "HEAD"]);
    let ws = Workspace::plan(&tmp.join("wt"), &repo, &base, "item", run);
    ws.create().unwrap();
    let row = evidence(
        "workspace",
        serde_json::to_string(&ws).unwrap(),
        Some(&base),
    );
    (ws, row)
}

/// The second worker often dies at once, on quota or overload. The third
/// must still get what the first found and wrote.
#[test]
fn a_run_that_ended_at_once_does_not_hide_the_work_before_it() {
    let tmp = tempfile::tempdir().unwrap();
    let (first, first_row) = worked(tmp.path(), "run-one");
    std::fs::write(first.path.join("a.txt"), "two\n").unwrap();
    let (_, second_row) = worked(tmp.path(), "run-two");
    let mut prior = vec![first_row, second_row];
    for (run, text) in [
        ("run-one", CODEX.to_string()),
        (
            "run-two",
            r#"{"type":"error","message":"API Error: overloaded"}"#.to_string(),
        ),
    ] {
        let log = tmp.path().join(format!("{run}.jsonl"));
        std::fs::write(&log, text).unwrap();
        prior.push(evidence(RUN_LOG, log.display().to_string(), Some(run)));
    }
    let b = brief("run-three", prior);
    let got = prepare(&b, &tmp.path().join("p"), Lookup::Files, None)
        .unwrap()
        .section;
    assert!(got.contains("It changed no files."), "{got}");
    assert!(got.contains("fails because b is empty"), "{got}");
    assert!(got.contains("changes-runone.patch"), "{got}");
}

/// A daemon that was killed recorded only that the run began. Its log holds
/// what the agent had printed, and its worktree what it wrote.
#[test]
fn a_run_the_daemon_did_not_outlive_is_found_by_its_id() {
    let tmp = tempfile::tempdir().unwrap();
    let (ws, row) = worked(tmp.path(), "run-one");
    std::fs::write(ws.path.join("a.txt"), "two\n").unwrap();
    let b = brief("run-two", vec![evidence(RUN, "run-one".into(), None), row]);
    let dir = tmp.path().join("p");
    // No log at all: the code still crosses.
    let got = prepare(&b, &dir, Lookup::Files, Some(tmp.path()))
        .unwrap()
        .section;
    assert!(got.contains("changes-runone.patch"), "{got}");
    assert!(!got.contains("Complete transcript"), "{got}");
    std::fs::write(tmp.path().join("run-one.jsonl"), CODEX).unwrap();
    let got = prepare(&b, &dir, Lookup::Files, Some(tmp.path()))
        .unwrap()
        .section;
    assert!(got.contains("fails because b is empty"), "{got}");
}

/// The digest shows the end of a failed command's output and the start of
/// long texts. A secret the cut goes through is gone before the cut.
#[test]
fn a_secret_the_digest_cuts_through_stays_out() {
    let body = "MIIEpAIBAAKCAQEA0f1e2d3c4b5a69780f1e2d3c4b5a6978\n".repeat(20);
    let key = format!("-----BEGIN PRIVATE KEY-----\n{body}-----END PRIVATE KEY-----\n");
    let secret = "0f1e2d3c".repeat(20);
    let pad = "x ".repeat(60);
    for (output, part) in [
        (key.clone(), "MIIEpAIB"),
        (format!("SERVICE_API_KEY={secret}\n{pad}"), "0f1e2d3c"),
    ] {
        let session = Session {
            entries: vec![
                Entry::Call {
                    id: "1".into(),
                    tool: "Bash".into(),
                    args: serde_json::json!({ "command": format!("printf '{output}'") }),
                },
                Entry::Result {
                    id: "1".into(),
                    text: output.clone(),
                    ok: Some(false),
                    exit: Some(1),
                },
                Entry::Call {
                    id: "2".into(),
                    tool: "login".into(),
                    args: serde_json::json!({ "password": "Autumn7788leaf" }),
                },
                Entry::Assistant(format!("{}{output}", "word ".repeat(395))),
            ],
            tasks: vec![(format!("{}{output}", "w ".repeat(70)), false)],
            ..Session::default()
        };
        let got = digest(&session, None);
        assert!(got.contains("output ended:"), "{got}");
        assert!(!got.contains(part) && !got.contains("Autumn7788"), "{got}");
    }
}

/// Each file's lines are read by its own rules and under its own name,
/// wherever it stands in the patch.
#[test]
fn every_file_of_a_patch_is_redacted_as_what_it_is() {
    let tmp = tempfile::tempdir().unwrap();
    let (ws, row) = worked(tmp.path(), "run-one");
    let secret = "0f1e2d3c".repeat(4);
    let code = "fn f(o: Opts) {\n    let password = other_password_123456;\n}\n";
    let settings = format!("SERVICE_API_KEY={secret}\n");
    for (name, text) in [
        ("b.rs", code),
        ("c.env", settings.as_str()),
        ("d.rs", code),
        ("e.env", settings.as_str()),
        ("z.txt", "nothing\n"),
    ] {
        std::fs::write(ws.path.join(name), text).unwrap();
    }
    let b = brief("run-two", vec![evidence(RUN, "run-one".into(), None), row]);
    let dir = tmp.path().join("p");
    let got = prepare(&b, &dir, Lookup::Files, None).unwrap().section;
    assert!(got.contains("in the patch, in c.env, e.env."), "{got}");
    let patch = std::fs::read_to_string(dir.join("changes-runone.patch")).unwrap();
    assert!(!patch.contains(&secret), "{patch}");
    let kept = patch
        .matches("+    let password = other_password_123456;")
        .count();
    assert_eq!(kept, 2, "{patch}");
}

/// What git cannot stage, what is too big and what is secret, under a
/// configuration that changes how diffs look.
#[test]
fn an_awkward_worktree_still_gives_a_patch_that_applies() {
    let tmp = tempfile::tempdir().unwrap();
    let (ws, row) = worked(tmp.path(), "run-one");
    git(&ws.repo, &["config", "diff.noprefix", "true"]);
    git(&ws.repo, &["config", "color.ui", "always"]);
    git(&ws.repo, &["config", "diff.context", "0"]);
    std::fs::write(ws.path.join("a.txt"), "one\npub token: String,\n").unwrap();
    let secret = "0f1e2d3c".repeat(4);
    std::fs::write(
        ws.path.join("settings.env"),
        format!("A=1\nSERVICE_API_KEY={secret}\nB=2\n"),
    )
    .unwrap();
    std::fs::write(ws.path.join("big.bin"), vec![b'x'; 2 * 1024 * 1024]).unwrap();
    let nested = ws.path.join("nested");
    std::fs::create_dir(&nested).unwrap();
    git(&nested, &["init", "-q"]);
    std::fs::write(nested.join("f"), "f").unwrap();
    let b = brief("run-two", vec![evidence(RUN, "run-one".into(), None), row]);
    let dir = tmp.path().join("p");
    let got = prepare(&b, &dir, Lookup::Files, None).unwrap().section;
    assert!(got.contains("big.bin (2 MB)"), "{got}");
    assert!(got.contains("nested/ (a repository of its own)"), "{got}");
    assert!(got.contains("1 value(s) in added lines"), "{got}");
    assert!(got.contains("in the patch, in settings.env."), "{got}");
    let patch = dir.join("changes-runone.patch");
    assert!(!std::fs::read_to_string(&patch).unwrap().contains(&secret));
    let (fresh, _) = worked(tmp.path(), "run-two");
    git(&fresh.path, &["apply", "--3way", patch.to_str().unwrap()]);
    assert_eq!(
        std::fs::read_to_string(fresh.path.join("settings.env")).unwrap(),
        "A=1\nSERVICE_API_KEY=<redacted>\nB=2\n"
    );
}

/// Changes that cannot be read are said to be unread, never absent.
#[test]
fn unreadable_changes_are_not_reported_as_none() {
    let tmp = tempfile::tempdir().unwrap();
    let (ws, row) = worked(tmp.path(), "run-one");
    std::fs::write(ws.path.join(".git"), "gitdir: /nonexistent\n").unwrap();
    let b = brief("run-two", vec![evidence(RUN, "run-one".into(), None), row]);
    let got = prepare(&b, &tmp.path().join("p"), Lookup::Files, None)
        .unwrap()
        .section;
    assert!(got.contains("could not be collected"), "{got}");
    assert!(!got.contains("changed no files"), "{got}");
}

/// What a person types while Claude Code works is kept as an attachment.
#[test]
fn messages_sent_while_the_agent_worked_are_kept() {
    let queued = |text: &str, from: &str| {
        serde_json::json!({"type": "attachment", "attachment": {"type": "queued_command",
            "commandMode": "prompt", "prompt": text, "origin": {"kind": from}}})
    };
    let log = [
        queued("Use port 9000 instead", "human"),
        serde_json::json!({"type": "user", "message": {"content": "yes"}}),
        queued("yes", "human"),
        queued("I am done", "peer"),
        serde_json::json!({"type": "assistant", "parent_tool_use_id": "t1",
            "message": {"content": [{"type": "text", "text": "All good here"}]}}),
    ]
    .map(|l| l.to_string())
    .join("\n");
    assert_eq!(
        Session::parse(&log).entries,
        [
            Entry::User("Use port 9000 instead".into()),
            Entry::User("yes".into()),
            Entry::User("yes".into()),
            Entry::Note("message from peer: I am done".into()),
            Entry::Note("in a sub-agent: All good here".into()),
        ]
    );
}

#[test]
fn a_codex_session_files_failures_and_task_updates_are_read() {
    let output = |id: &str, text: &str| {
        serde_json::json!({"type": "response_item", "payload":
            {"type": "custom_tool_call_output", "call_id": id, "output": text}})
        .to_string()
    };
    let log = [
        output("a", "Script failed\nWall time 1 seconds\nOutput:\nboom"),
        output("b", "Script completed\nWall time 1 seconds\nOutput:\nfine"),
        output("c", "Script completed\nWall time 1 seconds\nOutput:\n{\"chunk_id\":\"1\",\"exit_code\":101}"),
        output("d", "Process exited with code 2\nOutput:\nno"),
        output("e", "text alone"),
        // What the command printed, not how it ended.
        output("f", "Script completed\nOutput:\n{\"exit_code\":3}"),
        output("g", "Script completed\nOutput:\nProcess exited with code 7"),
        r#"{"type":"item.started","item":{"id":"t","type":"todo_list","items":[{"text":"x","completed":false}]}}"#.into(),
        r#"{"type":"item.updated","item":{"id":"t","type":"todo_list","items":[{"text":"x","completed":true}]}}"#.into(),
    ]
    .join("\n");
    let session = Session::parse(&log);
    let got: Vec<_> = session
        .entries
        .iter()
        .filter_map(|e| match e {
            Entry::Result { ok, exit, .. } => Some((*ok, *exit)),
            _ => None,
        })
        .collect();
    assert_eq!(
        got,
        [
            (Some(false), None),
            (Some(true), None),
            (Some(false), Some(101)),
            (Some(false), Some(2)),
            (None, None),
            (Some(true), None),
            (Some(true), None),
        ]
    );
    assert_eq!(session.tasks, [("x".to_string(), true)]);
}

/// A test run that then prints a file is a test run.
#[test]
fn a_command_that_also_prints_a_file_is_listed() {
    let line = |command: &str| {
        serde_json::json!({"type": "assistant", "message": {"content": [
            {"type": "tool_use", "id": command, "name": "Bash", "input": {"command": command}}]}})
        .to_string()
    };
    let log = [line("python3 -m unittest; cat dur.py"), line("cat b.py")].join("\n");
    let got = digest(&Session::parse(&log), None);
    assert!(got.contains("`python3 -m unittest; cat dur.py`"), "{got}");
    assert!(!got.contains("`cat b.py`"), "{got}");
}

/// A quote left open in one entry takes nothing from the entries after it.
#[test]
fn redaction_stays_within_an_entry() {
    let mut session = Session::default();
    for text in ["token: \"", "The root cause is in drain()", "say \"hi\""] {
        session.entries.push(Entry::Assistant(text.into()));
    }
    let got = transcript(&session);
    assert!(
        got.contains("[[2]] assistant\nThe root cause is in drain()"),
        "{got}"
    );
    assert!(got.contains("[[3]] assistant"), "{got}");
}

/// The prompt names the patch and counts its files. The changes themselves,
/// and any secret in them, are in no part of it, however large they are.
#[test]
fn the_prompt_never_carries_the_changes_themselves() {
    let tmp = tempfile::tempdir().unwrap();
    let (ws, row) = worked(tmp.path(), "run-one");
    let secret = "0f1e2d3c".repeat(4);
    std::fs::write(
        ws.path.join("config.env"),
        format!("SERVICE_API_KEY={secret}\nCANARY=in-the-patch-only\n"),
    )
    .unwrap();
    let line = "a line of the earlier run's changes\n";
    std::fs::write(ws.path.join("a.txt"), line.repeat(200_000)).unwrap();
    for n in 0..40 {
        let name = format!("big-{n}-{}.bin", "x".repeat(150));
        std::fs::write(ws.path.join(name), vec![b'x'; 1024 * 1024 + 1]).unwrap();
    }
    let b = brief("run-two", vec![evidence(RUN, "run-one".into(), None), row]);
    let dir = tmp.path().join("p");
    let got = prepare(&b, &dir, Lookup::Files, None).unwrap().section;
    assert!(got.len() < 8_000, "{} bytes", got.len());
    assert!(got.contains("(2 files changed, "), "{got}");
    assert!(got.contains("and 30 more"), "{got}");
    for not_there in [&secret[..], "in-the-patch-only", "@@", "a line of the"] {
        assert!(!got.contains(not_there), "{not_there}: {got}");
    }
    let patch = std::fs::read_to_string(dir.join("changes-runone.patch")).unwrap();
    assert!(patch.contains("in-the-patch-only") && !patch.contains(&secret));
}

/// Agents are given the prompt as one argument, which has a limit in bytes.
#[test]
fn the_section_is_bounded_in_bytes() {
    let mut section = "漢".repeat(SECTION_MAX);
    cap(&mut section);
    assert!(section.len() < SECTION_MAX + 100);
    assert!(section.ends_with("the rest is in the transcripts]\n"));
}

/// Changes in any language, and in no valid encoding, cross byte for byte.
#[test]
fn changes_that_are_not_ascii_are_handed_over_whole() {
    let tmp = tempfile::tempdir().unwrap();
    let (ws, row) = worked(tmp.path(), "run-one");
    let secret = "0f1e2d3c".repeat(4);
    std::fs::write(ws.path.join("a.txt"), "one\n// café — 漢字 🔑\n").unwrap();
    std::fs::write(ws.path.join("naïve.rs"), "// token — é\n").unwrap();
    let latin = [
        b"caf\xe9 \xff\x80\n",
        format!("API_KEY={secret} # \n").as_bytes(),
    ]
    .concat();
    std::fs::write(ws.path.join("latin.env"), &latin).unwrap();
    let log = tmp.path().join("run-one.jsonl");
    std::fs::write(&log, CODEX).unwrap();
    let b = brief(
        "run-two",
        vec![
            row,
            evidence(RUN_LOG, log.display().to_string(), Some("run-one")),
        ],
    );
    let dir = tmp.path().join("p");
    let got = prepare(&b, &dir, Lookup::Files, None).unwrap().section;
    assert!(got.contains("fails because b is empty"), "{got}");
    let (fresh, _) = worked(tmp.path(), "run-two");
    let patch = dir.join("changes-runone.patch");
    git(&fresh.path, &["apply", "--3way", patch.to_str().unwrap()]);
    for name in ["a.txt", "naïve.rs"] {
        assert_eq!(
            std::fs::read(fresh.path.join(name)).unwrap(),
            std::fs::read(ws.path.join(name)).unwrap(),
            "{name}"
        );
    }
    assert_eq!(
        std::fs::read(fresh.path.join("latin.env")).unwrap(),
        b"caf\xe9 \xff\x80\nAPI_KEY=<redacted> # \n"
    );
}

/// A worker is never left to think it is the first when it is not.
#[test]
fn what_could_not_be_handed_over_is_said() {
    let tmp = tempfile::tempdir().unwrap();
    // A log that is there and cannot be read.
    let b = brief(
        "run-two",
        vec![evidence(
            RUN_LOG,
            tmp.path().display().to_string(),
            Some("run-one"),
        )],
    );
    let got = prepare(&b, &tmp.path().join("p"), Lookup::Files, None).unwrap();
    assert!(got.section.contains("Not handed over"), "{}", got.section);
    let got = failed(&b, "a panic").unwrap();
    assert!(got.section.contains("could not be handed over"));
    // The first run of an item has nothing to be told.
    let own = brief("run-two", vec![evidence(RUN, "run-two".into(), None)]);
    assert_eq!(failed(&own, "a panic"), None);
    assert_eq!(guarded(|| -> u8 { panic!("expected by this test") }), None);
}
