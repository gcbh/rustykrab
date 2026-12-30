//! What leaves the controller for a worker, with the secrets earlier runs
//! wrote down taken out.
//!
//! A worker may be another provider or another machine, and an earlier run
//! may have typed a secret into a command, or repeated one in its summary, a
//! comment, a question or an error. The rows keep what was written: checks
//! are compared with the commands as they were run, and the owner reads
//! their own ledger. So the copy is cleaned, in one place every run passes
//! ([`Controller::spawn_run`](super::Controller::spawn_run)), whatever kind
//! of worker it goes to and whether the run is new or re-attached.
//!
//! The line drawn is between a record and an instruction. What an earlier
//! run left is a record, and is redacted. What the owner wrote for this run
//! (its objective, criteria, constraints, their answers and comments, and
//! the project plan) is left as written: a value in it may be there to be
//! used. The title and objective of an `internal` item, and of research the
//! question router filed, are the controller's own text around a quoted
//! error or question, so they count as a record.
//!
//! Not cleaned, because a brief does not say who wrote its contract: an item
//! a worker filed, and the other items the ladder files (a re-plan, an
//! acquisition). Their objective, criteria and constraints go out as filed.

use rustykrab_core::work::{ArtifactRef, WorkError, WorkEvent, WorkKind};
use rustykrab_store::QuestionRow;
use rustykrab_tools::work_backend::AskOutcome;
use rustykrab_tools::work_discuss::WorkDiscussion;

use crate::handoff::{ProjectContext, ProjectWork};
use crate::investigate::redact::redact;
use crate::worker::Brief;

use super::brief::HOLDS_COMMANDS;
use super::questions::{is_owner, RESEARCH_MARK};

pub(super) fn clean(text: &mut String) {
    let redacted = redact(text);
    if redacted.count > 0 {
        *text = redacted.text;
    }
}

fn clean_refs<'a>(refs: impl IntoIterator<Item = &'a mut ArtifactRef>) {
    for r in refs {
        clean(&mut r.value);
    }
}

fn clean_error(error: &mut WorkError) {
    clean(&mut error.detail);
    clean_refs(&mut error.artifact_refs);
}

/// A question is a worker's words. An answer the owner gave is theirs, and
/// one that research or a policy gave is not.
fn clean_question(q: &mut QuestionRow) {
    clean(&mut q.text);
    q.options.iter_mut().for_each(clean);
    if let Some(default) = &mut q.default_answer {
        clean(default);
    }
    if !q.answered_by.as_deref().is_some_and(is_owner) {
        if let Some(answer) = &mut q.answer {
            clean(answer);
        }
    }
    if let Some(decision) = &mut q.decision {
        clean(&mut decision.chosen);
        decision.alternatives.iter_mut().for_each(clean);
        clean(&mut decision.rationale);
    }
}

fn clean_events<'a>(events: impl IntoIterator<Item = &'a mut WorkEvent>) {
    for event in events {
        if is_owner(&event.actor) {
            continue;
        }
        if let Some(reason) = &mut event.reason {
            clean(reason);
        }
    }
}

/// Another item's entry in the project history: all of it is a record here,
/// its contract too, since the run reading it works to its own.
fn clean_work(work: &mut ProjectWork) {
    clean(&mut work.title);
    clean(&mut work.summary);
    clean(&mut work.objective);
    clean(&mut work.done_when);
    work.constraints.iter_mut().for_each(clean);
    work.decisions_made.iter_mut().for_each(clean);
    clean_refs(&mut work.evidence);
    if let Some(error) = work
        .unfinished_attempt
        .as_mut()
        .and_then(|attempt| attempt.error.as_mut())
    {
        clean_error(error);
    }
}

fn clean_context(context: &mut ProjectContext) {
    context.work.iter_mut().for_each(clean_work);
    context.questions.iter_mut().for_each(clean_question);
}

/// Whether the controller wrote this item's contract around a worker's
/// words: an `internal` item quotes an error, and research the question
/// router filed quotes the question.
fn controller_wrote(brief: &Brief) -> bool {
    brief.kind == WorkKind::Internal
        || (brief.kind == WorkKind::Research
            && brief
                .constraints
                .iter()
                .any(|c| c.starts_with(RESEARCH_MARK)))
}

/// `brief` as a worker may see it. Pure, and linear in the size of the
/// brief, which with a long project history can be hundreds of kilobytes:
/// call it off the controller's tick.
pub(super) fn without_secrets(mut brief: Brief) -> Brief {
    if controller_wrote(&brief) {
        clean(&mut brief.title);
        clean(&mut brief.objective);
    }
    clean_refs(
        brief
            .artifact_refs
            .iter_mut()
            .filter(|r| HOLDS_COMMANDS.contains(&r.kind.as_str())),
    );
    for input in &mut brief.inputs {
        clean(&mut input.title);
        clean(&mut input.summary);
        clean_refs(input.evidence.iter_mut().chain(&mut input.artifacts));
        if let Some(error) = &mut input.error {
            clean_error(error);
        }
    }
    for e in &mut brief.prior_evidence {
        // Run ids and paths on this machine, which the adapter opens.
        if !crate::previous_run::EVIDENCE.contains(&e.kind.as_str()) {
            clean(&mut e.reference);
        }
    }
    if let Some(error) = &mut brief.last_error {
        clean(error);
    }
    clean_events(&mut brief.discussion);
    if let Some(context) = &mut brief.project_context {
        clean_context(context);
    }
    brief
}

/// The discussion a worker reads through its tool while it holds an item.
pub(super) fn discussion_without_secrets(mut view: WorkDiscussion) -> WorkDiscussion {
    clean_events(view.comments.iter_mut().chain(&mut view.activity));
    view.questions.iter_mut().for_each(clean_question);
    view
}

/// The answer a worker gets at once, to a question it asked before.
pub(super) fn answer_without_secrets(mut outcome: AskOutcome) -> AskOutcome {
    if !outcome.answered_by.as_deref().is_some_and(is_owner) {
        if let Some(answer) = &mut outcome.answer {
            clean(answer);
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Made up, in no shape of its own: only the flag before it gives it away.
    const SECRET: &str = "0f1e2d3c0f1e2d3c0f1e2d3c0f1e2d3c";

    fn command() -> String {
        format!("deploy --token {SECRET} --prod")
    }

    /// A brief with `command` in every place an earlier run can have left it.
    fn leaky(command: &str) -> Brief {
        let at = "2026-10-15T00:00:00Z";
        let error = json!({
            "class":"verification", "subclass":"claim_mismatch", "fingerprint":"f",
            "detail":command, "artifact_refs":[{"kind":"command_run", "value":command}]
        });
        let row = |kind: &str| json!({"item":"a", "kind":kind, "reference":command, "at":at});
        let said = |actor: &str| json!({"item":"a", "at":at, "kind":"comment", "actor":actor, "reason":command});
        let question = |by: &str| {
            json!({
                "id":"q", "item":"a", "root":"a", "kind":"decision", "class":"blocking_now",
                "text":command, "options":[command], "default_answer":command, "rule":"r",
                "asked_by":"worker:pinch", "status":"answered", "answer":command,
                "answered_by":by, "created_at":at,
                "decision":{"chosen":command, "alternatives":[command], "rationale":command,
                    "authority":"policy", "revisit":"ask"}
            })
        };
        let mut brief: Brief = serde_json::from_value(json!({
            "item":"b", "kind":"code", "title":"next", "objective":"next", "done_when":"done",
            "constraints":[], "decisions_made":[], "required_tools":[],
            "required_mcp_servers":[], "writable_resources":[], "more_inputs":[],
            "origin_conversation_id":null,
            "budget":rustykrab_core::work::Budget::default(),
            "artifact_refs":[{"kind":"command_run", "value":command}],
            "discussion":[said("worker:pinch"), said("controller")],
            "inputs":[{
                "item":"a", "title":command, "status":{"status":"failed"}, "summary":command,
                "evidence":[{"kind":"check_run", "value":command}],
                "artifacts":[{"kind":"note", "value":command}], "error":error
            }],
            "prior_evidence":[row("summary"), row("command_run"), row("known_limit"),
                row("work_discussion")],
            "last_error":command
        }))
        .unwrap();
        let snapshot =
            rustykrab_projects::ProjectSnapshot::create(rustykrab_projects::CreateProject::new(
                "project",
                rustykrab_projects::ProjectId::new(),
                "Shared project",
                rustykrab_projects::RevisionAuthor::User,
                chrono::Utc::now(),
            ))
            .unwrap();
        brief.project_context = Some(
            serde_json::from_value(json!({
                "snapshot":snapshot, "base_sources":[],
                "questions":[question("research:c"), question("default")],
                "work":[{
                    "item":"a", "title":command, "status":{"status":"failed"}, "worker":"pinch",
                    "summary":command, "objective":command, "done_when":command,
                    "constraints":[command], "decisions_made":[command],
                    "evidence":[{"kind":"check_run", "value":command}], "repository":null,
                    "unfinished_attempt":{"run":"r", "workspace":null, "error":error}
                }]
            }))
            .unwrap(),
        );
        brief
    }

    #[test]
    fn nothing_an_earlier_run_wrote_carries_its_secret() {
        let before = serde_json::to_string(&leaky(&command())).unwrap();
        let after = serde_json::to_string(&without_secrets(leaky(&command()))).unwrap();
        assert!(!after.contains(SECRET), "{after}");
        // Every one of them is still there to read, without the value.
        assert_eq!(
            after.matches("deploy --token <redacted> --prod").count(),
            before.matches(SECRET).count(),
        );
    }

    #[test]
    fn a_brief_with_no_secret_is_unchanged() {
        let plain = leaky("cargo test -p rustykrab-control");
        assert_eq!(
            serde_json::to_value(without_secrets(plain.clone())).unwrap(),
            serde_json::to_value(plain).unwrap()
        );
    }

    #[test]
    fn what_the_owner_wrote_and_where_earlier_runs_are_stays() {
        let mut brief = leaky("ls");
        let command = command();
        brief.objective = command.clone();
        brief.constraints = vec![command.clone()];
        brief.decisions_made = vec![command.clone()];
        brief.discussion[0].actor = "user:owner".into();
        brief.discussion[0].reason = Some(command.clone());
        let question = &mut brief.project_context.as_mut().unwrap().questions[0];
        question.answered_by = Some("user:owner".into());
        question.answer = Some(command.clone());
        brief.prior_evidence[0].kind = crate::worker::RUN_LOG.into();
        brief.prior_evidence[0].reference = format!("/logs/token={SECRET}.jsonl");
        let want = serde_json::to_value(&brief).unwrap();
        let got = serde_json::to_value(without_secrets(brief.clone())).unwrap();
        assert_eq!(got, want);

        // The controller wrote an internal item's objective around an error.
        brief.kind = WorkKind::Internal;
        assert_eq!(
            without_secrets(brief).objective,
            "deploy --token <redacted> --prod"
        );
    }

    #[test]
    fn an_answer_given_at_once_is_cleaned_unless_the_owner_gave_it() {
        let outcome = |by: &str| {
            let given: AskOutcome = serde_json::from_value(json!({
                "question":"q", "class":"blocking_now", "answer":command(), "answered_by":by
            }))
            .unwrap();
            answer_without_secrets(given).answer.unwrap()
        };
        assert_eq!(outcome("research:c"), "deploy --token <redacted> --prod");
        assert_eq!(outcome("user:owner"), command());
    }

    /// `user` and `user:<principal>` are the owner, a worker so named is not.
    #[test]
    fn only_the_owner_is_the_owner() {
        assert!(is_owner("user") && is_owner("user:master"));
        assert!(!is_owner("username") && !is_owner("worker:user"));
    }
}
