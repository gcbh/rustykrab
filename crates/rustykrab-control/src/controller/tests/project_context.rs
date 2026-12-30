//! Real git + durable SQLite: runtime changes carry project intent and verified files.
use super::{draft, Harness};
use crate::{
    controller::{Clock, Controller, ControllerConfig},
    handoff::PROJECT_CONTEXT,
    worker::{Brief, Worker, WorkerCapabilities},
    workspace::{
        head,
        tests::{commit_all, Repo},
    },
};
use async_trait::async_trait;
use chrono::{TimeDelta, Utc};
use rustykrab_core::{
    work::{ArtifactRef, BlockedReason, ResultReport, Status, WorkItemDraft, WorkerKind},
    Error,
};
use rustykrab_projects::*;
use std::sync::{Arc, Mutex};

#[tokio::test]
async fn slow_upstream_does_not_block_cancellation_or_start_cancelled_work() {
    use crate::handle::ControlHandle;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let repo = Repo::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/repo.git", listener.local_addr().unwrap());
    crate::workspace::tests::run_git(repo.path(), &["remote", "add", "origin", &url]);
    let root = tempfile::tempdir().unwrap();
    let coder = Coder::new(WorkerKind::Codex, &repo);
    let h = Harness::with_fleet(
        ControllerConfig {
            worktree_root: Some(root.path().into()),
            ..Default::default()
        },
        vec![coder.clone()],
    );
    let id = h
        .file_one(code(
            &repo,
            WorkerKind::Codex,
            "cancel while fetching",
            None,
        ))
        .await;
    let command = async {
        let (mut socket, _) =
            tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
        let mut request = [0; 1024];
        assert!(socket.read(&mut request).await.unwrap() > 0);
        // Keep upstream waiting until the actual cancellation command returns.
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            h.ctl.cancel(&id, None, "user:owner"),
        )
        .await
        .expect("upstream I/O must not hold the controller command lock")
        .unwrap();
        socket
            .write_all(
                b"HTTP/1.1 500 Fixture failure\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
    };
    let (tick, ()) = tokio::join!(h.ctl.tick(), command);
    tick.unwrap();
    assert!(h.status(&id).await.is_closed());
    assert!(coder.received.lock().unwrap().is_empty());
}

#[tokio::test]
async fn repaired_handoffs_resume_old_size_holds_and_integrate_verified_history() {
    let repo = Repo::new();
    let root = tempfile::tempdir().unwrap();
    let config = ControllerConfig {
        worktree_root: Some(root.path().to_owned()),
        ..Default::default()
    };
    let claude = Coder::new(WorkerKind::ClaudeCode, &repo);
    let mut h = Harness::with_fleet(config.clone(), vec![claude]);
    let project = project(&h, &repo).await;
    let first = h
        .file_one(code(&repo, WorkerKind::ClaudeCode, "first", None))
        .await;
    h.drain_settled().await;
    assert_eq!(h.status(&first).await, Status::Done);
    std::fs::write(repo.path().join("upstream.txt"), "new repository work").unwrap();
    let repository_head = commit_all(repo.path(), "upstream change");
    let codex = Coder::new(WorkerKind::Codex, &repo);
    h.ctl =
        Controller::new(h.store().clone(), vec![codex.clone()], config).with_clock(h.clock.clone());
    let mut continuation = code(
        &repo,
        WorkerKind::Codex,
        "continue",
        Some(project.project.id),
    );
    continuation.edges.push(rustykrab_core::work::DraftEdge {
        kind: rustykrab_core::work::EdgeKind::Blocks,
        depends_on: rustykrab_core::work::ItemRef::Id(first.clone()),
    });
    let next = h.file_one(continuation).await;
    h.ctl.hold_context(&h.store().work_get(&next).await.unwrap().unwrap(),
        "project context exceeds the handoff limit; narrow the execution slice before continuing".into()).await.unwrap();
    // Old releases could insert the same technical question more than once.
    let previous = h
        .store()
        .questions_list(&Default::default())
        .await
        .unwrap()
        .into_iter()
        .find(|q| q.item == next)
        .unwrap();
    let mut batch = super::super::batch::Batch::new(h.ctl.load().await.unwrap(), h.clock.now());
    h.ctl.record_question_sync(
        &mut batch,
        super::super::questions::NewQuestion::open(
            &next,
            previous.kind,
            previous.text,
            "project_context",
        ),
    );
    h.ctl.commit(batch, &mut Default::default()).await.unwrap();
    h.drain_settled().await;
    assert_eq!(h.status(&next).await, Status::Done);
    assert_eq!(head(repo.path()).unwrap(), repository_head);
    let brief = {
        let briefs = codex.received.lock().unwrap();
        assert_eq!(briefs.len(), 1);
        briefs[0].clone()
    };
    let workspace = brief.workspace.as_ref().unwrap();
    assert!(crate::workspace::is_ancestor(repo.path(), &repository_head, &workspace.base).unwrap());
    let questions = h.store().questions_list(&Default::default()).await.unwrap();
    let resolved: Vec<_> = questions.iter().filter(|q| q.item == next).collect();
    assert_eq!(resolved.len(), 2);
    for question in resolved {
        assert_eq!(
            question.status,
            rustykrab_core::questions::QuestionStatus::Obsolete
        );
        assert!(
            question.answer.is_none(),
            "recovery must not invent a user decision"
        );
    }
}

#[tokio::test]
async fn handoff_recovery_preserves_an_independent_user_decision() {
    let repo = Repo::new();
    let root = tempfile::tempdir().unwrap();
    let coder = Coder::new(WorkerKind::Codex, &repo);
    let h = Harness::with_fleet(
        ControllerConfig {
            worktree_root: Some(root.path().to_owned()),
            ..Default::default()
        },
        vec![coder.clone()],
    );
    let project = project(&h, &repo).await;
    let item = h
        .file_one(code(
            &repo,
            WorkerKind::Codex,
            "small slice",
            Some(project.project.id),
        ))
        .await;
    h.ctl
        .hold_context(
            &h.store().work_get(&item).await.unwrap().unwrap(),
            "old handoff limit".into(),
        )
        .await
        .unwrap();
    let mut batch = super::super::batch::Batch::new(h.ctl.load().await.unwrap(), h.clock.now());
    let question = super::super::questions::NewQuestion::open(
        &item,
        rustykrab_core::questions::QuestionKind::Decision,
        "Which product behavior should this change implement?".into(),
        "user_decision",
    );
    h.ctl.record_question(&mut batch, question).await.unwrap();
    h.ctl.commit(batch, &mut Default::default()).await.unwrap();
    h.drain_settled().await;
    assert_eq!(
        h.status(&item).await,
        Status::Blocked(BlockedReason::NeedsDecision)
    );
    assert!(coder.received.lock().unwrap().is_empty());
    assert!(h
        .store()
        .questions_list(&Default::default())
        .await
        .unwrap()
        .iter()
        .all(|q| q.answer.is_none()));
}

#[tokio::test]
async fn handoff_recovery_does_not_discard_oversized_current_requirements() {
    let repo = Repo::new();
    let root = tempfile::tempdir().unwrap();
    let coder = Coder::new(WorkerKind::Codex, &repo);
    let h = Harness::with_fleet(
        ControllerConfig {
            worktree_root: Some(root.path().to_owned()),
            ..Default::default()
        },
        vec![coder.clone()],
    );
    let project = project(&h, &repo).await;
    let node = *project.revision.nodes.keys().next().unwrap();
    h.store()
        .projects()
        .apply(
            &project.project.id,
            &project.revision.id,
            PlanChangeSet::new(
                "large current requirement",
                project.project.id,
                project.revision.id.clone(),
                "Keep every requirement",
                RevisionAuthor::User,
                Utc::now(),
                vec![PlanChange::UpdateNode {
                    node_id: node,
                    patch: PlanNodePatch {
                        body: Some("required ".repeat(20_000)),
                        ..Default::default()
                    },
                    provenance: vec![provenance()],
                }],
            ),
        )
        .await
        .unwrap();
    let item = h
        .file_one(code(
            &repo,
            WorkerKind::Codex,
            "small slice",
            Some(project.project.id),
        ))
        .await;
    h.ctl
        .hold_context(
            &h.store().work_get(&item).await.unwrap().unwrap(),
            "old handoff limit".into(),
        )
        .await
        .unwrap();
    h.drain_settled().await;
    assert_eq!(
        h.status(&item).await,
        Status::Blocked(BlockedReason::NeedsDecision)
    );
    assert!(coder.received.lock().unwrap().is_empty());
    let questions = h.store().questions_list(&Default::default()).await.unwrap();
    assert_eq!(
        questions[0].status,
        rustykrab_core::questions::QuestionStatus::Open
    );
}

struct Coder {
    kind: WorkerKind,
    repo: String,
    received: Mutex<Vec<Brief>>,
}
impl Coder {
    fn new(kind: WorkerKind, repo: &Repo) -> Arc<Self> {
        Arc::new(Self {
            kind,
            repo: repo.path().display().to_string(),
            received: Mutex::new(Vec::new()),
        })
    }
}
#[async_trait]
impl Worker for Coder {
    fn name(&self) -> &str {
        if self.kind == WorkerKind::Codex {
            "codex"
        } else {
            "claude"
        }
    }
    fn kind(&self) -> WorkerKind {
        self.kind
    }
    fn capabilities(&self) -> WorkerCapabilities {
        WorkerCapabilities {
            repos: vec![self.repo.clone()],
            writable_resources: vec![format!("repo:{}", self.repo)],
            ..Default::default()
        }
    }
    async fn run(&self, brief: Brief) -> std::result::Result<ResultReport, Error> {
        self.received.lock().unwrap().push(brief.clone());
        tokio::task::spawn_blocking(move || {
            let ws = brief.workspace.unwrap();
            ws.create().unwrap();
            if brief.title == "continue" {
                assert_eq!(
                    std::fs::read_to_string(ws.path.join("first.txt")).unwrap(),
                    "verified first change"
                );
                let ctx = brief.project_context.as_ref().unwrap();
                assert!(ctx
                    .snapshot
                    .revision
                    .nodes
                    .values()
                    .any(|n| n.body.starts_with("Use CLI subscriptions")));
                assert!(ctx
                    .work
                    .iter()
                    .any(|w| w.status == Status::Done && w.worker.as_deref() == Some("claude")));
            }
            let path = if brief.title == "continue" {
                "second.txt"
            } else {
                "first.txt"
            };
            std::fs::write(ws.path.join(path), "verified first change").unwrap();
            let commit = commit_all(&ws.path, "worker change");
            ws.remove().unwrap();
            Ok(ResultReport {
                summary: "Implemented and verified".into(),
                commit: Some(commit),
                changed_paths: vec![path.into()],
                ..Default::default()
            })
        })
        .await
        .unwrap()
    }
}
fn provenance() -> Provenance {
    Provenance {
        classification: ProvenanceClassification::UserStated,
        source: ProvenanceSource::Manual {
            reference: "user instruction".into(),
        },
        recorded_at: Utc::now(),
        confidence: None,
        freshness: None,
    }
}
async fn project(h: &Harness, repo: &Repo) -> ProjectSnapshot {
    let mut command = CreateProject::new(
        "project",
        ProjectId::new(),
        "Shared project",
        RevisionAuthor::User,
        Utc::now(),
    );
    command.repository_id = Some(repo.path().display().to_string());
    command.initial_changes = vec![PlanChange::AddNode {
        node: PlanNodeDraft::new(
            NodeId::new(),
            NodeKind::Constraint,
            "Runtime choice",
            "Use CLI subscriptions",
            NodeData::generic("active"),
            vec![provenance()],
        ),
    }];
    h.store().projects().create(command).await.unwrap().snapshot
}
fn code(repo: &Repo, kind: WorkerKind, title: &str, project: Option<ProjectId>) -> WorkItemDraft {
    let mut d = draft("code", title);
    d.kind = Some(rustykrab_core::work::WorkKind::Code);
    d.worker_kind = kind;
    d.writable_resources = vec![format!("repo:{}", repo.path().display())];
    if let Some(project) = project {
        d.artifact_refs.push(ArtifactRef {
            kind: "project".into(),
            value: project.to_string(),
        });
    }
    d
}
#[tokio::test]
async fn archived_project_history_is_context_not_an_implicit_code_dependency() {
    let repo = Repo::new();
    let root = tempfile::tempdir().unwrap();
    let original = head(repo.path()).unwrap();
    let claude = Coder::new(WorkerKind::ClaudeCode, &repo);
    let mut h = Harness::with_fleet(
        ControllerConfig {
            worktree_root: Some(root.path().to_owned()),
            ..Default::default()
        },
        vec![claude.clone()],
    );
    let project = project(&h, &repo).await;
    let first = h
        .file_one(code(&repo, WorkerKind::ClaudeCode, "first", None))
        .await;
    h.drain_settled().await;
    assert_eq!(h.status(&first).await, Status::Done);
    let first_commit = h
        .store()
        .work_evidence_list(&first)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.kind == "commit")
        .unwrap()
        .reference;
    h.store()
        .work_archive_compact(
            std::slice::from_ref(&first),
            Utc::now() + TimeDelta::days(8),
        )
        .await
        .unwrap();
    assert!(h.store().work_get(&first).await.unwrap().is_none());
    // A corrected project revision reaches the next runtime; the previous receipt stays immutable.
    let node = *project.revision.nodes.keys().next().unwrap();
    let updated = h
        .store()
        .projects()
        .apply(
            &project.project.id,
            &project.revision.id,
            PlanChangeSet::new(
                "correction",
                project.project.id,
                project.revision.id.clone(),
                "Carry verified progress",
                RevisionAuthor::User,
                Utc::now() + TimeDelta::seconds(1),
                vec![PlanChange::UpdateNode {
                    node_id: node,
                    patch: PlanNodePatch {
                        body: Some("Use CLI subscriptions; carry verified work".into()),
                        ..Default::default()
                    },
                    provenance: vec![provenance()],
                }],
            ),
        )
        .await
        .unwrap()
        .snapshot;
    let frozen = h
        .store()
        .work_evidence_list(&first)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.kind == PROJECT_CONTEXT)
        .unwrap();
    assert_eq!(
        frozen.hash.as_deref(),
        Some(project.revision.id.to_string().as_str())
    );
    // Reopen SQLite and change runtime. No chat session or in-memory project cache is reused.
    let reopened = rustykrab_store::Store::open(&h.dir.0, vec![9; 32]).unwrap();
    let codex = Coder::new(WorkerKind::Codex, &repo);
    h.ctl = Controller::new(reopened.clone(), vec![codex.clone()], h.config.clone())
        .with_clock(h.clock.clone());
    let next = h
        .file_one(code(
            &repo,
            WorkerKind::Codex,
            "independent task",
            Some(project.project.id),
        ))
        .await;
    h.drain_settled().await;
    assert_eq!(h.status(&next).await, Status::Done);
    let received = codex.received.lock().unwrap()[0].clone();
    assert_eq!(received.workspace.as_ref().unwrap().base, original);
    let ctx = received.project_context.unwrap();
    assert_eq!(ctx.snapshot.revision.id, updated.revision.id);
    assert_eq!(
        ctx.snapshot.revision.nodes[&node].body,
        "Use CLI subscriptions; carry verified work"
    );
    assert!(ctx.base_sources.is_empty());
    assert!(ctx
        .work
        .iter()
        .any(|w| w.item == first && w.evidence.iter().any(|e| e.value == first_commit)));
    assert_eq!(head(repo.path()).unwrap(), original);
    let stored = reopened
        .work_evidence_list(&next)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.kind == PROJECT_CONTEXT)
        .unwrap();
    assert_eq!(stored.verified_by.as_deref(), Some("controller"));
    assert_eq!(
        stored.hash.as_deref(),
        Some(updated.revision.id.to_string().as_str())
    );
    let monitor = reopened.work_monitor_snapshot(200, 50).await.unwrap();
    let observed = monitor.items.iter().find(|r| r.item.id == next).unwrap();
    assert_eq!(observed.workspace.as_ref().unwrap()["base"], original);
    // The monitor shows a recorded context only for a live run; this run
    // has finished, and its receipt stays in the evidence above.
    assert!(observed.lease.is_none());
    assert!(observed.project_context.is_none());
}
#[tokio::test]
async fn missing_or_ambiguous_project_does_not_start_a_worker() {
    let repo = Repo::new();
    let root = tempfile::tempdir().unwrap();
    let coder = Coder::new(WorkerKind::Codex, &repo);
    let h = Harness::with_fleet(
        ControllerConfig {
            worktree_root: Some(root.path().to_owned()),
            ..Default::default()
        },
        vec![coder.clone()],
    );
    let item = h
        .file_one(code(
            &repo,
            WorkerKind::Codex,
            "missing",
            Some(ProjectId::new()),
        ))
        .await;
    h.drain_settled().await;
    assert_eq!(
        h.status(&item).await,
        Status::Blocked(BlockedReason::NeedsDecision)
    );
    assert!(coder.received.lock().unwrap().is_empty());
    let _ = project(&h, &repo).await;
    let mut other = CreateProject::new(
        "other",
        ProjectId::new(),
        "Other project",
        RevisionAuthor::User,
        Utc::now(),
    );
    other.repository_id = Some(repo.path().display().to_string());
    h.store().projects().create(other).await.unwrap();
    let item = h
        .file_one(code(&repo, WorkerKind::Codex, "ambiguous", None))
        .await;
    h.drain_settled().await;
    assert_eq!(
        h.status(&item).await,
        Status::Blocked(BlockedReason::NeedsDecision)
    );
    assert!(coder.received.lock().unwrap().is_empty());
}

async fn second_project(h: &Harness, repo: &Repo) -> ProjectSnapshot {
    let mut command = CreateProject::new(
        "second-project",
        ProjectId::new(),
        "Other project",
        RevisionAuthor::User,
        Utc::now(),
    );
    command.repository_id = Some(repo.path().display().to_string());
    h.store().projects().create(command).await.unwrap().snapshot
}

#[tokio::test]
async fn unrelated_ambiguous_project_does_not_block_bound_handoff_recovery() {
    let repo = Repo::new();
    let root = tempfile::tempdir().unwrap();
    let coder = Coder::new(WorkerKind::Codex, &repo);
    let h = Harness::with_fleet(
        ControllerConfig {
            worktree_root: Some(root.path().into()),
            ..Default::default()
        },
        vec![coder.clone()],
    );
    let planning = project(&h, &repo).await;
    second_project(&h, &repo).await;
    let ambiguous = h
        .file_one(code(&repo, WorkerKind::Codex, "unrelated", None))
        .await;
    let bound = h
        .file_one(code(
            &repo,
            WorkerKind::Codex,
            "correctly bound",
            Some(planning.project.id),
        ))
        .await;
    h.ctl
        .hold_context(
            &h.store().work_get(&bound).await.unwrap().unwrap(),
            "multiple projects match this work; name a project artifact reference".into(),
        )
        .await
        .unwrap();
    h.drain_settled().await;
    assert_eq!(h.status(&bound).await, Status::Done);
    assert_eq!(
        h.status(&ambiguous).await,
        Status::Blocked(BlockedReason::NeedsDecision)
    );
    assert!(h
        .store()
        .work_get(&ambiguous)
        .await
        .unwrap()
        .unwrap()
        .artifact_refs
        .is_empty());
    {
        let briefs = coder.received.lock().unwrap();
        assert_eq!(briefs.len(), 1);
        assert_eq!(briefs[0].item, bound);
        assert!(!briefs[0]
            .project_context
            .as_ref()
            .unwrap()
            .work
            .iter()
            .any(|w| w.item == ambiguous));
    }
    let questions = h.store().questions_list(&Default::default()).await.unwrap();
    assert!(questions.iter().any(|q| q.item == ambiguous));
    for q in questions {
        assert!(q.answer.is_none(), "recovery must not invent owner intent");
        if q.item == ambiguous {
            assert_eq!(q.status, rustykrab_core::questions::QuestionStatus::Open);
        }
        if q.item == bound {
            assert_eq!(
                q.status,
                rustykrab_core::questions::QuestionStatus::Obsolete
            );
        }
    }
}

#[tokio::test]
async fn unrelated_conflicting_project_refs_are_not_attributed_to_bound_work() {
    let repo = Repo::new();
    let h = Harness::with_fleet(ControllerConfig::default(), vec![]);
    let planning = project(&h, &repo).await;
    let other = second_project(&h, &repo).await;
    let mut conflict = code(
        &repo,
        WorkerKind::Codex,
        "unrelated conflict",
        Some(planning.project.id),
    );
    conflict.artifact_refs.push(ArtifactRef {
        kind: "project".into(),
        value: other.project.id.to_string(),
    });
    let conflict = h.file_one(conflict).await;
    let bound = h
        .file_one(code(
            &repo,
            WorkerKind::Codex,
            "bound",
            Some(planning.project.id),
        ))
        .await;
    let snap = h.ctl.load().await.unwrap();
    assert!(h
        .ctl
        .project_id(&snap, snap.item(&conflict).unwrap())
        .await
        .is_err());
    let context = h
        .ctl
        .project_context(&snap, snap.item(&bound).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(!context.work.iter().any(|w| w.item == conflict));
    assert_eq!(context.snapshot.project.id, planning.project.id);
}

#[tokio::test]
async fn ambiguous_execution_input_remains_an_error_on_cold_and_cached_handoffs() {
    let repo = Repo::new();
    let h = Harness::with_fleet(ControllerConfig::default(), vec![]);
    let planning = project(&h, &repo).await;
    second_project(&h, &repo).await;
    let ambiguous = h
        .file_one(code(&repo, WorkerKind::Codex, "ambiguous input", None))
        .await;
    let independent = h
        .file_one(code(
            &repo,
            WorkerKind::Codex,
            "independent",
            Some(planning.project.id),
        ))
        .await;
    let mut dependent = code(
        &repo,
        WorkerKind::Codex,
        "dependent",
        Some(planning.project.id),
    );
    dependent
        .inputs_from
        .push(rustykrab_core::work::ItemRef::Id(ambiguous.clone()));
    dependent.edges.push(rustykrab_core::work::DraftEdge {
        kind: rustykrab_core::work::EdgeKind::Blocks,
        depends_on: rustykrab_core::work::ItemRef::Id(ambiguous),
    });
    let dependent = h.file_one(dependent).await;
    let snap = h.ctl.load().await.unwrap();
    let mut cache = std::collections::BTreeMap::new();
    h.ctl
        .cached_project_context(&snap, snap.item(&independent).unwrap(), &mut cache)
        .await
        .unwrap();
    let error = h
        .ctl
        .cached_project_context(&snap, snap.item(&dependent).unwrap(), &mut cache)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("multiple projects match"));
    assert!(h
        .ctl
        .project_context(&snap, snap.item(&dependent).unwrap())
        .await
        .is_err());
    assert_eq!(
        cache.len(),
        1,
        "bad input must not corrupt another task's cached context"
    );
}

struct Overclaims(Arc<Coder>);
#[async_trait]
impl Worker for Overclaims {
    fn name(&self) -> &str {
        "overclaims"
    }
    fn kind(&self) -> WorkerKind {
        self.0.kind()
    }
    fn capabilities(&self) -> WorkerCapabilities {
        self.0.capabilities()
    }
    async fn run(&self, brief: Brief) -> std::result::Result<ResultReport, Error> {
        let mut report = self.0.run(brief).await?;
        report.changed_paths = vec!["never-changed.txt".into()];
        Ok(report)
    }
}
#[tokio::test]
async fn unfinished_attempts_have_inspection_pointers_and_never_supply_the_code_base() {
    let repo = Repo::new();
    let original = head(repo.path()).unwrap();
    let root = tempfile::tempdir().unwrap();
    let bad = Arc::new(Overclaims(Coder::new(WorkerKind::ClaudeCode, &repo)));
    let mut h = Harness::with_fleet(
        ControllerConfig {
            worktree_root: Some(root.path().to_owned()),
            ..Default::default()
        },
        vec![bad],
    );
    let project = project(&h, &repo).await;
    let first = h
        .file_one(code(
            &repo,
            WorkerKind::ClaudeCode,
            "unverified",
            Some(project.project.id),
        ))
        .await;
    h.drain_settled().await;
    assert_ne!(h.status(&first).await, Status::Done);
    let codex = Coder::new(WorkerKind::Codex, &repo);
    h.ctl = Controller::new(h.store().clone(), vec![codex.clone()], h.config.clone())
        .with_clock(h.clock.clone());
    let next = h
        .file_one(code(
            &repo,
            WorkerKind::Codex,
            "inspect prior attempt",
            Some(project.project.id),
        ))
        .await;
    h.drain_settled().await;
    assert_eq!(h.status(&next).await, Status::Done);
    let received = codex.received.lock().unwrap()[0].clone();
    assert_eq!(received.workspace.unwrap().base, original);
    let ctx = received.project_context.unwrap();
    assert!(ctx.base_sources.is_empty());
    let previous = ctx.work.iter().find(|w| w.item == first).unwrap();
    let attempt = previous.unfinished_attempt.as_ref().unwrap();
    assert!(attempt.run.is_some() && attempt.workspace.is_some() && attempt.error.is_some());
    assert!(!previous.evidence.iter().any(|e| e.kind == "commit"));
}

#[tokio::test]
async fn accumulated_project_history_does_not_overflow_a_small_execution_slice() {
    let repo = Repo::new();
    let root = tempfile::tempdir().unwrap();
    let config = ControllerConfig {
        worktree_root: Some(root.path().to_owned()),
        ..Default::default()
    };
    let mut h = Harness::with(config, super::StaticCatalog::default(), &["history"]);
    let project = project(&h, &repo).await;
    for i in 0..8 {
        let title = format!("Earlier report {i}");
        h.script.push(
            &title,
            super::report(ResultReport {
                summary: format!("Historical report {i}: {}", "detail ".repeat(4_000)),
                ..Default::default()
            }),
        );
        let mut old = draft("old", &title);
        old.artifact_refs.push(ArtifactRef {
            kind: "project".into(),
            value: project.project.id.to_string(),
        });
        h.file_one(old).await;
        h.drain_settled().await;
    }
    let coder = Coder::new(WorkerKind::Codex, &repo);
    h.ctl = Controller::new(h.store().clone(), vec![coder.clone()], h.config.clone())
        .with_clock(h.clock.clone());
    let next = h
        .file_one(code(
            &repo,
            WorkerKind::Codex,
            "small slice",
            Some(project.project.id),
        ))
        .await;
    h.drain_settled().await;
    assert_eq!(h.status(&next).await, Status::Done);
    let brief = coder.received.lock().unwrap()[0].clone();
    let context = brief.project_context.unwrap();
    assert!(serde_json::to_vec(&context).unwrap().len() > 128 * 1024);
    let view = context.execution_view();
    assert_eq!(view.work.len(), 1);
    assert_eq!(view.work[0].item, next);
    assert_eq!(view.history_items, 9);
    assert_eq!(view.snapshot, &project);
    assert!(serde_json::to_vec(&view).unwrap().len() < 16 * 1024);
    let frozen = h
        .store()
        .work_evidence_list(&next)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.kind == PROJECT_CONTEXT)
        .unwrap();
    assert_eq!(
        serde_json::from_str::<crate::handoff::ProjectContext>(&frozen.reference).unwrap(),
        context
    );
}

#[tokio::test]
async fn background_handoff_preparation_uses_no_command_lock_and_stale_results_do_not_release_work()
{
    use crate::handle::ControlHandle;
    let repo = Repo::new();
    let root = tempfile::tempdir().unwrap();
    let h = Harness::with_fleet(
        ControllerConfig {
            worktree_root: Some(root.path().to_owned()),
            ..Default::default()
        },
        vec![],
    );
    let planning = project(&h, &repo).await;
    let item = h
        .file_one(code(
            &repo,
            WorkerKind::Codex,
            "deferred",
            Some(planning.project.id),
        ))
        .await;
    h.ctl
        .hold_context(
            &h.store().work_get(&item).await.unwrap().unwrap(),
            "historical context limit".into(),
        )
        .await
        .unwrap();
    let busy = h.ctl.loop_lock.lock().await;
    let checked = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        h.ctl.prepare_handoff_rechecks(),
    )
    .await
    .expect("history preparation must not acquire the command lock")
    .unwrap();
    drop(busy);
    h.ctl
        .comment(
            &item,
            "Owner direction changed during preparation",
            "user:owner",
        )
        .await
        .unwrap();
    let waiting = h.ctl.waiting_questions().await.unwrap();
    let mut batch = super::super::batch::Batch::new(h.ctl.load().await.unwrap(), h.clock.now());
    assert!(h
        .ctl
        .recover_project_context_holds(&mut batch, &waiting, checked)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        h.status(&item).await,
        Status::Blocked(BlockedReason::NeedsDecision)
    );
    h.clock.advance(TimeDelta::seconds(31));
    let fresh = h.ctl.prepare_handoff_rechecks().await.unwrap();
    let mut batch = super::super::batch::Batch::new(h.ctl.load().await.unwrap(), h.clock.now());
    assert_eq!(
        h.ctl
            .recover_project_context_holds(&mut batch, &waiting, fresh)
            .await
            .unwrap(),
        vec![item.clone()]
    );
    h.ctl.commit(batch, &mut Default::default()).await.unwrap();
    assert_eq!(h.status(&item).await, Status::Queued);
}

#[tokio::test]
async fn a_late_saved_answer_prevents_a_prepared_technical_recovery_from_committing() {
    use crate::handle::ControlHandle;
    use rustykrab_store::AnswerSubmissionStatus;
    let repo = Repo::new();
    let root = tempfile::tempdir().unwrap();
    let h = Harness::with_fleet(
        ControllerConfig {
            worktree_root: Some(root.path().to_owned()),
            ..Default::default()
        },
        vec![],
    );
    let planning = project(&h, &repo).await;
    let item = h
        .file_one(code(
            &repo,
            WorkerKind::Codex,
            "late owner answer",
            Some(planning.project.id),
        ))
        .await;
    h.ctl
        .hold_context(
            &h.store().work_get(&item).await.unwrap().unwrap(),
            "historical context limit".into(),
        )
        .await
        .unwrap();
    let checked = h.ctl.prepare_handoff_rechecks().await.unwrap();
    let waiting = h.ctl.waiting_questions().await.unwrap();
    let question = waiting.iter().find(|q| q.item == item).unwrap().id.clone();
    let mut batch = super::super::batch::Batch::new(h.ctl.load().await.unwrap(), h.clock.now());
    assert_eq!(
        h.ctl
            .recover_project_context_holds(&mut batch, &waiting, checked)
            .await
            .unwrap(),
        vec![item.clone()]
    );
    h.ctl
        .submit_answer(
            &question,
            "Use the current project intent",
            "user:owner",
            None,
        )
        .await
        .unwrap();
    assert!(
        h.ctl.commit(batch, &mut Default::default()).await.is_err(),
        "stale recovery must roll back atomically"
    );
    assert_eq!(
        h.status(&item).await,
        Status::Blocked(BlockedReason::NeedsDecision)
    );
    let pending = h.store().question_get(&question).await.unwrap().unwrap();
    assert_eq!(
        pending.status,
        rustykrab_core::questions::QuestionStatus::Open
    );
    assert_eq!(
        pending.answer_submission.unwrap().status,
        AnswerSubmissionStatus::Pending
    );
    {
        let _guard = h.ctl.loop_lock.lock().await;
        h.ctl.apply_pending_answers_locked().await.unwrap();
    }
    let applied = h.store().question_get(&question).await.unwrap().unwrap();
    assert_eq!(
        applied.answer.as_deref(),
        Some("Use the current project intent")
    );
    assert_eq!(
        applied.answer_submission.unwrap().status,
        AnswerSubmissionStatus::Applied
    );
    assert_eq!(h.status(&item).await, Status::Ready);
}

#[tokio::test]
async fn cached_project_history_keeps_each_tasks_own_execution_slice() {
    let repo = Repo::new();
    let h = Harness::with_fleet(ControllerConfig::default(), vec![]);
    let planning = project(&h, &repo).await;
    let first = h
        .file_one(code(
            &repo,
            WorkerKind::Codex,
            "first slice",
            Some(planning.project.id),
        ))
        .await;
    let next = h
        .file_one(code(
            &repo,
            WorkerKind::Codex,
            "second slice",
            Some(planning.project.id),
        ))
        .await;
    let snap = h.ctl.load().await.unwrap();
    let mut cache = std::collections::BTreeMap::new();
    let a = h
        .ctl
        .cached_project_context(&snap, snap.item(&first).unwrap(), &mut cache)
        .await
        .unwrap()
        .unwrap();
    let b = h
        .ctl
        .cached_project_context(&snap, snap.item(&next).unwrap(), &mut cache)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(a.work, b.work);
    assert!(a.execution_items.contains(&first));
    assert!(!a.execution_items.contains(&next));
    assert!(b.execution_items.contains(&next));
    assert!(!b.execution_items.contains(&first));
    assert_eq!(
        Some(b),
        h.ctl
            .project_context(&snap, snap.item(&next).unwrap())
            .await
            .unwrap()
    );
}

/// Recorded bindings are read incrementally: a controller that already
/// reconstructed a project still sees history recorded after that, once the
/// recorded item has been compacted out of the live rows.
#[tokio::test]
async fn one_controller_keeps_history_recorded_after_its_first_reconstruction() {
    let repo = Repo::new();
    let root = tempfile::tempdir().unwrap();
    let claude = Coder::new(WorkerKind::ClaudeCode, &repo);
    let h = Harness::with_fleet(
        ControllerConfig {
            worktree_root: Some(root.path().to_owned()),
            ..Default::default()
        },
        vec![claude.clone()],
    );
    let project = project(&h, &repo).await;
    let first = h
        .file_one(code(&repo, WorkerKind::ClaudeCode, "first", None))
        .await;
    h.drain_settled().await;
    assert_eq!(h.status(&first).await, Status::Done);
    let first_commit = h
        .store()
        .work_evidence_list(&first)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.kind == "commit")
        .unwrap()
        .reference;
    h.store()
        .work_archive_compact(
            std::slice::from_ref(&first),
            Utc::now() + TimeDelta::days(8),
        )
        .await
        .unwrap();
    assert!(h.store().work_get(&first).await.unwrap().is_none());
    // The same controller (no reopen): only its recorded binding links the
    // archived item to the project now.
    let next = h
        .file_one(code(
            &repo,
            WorkerKind::ClaudeCode,
            "independent task",
            Some(project.project.id),
        ))
        .await;
    h.drain_settled().await;
    assert_eq!(h.status(&next).await, Status::Done);
    let received = claude.received.lock().unwrap()[1].clone();
    let ctx = received.project_context.unwrap();
    assert!(ctx
        .work
        .iter()
        .any(|w| w.item == first && w.evidence.iter().any(|e| e.value == first_commit)));
}

/// An unreadable controller record stays an error on every reconstruction:
/// the incremental cursor never moves past it.
#[tokio::test]
async fn an_unreadable_recorded_context_fails_every_reconstruction() {
    let repo = Repo::new();
    let h = Harness::with_fleet(ControllerConfig::default(), vec![]);
    let planning = project(&h, &repo).await;
    let id = h
        .file_one(code(
            &repo,
            WorkerKind::Codex,
            "bound",
            Some(planning.project.id),
        ))
        .await;
    let snap = h.ctl.load().await.unwrap();
    let item = snap.item(&id).unwrap();
    assert!(h.ctl.project_context(&snap, item).await.unwrap().is_some());
    h.store()
        .work_evidence_add(rustykrab_core::work::Evidence {
            item: id.clone(),
            kind: PROJECT_CONTEXT.into(),
            reference: "not a context".into(),
            hash: None,
            verified_by: Some("controller".into()),
            at: Utc::now(),
        })
        .await
        .unwrap();
    for _ in 0..2 {
        let err = h.ctl.project_context(&snap, item).await.unwrap_err();
        assert!(
            err.to_string().contains("invalid recorded project context"),
            "{err}"
        );
    }
}

/// Reconstructing a project's history walks every item in the store. It
/// once listed the projects again for each item without an explicit
/// binding: hundreds of project queries per pass, each through the store's
/// one connection. One reconstruction lists them once.
#[tokio::test]
async fn reconstruction_lists_projects_once_however_many_items_there_are() {
    use std::sync::atomic::Ordering;
    let repo = Repo::new();
    let h = Harness::with_fleet(ControllerConfig::default(), vec![]);
    let project = project(&h, &repo).await;
    let mut members = Vec::new();
    for n in 0..40 {
        members.push(
            h.file_one(code(&repo, WorkerKind::Codex, &format!("member {n}"), None))
                .await,
        );
    }
    for n in 0..260 {
        h.file_one(draft("job", &format!("unrelated {n}"))).await;
    }
    let snap = h.ctl.load().await.unwrap();
    assert!(snap.items().len() >= 300);
    let item = snap.item(&members[0]).unwrap().clone();

    let before = h.ctl.project_lists.load(Ordering::Relaxed);
    let context = h
        .ctl
        .project_context(&snap, &item)
        .await
        .unwrap()
        .expect("the repository names the project");
    let lists = h.ctl.project_lists.load(Ordering::Relaxed) - before;
    assert_eq!(context.snapshot.project.id, project.project.id);
    assert_eq!(context.work.len(), members.len());
    assert_eq!(
        lists,
        1,
        "one project listing for {} items",
        snap.items().len()
    );

    let before = h.ctl.project_lists.load(Ordering::Relaxed);
    let mut contexts = std::collections::BTreeMap::new();
    for id in &members {
        let row = snap.item(id).unwrap();
        h.ctl
            .cached_project_context(&snap, row, &mut contexts)
            .await
            .unwrap()
            .expect("a member's context");
    }
    let lists = h.ctl.project_lists.load(Ordering::Relaxed) - before;
    assert!(
        lists <= members.len(),
        "at most one listing per cached lookup, not one per item: {lists}"
    );
}

/// An item leased again on the same project revision records its execution
/// slice, not the whole history again: the first lease's row is the
/// complete receipt, each repeat is bounded by the slice. The recorded
/// bindings still resolve the item to its project with its own work entry,
/// and the slice shows the worker the same view.
#[tokio::test]
async fn repeated_leases_record_the_execution_slice_and_bindings_still_resolve() {
    use rustykrab_store::TransitionSpec;
    let repo = Repo::new();
    let h = Harness::with(
        ControllerConfig::default(),
        super::StaticCatalog::default(),
        &["history"],
    );
    let project = project(&h, &repo).await;
    let bind = |d: &mut WorkItemDraft| {
        d.artifact_refs.push(ArtifactRef {
            kind: "project".into(),
            value: project.project.id.to_string(),
        })
    };
    for i in 0..8 {
        let title = format!("Earlier report {i}");
        h.script.push(
            &title,
            super::report(ResultReport {
                summary: format!("Historical report {i}: {}", "detail ".repeat(4_000)),
                ..Default::default()
            }),
        );
        let mut old = draft("old", &title);
        bind(&mut old);
        h.file_one(old).await;
        h.drain_settled().await;
    }
    let title = "leased again";
    for _ in 0..3 {
        h.script.push(
            title,
            super::Step::Hang(Arc::new(std::sync::atomic::AtomicBool::new(false))),
        );
    }
    h.script.push(title, super::report(super::done(title)));
    let mut d = draft("again", title);
    bind(&mut d);
    let id = h.file_one(d).await;
    for n in 1..=3 {
        assert_eq!(h.tick().await.leased, vec![id.clone()]);
        // Let the worker take its hanging step before the run is aborted:
        // aborted before its first poll, the run would leave the step for
        // the final lease, which would then hang.
        let started = tokio::time::Instant::now();
        while h.script.briefs_for(title).len() < n {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(10),
                "run {n} never started"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        // The lease lapses: the run is gone and the item is ready again.
        let run = h.ctl.state().runs.remove(&id).expect("a run");
        run.handle.abort();
        h.store().work_lease_release(&id).await.unwrap();
        let mut back = TransitionSpec::new(&id, Status::Ready, "controller");
        back.expected_from = Some(Status::Running);
        h.store().work_transition_many(&[back]).await.unwrap();
    }
    h.drain_settled().await;
    assert_eq!(h.status(&id).await, Status::Done);
    let rows: Vec<_> = h
        .store()
        .work_evidence_list(&id)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == PROJECT_CONTEXT)
        .collect();
    assert_eq!(rows.len(), 4);
    let full: crate::handoff::ProjectContext = serde_json::from_str(&rows[0].reference).unwrap();
    assert_eq!(full.history_items, None);
    assert!(rows[0].reference.len() > 128 * 1024);
    for row in &rows[1..] {
        assert!(row.reference.len() < 16 * 1024, "{}", row.reference.len());
        assert_eq!(row.hash, rows[0].hash);
        let slice: crate::handoff::ProjectContext = serde_json::from_str(&row.reference).unwrap();
        assert_eq!(slice.history_items, Some(full.work.len()));
        let view = slice.execution_view();
        assert_eq!(view.history_items, full.work.len());
        assert_eq!(view.work.len(), 1);
        assert_eq!(view.work[0].item, id);
        assert_eq!(view.snapshot, &project);
    }
    // A cold controller rebuilds the bindings from these rows alone.
    let cold = Controller::new(h.store().clone(), vec![], ControllerConfig::default());
    let bindings = cold.recorded_bindings().await.unwrap();
    let (bound, own) = &bindings[&id];
    assert_eq!(bound, &project.project.id.to_string());
    assert_eq!(own.as_ref().unwrap().item, id);
}

/// The two routes an earlier run's secret took past `brief_for`: the project
/// history, and the run's own words. The next worker, here another provider,
/// gets both without it, and the ledger keeps them as they were written.
#[tokio::test]
async fn a_secret_an_earlier_run_wrote_down_stays_out_of_the_next_workers_project_history() {
    let secret = "0f1e2d3c".repeat(4);
    let command = format!("deploy --token {secret} --prod");
    let repo = Repo::new();
    let root = tempfile::tempdir().unwrap();
    let config = ControllerConfig {
        worktree_root: Some(root.path().to_owned()),
        ..Default::default()
    };
    let claude = Coder::new(WorkerKind::ClaudeCode, &repo);
    let mut h = Harness::with_fleet(config.clone(), vec![claude]);
    let project = project(&h, &repo).await;
    let first = h
        .file_one(code(
            &repo,
            WorkerKind::ClaudeCode,
            "first",
            Some(project.project.id),
        ))
        .await;
    h.drain_settled().await;
    assert_eq!(h.status(&first).await, Status::Done);
    let row = |kind: &str, verified_by: Option<&str>| rustykrab_core::work::Evidence {
        item: first.clone(),
        kind: kind.into(),
        reference: command.clone(),
        hash: None,
        verified_by: verified_by.map(Into::into),
        // After the run's own summary: the test clock is ahead of the wall's.
        at: h.clock.now(),
    };
    for evidence in [
        row("check_run", Some(crate::worker::COMMAND_RUN)),
        row("summary", None),
    ] {
        h.store().work_evidence_add(evidence).await.unwrap();
    }

    let codex = Coder::new(WorkerKind::Codex, &repo);
    h.ctl =
        Controller::new(h.store().clone(), vec![codex.clone()], config).with_clock(h.clock.clone());
    let mut continuation = code(
        &repo,
        WorkerKind::Codex,
        "continue",
        Some(project.project.id),
    );
    continuation.inputs_from = vec![rustykrab_core::work::ItemRef::Id(first.clone())];
    continuation.edges.push(rustykrab_core::work::DraftEdge {
        kind: rustykrab_core::work::EdgeKind::Blocks,
        depends_on: rustykrab_core::work::ItemRef::Id(first.clone()),
    });
    let next = h.file_one(continuation).await;
    h.drain_settled().await;
    assert_eq!(h.status(&next).await, Status::Done);

    let brief = codex.received.lock().unwrap()[0].clone();
    let sent = serde_json::to_string(&brief).unwrap();
    assert!(!sent.contains(&secret), "{sent}");
    let clean = "deploy --token <redacted> --prod";
    let context = brief.project_context.as_ref().unwrap();
    let earlier = context.work.iter().find(|w| w.item == first).unwrap();
    assert_eq!(earlier.summary, clean);
    assert!(earlier
        .evidence
        .iter()
        .any(|r| r.kind == "check_run" && r.value == clean));
    let input = brief.inputs.iter().find(|i| i.item == first).unwrap();
    assert_eq!(input.summary, clean);
    let kept = h.store().work_evidence_list(&first).await.unwrap();
    assert_eq!(kept.iter().filter(|e| e.reference == command).count(), 2);
}
