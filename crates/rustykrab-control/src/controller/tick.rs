//! One pass of the loop (plan section 6): sweep, reconcile, climb, select,
//! lease and run, age. See the module docs of `controller` for the order
//! and why.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, TimeDelta, Utc};
use rustykrab_core::work::ErrorSubclass;
use rustykrab_core::work::{
    BlockedReason, ErrorClass, Rung, RungEvent, Status, WorkError, WorkItem, WorkItemId, WorkKind,
    WorkerKind,
};
use rustykrab_core::{Error, ToolErrorKind};
use rustykrab_store::{TransitionSpec, WorkOp};
use rustykrab_tools::work_backend::{ToolState, WorkRunContext, WORK_RUN_CONTEXT};

use crate::errors::{
    apply_learned, classify, fingerprint, gap_of, Context, FailureInput, GapKind, LearnedRule,
    PolicyStop, VerifierVerdict, CLASSIFIER_RULE,
};
use crate::graph::{self, Effects};
use crate::handle::TickReport;
use crate::investigate::{fix_fingerprint, RESOLUTION_WAIT};
use crate::ladder::{self, Decision, LadderContext, LadderState, SurfaceReason};
use crate::routing::{work_class, Judged, Verdict};
use crate::worker::{check_claim_ran, run_failure_input, Brief, RunFailure, Worker, COMMAND_RUN};
use crate::workspace::{self, CodeClaim, CodeVerdict, Workspace, WORKSPACE_EVIDENCE};

use rustykrab_core::questions::QuestionKind;

use super::batch::{has_open_plan_b, Batch};
use super::brief::{brief_for, first_line, ERROR, RESULT_REPORT, RUN, SUMMARY};
use super::commit::Written;
use super::filing::{
    parked_on_landed_capability, parked_reason, unneeded_capabilities, waiting_on_mcp,
};
use super::load::{history, ladder_from, ESCALATING_ABOVE, REPLAYED, ROUTED_FOR, SWITCHED};
use super::notice::{label, Cause};
use super::proof::CapabilityVerdict;
use super::questions::NewQuestion;
use super::spend::CUMULATIVE_GUARD;
use super::{Controller, Finished, Run, RunResult};

/// Moves the ladder may make on one failure before it must surface: the
/// rejected-prerequisite and skipped-switch rungs continue the climb.
const MAX_CLIMB: usize = 16;

/// Who verified a claim: git for a commit and its paths, the adapter's
/// command record for a check (the host's catalog for a built tool is
/// `proof.rs`'s).
const BY_GIT: &str = "git";

/// One evidence row a verified claim adds: kind, reference, verifier.
type Proof = (String, String, Option<String>);

pub(super) type UpstreamBases = HashMap<std::path::PathBuf, Result<String, String>>;

/// How a failure counts in the routing record: a capability gap or a
/// policy stop is not the worker's result, so it is not recorded.
fn verdict_of(error: &WorkError) -> Option<Verdict> {
    match error.class {
        ErrorClass::Verification => Some(Verdict::NotVerified),
        ErrorClass::CapabilityGap | ErrorClass::Policy => None,
        _ => Some(Verdict::Failed),
    }
}

fn absorb(report: &mut TickReport, written: Written) {
    report.transitions += written.transitions;
    report.notices += written.notices;
    for id in written.made_ready {
        if !report.made_ready.contains(&id) {
            report.made_ready.push(id);
        }
    }
}

/// Whether the executor covers the actual tools, servers and writable scope.
/// Agent names, specialties, old categories and planner roles do not gate work.
pub(super) fn covers(worker: &dyn Worker, item: &WorkItem) -> bool {
    let caps = worker.capabilities();
    let has = |list: &[String], want: &String| list.iter().any(|x| x == want || x == "*");
    worker.accepts(item)
        && item.required_tools.iter().all(|t| has(&caps.tools, t))
        && item
            .required_mcp_servers
            .iter()
            .all(|s| has(&caps.mcp_servers, s))
        && item
            .writable_resources
            .iter()
            .all(|r| has(&caps.writable_resources, r))
}

/// The blocked state a surfaced failure parks in (sections 7 and 8).
pub(super) fn surface_reason(error: &WorkError, why: SurfaceReason) -> BlockedReason {
    if why == SurfaceReason::PolicyStop {
        return BlockedReason::NeedsDecision;
    }
    if let Some(gap) = gap_of(error) {
        return match gap.kind {
            GapKind::Knowledge => BlockedReason::NeedsDecision,
            other => parked_reason(other),
        };
    }
    match error.class {
        ErrorClass::Budget => BlockedReason::NeedsDecision,
        ErrorClass::Verification => BlockedReason::VerificationFailed,
        _ => BlockedReason::NeedsDecision,
    }
}

/// A worker's own error, made fit for the ladder: an `unknown` one, or one
/// whose subclass does not belong to its class, is classified again from
/// its detail; a missing fingerprint or observer is filled in.
fn normalise_reported(error: &WorkError, kind: WorkerKind) -> WorkError {
    let ctx = Context {
        tool: None,
        worker_kind: Some(kind),
    };
    if error.class == ErrorClass::Unknown || error.subclass.class() != error.class {
        let mut again = classify(
            &FailureInput::Raw {
                message: error.detail.clone(),
            },
            &ctx,
        );
        again.artifact_refs = error.artifact_refs.clone();
        return again;
    }
    let mut out = error.clone();
    if out.fingerprint.is_empty() {
        out.fingerprint = fingerprint(out.class, out.subclass, None, Some(kind), &out.detail);
    }
    if out.observed_by.is_empty() {
        out.observed_by = "worker_report".to_string();
    }
    out
}

/// Who stops a read-only review's report that carries more than a review
/// may: a typed `policy/scope` failure observed by this guard.
pub(super) const READ_ONLY_GUARD: &str = "read_only_guard";

/// Whether `item` is a read-only review job: an artifact ref
/// `read_only_review=true` (`rustykrab_core::dream_review::REVIEW_ONLY`),
/// as dreaming files its project-review jobs.
pub(super) fn read_only_review(item: &WorkItem) -> bool {
    item.artifact_refs
        .iter()
        .any(|r| r.kind == rustykrab_core::dream_review::REVIEW_ONLY && r.value == "true")
}

/// Whether a done claim on `item` that left its repository unchanged
/// ([`CodeVerdict::Unchanged`]) shows nothing: a `code` item (other than a
/// read-only review) whose report names no check it ran. A `code` item
/// exists to change its repository, so with no commit and no checks the
/// report is only words, as when a run's last model call broke and its
/// trailing text was taken for a report. Inspection and analysis items of
/// other kinds (`task`, `research`, ...) with a `repo:` resource, fix
/// items (`internal`, which park as a conclusion when nothing landed), and
/// a `code` report that names checks it ran ("already fixed; the tests
/// pass") still record `repository_unchanged` and may close.
pub(super) fn unchanged_code_claim(
    item: &WorkItem,
    result: &rustykrab_core::work::ResultReport,
) -> bool {
    item.kind == WorkKind::Code
        && !read_only_review(item)
        && result.commit.is_none()
        && result.changed_paths.is_empty()
        && result.checks_run.iter().all(|c| c.trim().is_empty())
}

/// The fields of a read-only review's report that carry authority a review
/// does not have: follow-up work, questions, artifacts (a classifier rule
/// among them), a commit, changed paths, checks it says ran, or a block.
/// Its summary, known limits and error are what a review reports.
pub(super) fn review_overreach(result: &rustykrab_core::work::ResultReport) -> Vec<&'static str> {
    [
        ("discovered", !result.discovered.is_empty()),
        ("questions", !result.questions.is_empty()),
        ("artifacts", !result.artifacts.is_empty()),
        ("commit", result.commit.is_some()),
        ("changed_paths", !result.changed_paths.is_empty()),
        ("checks_run", !result.checks_run.is_empty()),
        ("blocked", result.blocked.is_some()),
    ]
    .into_iter()
    .filter_map(|(field, set)| set.then_some(field))
    .collect()
}

/// The class a failed tick reports: the variant of the error it returned.
/// Exhaustive, so a new variant has to be named here.
pub(super) fn failure_class(err: &Error) -> &'static str {
    match err {
        Error::ModelProvider(_) => "model_provider",
        Error::ModelEmptyResponse(_) => "model_empty_response",
        Error::ModelRateLimit(_) => "model_rate_limit",
        Error::ModelAuthError(_) => "model_auth",
        Error::ModelBadRequest(_) => "model_bad_request",
        Error::ModelMalformedOutput(_) => "model_malformed_output",
        Error::ContextBudgetExceeded { .. } => "context_budget_exceeded",
        Error::ModelOverloaded(_) => "model_overloaded",
        Error::ContentPolicy => "content_policy",
        Error::ToolExecution(_) => "tool_execution",
        Error::Config(_) => "config",
        Error::Storage(_) => "storage",
        Error::Serialization(_) => "serialization",
        Error::Channel(_) => "channel",
        Error::Auth(_) => "auth",
        Error::NotFound(_) => "not_found",
        Error::AlreadyExists(_) => "already_exists",
        Error::PendingApproval { .. } => "pending_approval",
        Error::LockWaiting(_) => "lock_waiting",
        Error::Internal(_) => "internal",
    }
}

/// How long a fetched upstream commit is reused before the controller asks
/// the remote again. A reconcile that writes a transition clears the cache,
/// since landed work may have moved an upstream.
pub(super) const UPSTREAM_FRESH: TimeDelta = TimeDelta::minutes(3);
/// How long a failed upstream observation (an unreachable remote) is
/// reused: short, so a transient failure delays work by seconds, not
/// minutes, while an outage is not retried on every tick.
pub(super) const UPSTREAM_FAILED: TimeDelta = TimeDelta::seconds(30);

/// One repository's upstream observation and when it was made, on the
/// controller's clock.
pub(super) struct CachedBase {
    at: DateTime<Utc>,
    base: Result<String, String>,
}

impl Controller {
    /// `repo`'s upstream default-branch commit ([`workspace::fresh_base`]),
    /// reused for [`UPSTREAM_FRESH`] (a failure for [`UPSTREAM_FAILED`]).
    /// One observation serves the handoff rechecks and the lease
    /// preparation alike: the cache's lock is held across the fetch, so two
    /// callers asking for one repository at once share one fetch.
    pub(super) async fn upstream_base(&self, repo: &std::path::Path) -> Result<String, String> {
        let mut cache = self.upstream_cache.lock().await;
        let now = self.clock.now();
        if let Some(cached) = cache.get(repo) {
            let keep = if cached.base.is_ok() {
                UPSTREAM_FRESH
            } else {
                UPSTREAM_FAILED
            };
            if now >= cached.at && now - cached.at < keep {
                return cached.base.clone();
            }
        }
        let base = workspace::fresh_base(repo).await;
        cache.insert(
            repo.to_path_buf(),
            CachedBase {
                at: now,
                base: base.clone(),
            },
        );
        base
    }

    /// One upstream observation per repository per pass, outside loop_lock.
    /// Selection rechecks current authority, scope and state under the lock;
    /// these Git objects are data, never authorization to start an item.
    pub(super) async fn prepare_upstream_bases(&self) -> Result<UpstreamBases, Error> {
        let mut bases = UpstreamBases::new();
        if self.is_draining() || self.config.worktree_root.is_none() {
            return Ok(bases);
        }
        let snap = self.load().await?;
        for item in snap.items().iter().filter(|i| {
            matches!(i.status, Status::Queued | Status::Ready)
                && i.held_by.is_none()
                && !snap.has_children(&i.id)
        }) {
            let Some(repo) = Workspace::repo_of(&item.writable_resources) else {
                continue;
            };
            if bases.contains_key(&repo) {
                continue;
            }
            let base = self.upstream_base(&repo).await;
            bases.insert(repo, base);
        }
        Ok(bases)
    }

    /// One pass, and its outcome recorded for [`LoopStatus`]: a completed
    /// pass sets `last_tick` and clears the failure count, a failed one
    /// records its time and class and counts up.
    ///
    /// [`LoopStatus`]: crate::handle::LoopStatus
    pub(super) async fn tick_locked(
        &self,
        handoffs: Result<Option<super::project_context::HandoffChecks>, Error>,
        upstream: Result<UpstreamBases, Error>,
    ) -> Result<TickReport, Error> {
        #[cfg(test)]
        let injected = self.state().fail_next_tick.take();
        #[cfg(not(test))]
        let injected: Option<Error> = None;
        let result = match injected {
            Some(err) => Err(err),
            None => match handoffs {
                Ok(handoffs) => match upstream {
                    Ok(upstream) => self.tick_pass(handoffs, &upstream).await,
                    Err(error) => Err(error),
                },
                Err(error) => Err(error),
            },
        };
        let now = self.clock.now();
        let mut state = self.state();
        match &result {
            Ok(_) => {
                state.last_tick = Some(now);
                state.consecutive_failures = 0;
            }
            Err(err) => {
                state.last_failure = Some((now, failure_class(err)));
                state.consecutive_failures = state.consecutive_failures.saturating_add(1);
            }
        }
        result
    }

    async fn tick_pass(
        &self,
        handoffs: Option<super::project_context::HandoffChecks>,
        upstream: &UpstreamBases,
    ) -> Result<TickReport, Error> {
        self.phase("answers");
        self.apply_pending_answers_locked().await?;
        self.retire_execution_budget_holds().await?;
        let now = self.clock.now();
        let first = !self.state().resumed;
        if first {
            self.load_recurrence(now).await?;
            self.load_learned().await?;
        }
        self.judgment().await?;
        let mut report = TickReport::default();
        let mut noticed: HashSet<WorkItemId> = HashSet::new();
        self.phase("sweep");
        self.sweep(now, first, &mut report, &mut noticed, handoffs)
            .await?;
        self.state().resumed = true;
        self.phase("reconcile");
        self.reconcile_all(now, &mut report, &mut noticed).await?;
        if !report.reconciled.is_empty() {
            // Landed work may have moved an upstream: look again next pass.
            self.upstream_cache.lock().await.clear();
        }
        // Draining for shutdown: nothing new starts, what runs finishes.
        if !self.is_draining() {
            self.phase("lease");
            self.start_matching_templates_locked().await?;
            self.select_and_lease(&mut report, upstream).await?;
        }
        self.phase("age");
        self.age(now, &mut report).await?;
        Ok(report)
    }

    // ── 1. resume and sweep ─────────────────────────────────────────────

    /// Plan 6.7 on every tick, in one transaction.
    async fn sweep(
        &self,
        now: DateTime<Utc>,
        first: bool,
        report: &mut TickReport,
        noticed: &mut HashSet<WorkItemId>,
        handoffs: Option<super::project_context::HandoffChecks>,
    ) -> Result<(), Error> {
        let mut b = Batch::new(self.load().await?, now);
        let all: Vec<WorkItemId> = b.snap.items().iter().map(|i| i.id.clone()).collect();

        // Stored state that disagrees with its derivation is a controller
        // defect: cascade holds on leaves always (nothing about them
        // depends on time; a parent's status is its roll-up), and roll-ups
        // on the first tick, from the rows as stored.
        let mut probe = b.snap.clone();
        let mut fixes = Effects::default();
        let leaves: Vec<WorkItemId> = all
            .iter()
            .filter(|id| !probe.has_children(id))
            .cloned()
            .collect();
        for _ in 0..=leaves.len() {
            let mut moved = false;
            for id in &leaves {
                if let Some(t) = graph::hold_recompute(&probe, id) {
                    probe.apply(
                        &Effects {
                            transitions: vec![t.clone()],
                            ..Effects::default()
                        },
                        now,
                    );
                    fixes.transitions.push(t);
                    moved = true;
                }
            }
            if !moved {
                break;
            }
        }
        if first {
            let timed = |id: &str| {
                probe
                    .item(id)
                    .is_some_and(|i| matches!(i.trigger, rustykrab_core::work::Trigger::At(_)))
            };
            let rollups: Vec<_> = graph::rollup_all(&probe, &all, now)
                .into_iter()
                .filter(|t| !timed(&t.item))
                .collect();
            fixes.transitions.extend(rollups);
        }
        if !fixes.transitions.is_empty() {
            let found: Vec<String> = fixes
                .transitions
                .iter()
                .map(|t| format!("{} stored {} but derives {}", t.item, t.from, t.to))
                .collect();
            b.corrections(&fixes);
            if let Err(why) = self.file_defect(&mut b, &found) {
                tracing::warn!(%why, "resume defect not filed");
            }
        }
        let mut changed: Vec<WorkItemId> = fixes.touched();

        // Expiries first, with their cascade, so an expired chain does not
        // start one more step.
        for id in graph::due_expiries(&b.snap, now) {
            if b.status(&id).is_none_or(|s| s.is_closed()) {
                continue;
            }
            changed.extend(b.close(&id, Status::Expired, "controller", "expires_at passed"));
            report.expired.push(id);
        }

        // Liveness renews an inactivity lease. Trusted merge repairs also
        // need observed changes to the conflicted work, not just more output.
        self.phase("observe_execution");
        let mut merge_stalls = self.observe_execution().await?;
        self.phase("sweep");
        let ttl = i64::try_from(self.config.lease_ttl_seconds)
            .ok()
            .and_then(TimeDelta::try_seconds)
            .unwrap_or(TimeDelta::MAX);
        let past_ttl =
            |since: DateTime<Utc>| since.checked_add_signed(ttl).is_some_and(|d| d < now);
        let stalled: Vec<(WorkItemId, String, DateTime<Utc>)> = self
            .state()
            .runs
            .iter()
            .filter(|(id, r)| {
                !r.reported
                    && !r.handle.is_finished()
                    && (past_ttl(r.since) || merge_stalls.contains_key(*id))
            })
            .map(|(id, r)| (id.clone(), r.worker.clone(), r.since))
            .collect();
        for (id, worker, _since) in stalled {
            if !b.status(&id).is_some_and(|s| s.is_active())
                || self.state().cancelling.contains(&id)
            {
                continue;
            }
            let Some(item) = b.snap.item(&id).cloned() else {
                continue;
            };
            let failure = merge_stalls
                .remove(&id)
                .unwrap_or_else(|| FailureInput::ToolResult {
                    tool: String::new(),
                    kind: ToolErrorKind::Timeout,
                    message: format!(
                        "stalled: no observed worker activity within the {}s lease",
                        self.config.lease_ttl_seconds
                    ),
                });
            let error = classify(
                &failure,
                &Context {
                    tool: None,
                    worker_kind: Some(self.worker_kind(&worker)),
                },
            );
            b.revoke.push(id.clone());
            // A stall is a judged failure like any other: the breaker
            // counts it before the ladder moves.
            match self.judge_attempt(&mut b, &item, &error).await? {
                Some(trip) => changed.extend(self.trip(&mut b, &item, &error, trip).await?),
                None => changed.extend(self.climb(&mut b, &item, &worker, error).await?),
            }
        }

        // A restart does not kill a run that lives outside this process
        // (a peer's task): one its worker still holds is re-attached before
        // anything below returns to ready (`reattach.rs`, Phase 5).
        if first {
            self.reattach(&b).await;
        }

        // Leases no run of this process holds, past their TTL by the
        // store's own clock (it stamped them): returned to `ready` with a
        // repair note. Nothing fails because a run was lost.
        for lease in self.store.work_leases_expired(Utc::now()).await? {
            if !b.status(&lease.item).is_some_and(|s| s.is_active()) {
                continue;
            }
            // A cancel that stopped the run and waits for loop_lock records
            // the item's end itself.
            let ours = {
                let state = self.state();
                state.runs.contains_key(&lease.item)
                    || state.finished.contains_key(&lease.item)
                    || state.cancelling.contains(&lease.item)
            };
            if ours {
                continue;
            }
            changed.extend(b.resume_to(
                &lease.item,
                Status::Ready,
                format!(
                    "the lease on {} expired without a heartbeat; returned to ready with a repair \
                     note",
                    lease.worker
                ),
            ));
        }

        // A restart: this process runs nothing yet, so every active leaf
        // is a run that did not survive. Nothing fails because of it.
        if first {
            let orphans: Vec<WorkItemId> = {
                let state = self.state();
                b.snap
                    .items()
                    .iter()
                    .filter(|i| {
                        i.status.is_active()
                            && !b.snap.has_children(&i.id)
                            && !state.runs.contains_key(&i.id)
                            && !state.finished.contains_key(&i.id)
                            && !state.cancelling.contains(&i.id)
                    })
                    .map(|i| i.id.clone())
                    .collect()
            };
            for id in orphans {
                changed.extend(
                    b.resume_to(
                        &id,
                        Status::Ready,
                        "the run did not survive a restart; returned to ready with a repair note"
                            .to_string(),
                    ),
                );
            }
        }

        // Capability items that landed release what waited on them, and a
        // configured MCP server releases what named it. A need with a
        // registered probe releases only on proof for the item's current
        // repair generation (`proof.rs`); one without is availability only.
        for id in parked_on_landed_capability(&b.snap) {
            let reason = match self.revival_proven(&b.snap, &id).await? {
                false => {
                    changed.extend(self.investigate_revival_refusal(&mut b, &id).await?);
                    continue;
                }
                true if super::proof::has_registered_need(&b.snap, &id) => {
                    "capability landed and its operation was proven on its executor"
                }
                true => "capability landed (availability only: no registered operation probe)",
            };
            changed.extend(b.move_to(&id, Status::Queued, "controller", reason));
        }
        for id in waiting_on_mcp(&b.snap, |s| self.catalog.mcp_server_configured(s)) {
            changed.extend(b.move_to(&id, Status::Queued, "controller", "MCP server configured"));
        }
        // A capability item nothing waits on any more is cancelled before
        // anyone leases it (6.2): the chain that needed it closed.
        for (id, origin) in unneeded_capabilities(&b.snap) {
            changed.extend(b.cancel_unneeded(&id, &origin));
        }

        // Questions (section 7): research that landed answers its
        // question, a plan B that ran closes the question held for it, a
        // closed item's question is obsolete, and a stored credential wakes
        // the item parked on it.
        let waiting = self.waiting_questions().await?;
        self.sweep_questions(&mut b, &waiting).await?;
        changed.extend(self.wake_on_credentials(&mut b, &waiting));
        changed.extend(
            self.recover_project_context_holds(&mut b, &waiting, handoffs)
                .await?,
        );

        // Availability is queue waiting, never a failed attempt. Recover
        // historical holds without requiring a resource to be available yet.
        changed.extend(self.recover_worker_waits(&mut b, &waiting));
        changed.extend(self.recover_resolution_waiters(&mut b).await?);

        // Step 7 for subtrees: a stalled parent re-plans, then surfaces
        // once; a chain open past the digest window gets its digest (6.6).
        changed.extend(self.stalled_subtrees(&mut b, now, &waiting).await?);
        self.digests(&mut b, now).await?;

        // Readiness (time triggers that fired), roll-ups and verification.
        changed.extend(all);
        b.settle(changed);
        if let Some(written) = self.commit(b, noticed).await? {
            absorb(report, written);
        }
        Ok(())
    }

    // ── 2. reconcile ────────────────────────────────────────────────────

    /// Every finished run and handed-in report, one transaction each.
    async fn reconcile_all(
        &self,
        now: DateTime<Utc>,
        report: &mut TickReport,
        noticed: &mut HashSet<WorkItemId>,
    ) -> Result<(), Error> {
        let (mut ready, done_runs) = {
            let mut state = self.state();
            let ready: Vec<(WorkItemId, Finished)> = state.finished.drain().collect();
            let ids: Vec<WorkItemId> = state
                .runs
                .iter()
                .filter(|(_, r)| r.handle.is_finished())
                .map(|(id, _)| id.clone())
                .collect();
            let runs: Vec<(WorkItemId, Run)> = ids
                .into_iter()
                .filter_map(|id| state.runs.remove(&id).map(|r| (id, r)))
                .collect();
            (ready, runs)
        };
        for (id, mut run) in done_runs {
            if run.reported {
                self.record_run(&id, &run, "ended").await;
                continue;
            }
            let outcome: RunResult = match (&mut run.handle).await {
                Ok(result) => result,
                Err(e) => Err(Error::Internal(format!("worker run ended abnormally: {e}"))),
            };
            let how = if outcome
                .as_ref()
                .is_err_and(|error| self.availability_error(&run.worker, error))
            {
                "resource_wait"
            } else {
                "ended"
            };
            self.record_run(&id, &run, how).await;
            ready.push((
                id,
                Finished {
                    worker: run.worker,
                    outcome,
                },
            ));
        }
        ready.sort_by(|a, b| a.0.cmp(&b.0));
        for (id, finished) in ready {
            if self.state().cancelling.contains(&id) {
                // A cancel stopped this run; its result is not judged.
                continue;
            }
            let mut b = Batch::new(self.load().await?, now);
            if !b.status(&id).is_some_and(|s| s.is_active()) {
                // Cancelled, expired or returned meanwhile: the result is
                // no longer the item's.
                continue;
            }
            // A capability's done claim is judged by probes on the worker
            // that failed what waits on it; each takes one of that worker's
            // slots, so the claim waits for a free one, as a lease would.
            if let Ok(result) = &finished.outcome {
                if self.probe_waits(&b.snap, &id, result).await? {
                    self.state().finished.insert(id, finished);
                    continue;
                }
            }
            self.reconcile_one(&mut b, &id, &finished).await?;
            let judged = std::mem::take(&mut b.judged);
            match self.commit(b, noticed).await {
                Ok(Some(written)) => {
                    absorb(report, written);
                    report.reconciled.push(id);
                    // Only once the transition is written, so a result
                    // deferred to the next tick is not counted twice.
                    for j in &judged {
                        self.routing.record(j).await;
                    }
                }
                Ok(None) => {
                    self.state().finished.insert(id, finished);
                }
                Err(e) => {
                    tracing::warn!(item = %id, error = %e, "reconcile not written; the lease will resume it");
                }
            }
        }
        Ok(())
    }

    /// Verify one result and write its consequences (section 5, step 5).
    async fn reconcile_one(
        &self,
        b: &mut Batch,
        id: &str,
        finished: &Finished,
    ) -> Result<(), Error> {
        let Some(item) = b.snap.item(id).cloned() else {
            return Ok(());
        };
        let worker = finished.worker.as_str();
        let mut changed = match &finished.outcome {
            // The host ended the run on its way down: not the worker's
            // failure. Back to `ready`, lease released, no rung, no repair
            // counted; the worktree stays for retention and the next daemon
            // runs the item again.
            Err(e) if RunFailure::from_error(e).is_some_and(|f| f.is_interrupted()) => b.resume_to(
                id,
                Status::Ready,
                format!(
                    "the run on {worker} was interrupted by a daemon shutdown; returned to \
                         ready"
                ),
            ),
            Err(e) if self.availability_error(worker, e) => {
                self.queue_after_unavailable(b, id, worker)
            }
            Err(e) => {
                // A typed `RunFailure` (a spent budget, a model that never
                // reported) comes back typed; anything else as the core
                // error reports it.
                let error = classify(
                    &run_failure_input(e),
                    &Context {
                        tool: None,
                        worker_kind: Some(self.worker_kind(worker)),
                    },
                );
                self.fail(b, &item, worker, error, &[]).await?
            }
            Ok(result) => {
                if !result.summary.trim().is_empty() {
                    b.note(
                        &item.id,
                        rustykrab_core::work::EventKind::Comment,
                        &format!("worker:{worker}"),
                        format!("Agent reported: {}", {
                            let said = result.summary.trim();
                            crate::investigate::redact::start_of(said, 900)
                                .unwrap_or_else(|| said.to_string())
                        }),
                    );
                }
                self.judge(b, &item, worker, result).await?
            }
        };
        // A read-only review files nothing: its guard failed it above.
        if let (Ok(result), false) = (&finished.outcome, read_only_review(&item)) {
            changed.extend(
                self.file_discovered(b, &item, worker, &result.discovered)
                    .await,
            );
        }
        b.settle(changed);
        Ok(())
    }

    /// Judge a report (section 5: every result is a claim): an error is a
    /// failure; `needs_tool` climbs the ladder's order 2 (a tool that
    /// exists is loaded, one that does not is built); any other typed block
    /// parks (a cascade reason is not the worker's to claim); questions
    /// park as `needs_decision`; a `done` claim with an empty summary, or
    /// with claims the evidence does not bear out ([`Self::verify_claims`]),
    /// fails verification; a fix item that landed nothing checked (no
    /// commit git verified, no classifier rule that replayed) parks for its
    /// owner with its conclusion as the question
    /// ([`Self::park_unlanded_fix`]); otherwise the item is `done`, its
    /// artifacts evidence verified by the report and its checked claims
    /// evidence verified by what checked them.
    async fn judge(
        &self,
        b: &mut Batch,
        item: &WorkItem,
        worker: &str,
        result: &rustykrab_core::work::ResultReport,
    ) -> Result<Vec<WorkItemId>, Error> {
        let kind = self.worker_kind(worker);
        let ctx = Context {
            tool: None,
            worker_kind: Some(kind),
        };
        // A read-only review reports a summary, known limits or an error;
        // a report that carries more is stopped before any of it is stored
        // or acted on (whatever the worker type: its adapter's read-only
        // flags stop host writes, not what the report claims).
        if read_only_review(item) {
            let overreach = review_overreach(result);
            if !overreach.is_empty() {
                let mut error = classify(
                    &FailureInput::Policy {
                        stop: PolicyStop::Scope,
                        detail: format!(
                            "a read-only review's report may carry only a summary, known limits \
                             or an error; it carried {}",
                            overreach.join(", ")
                        ),
                    },
                    &ctx,
                );
                error.observed_by = READ_ONLY_GUARD.to_string();
                return self.fail(b, item, worker, error, &[]).await;
            }
        }
        if let Some(error) = &result.error {
            let error = normalise_reported(error, kind);
            return self.fail(b, item, worker, error, &result.artifacts).await;
        }
        if let Some(blocked) = result.blocked.as_ref().filter(|bl| bl.reason.is_cascade()) {
            let error = classify(
                &FailureInput::Verifier {
                    verdict: VerifierVerdict::ClaimMismatch,
                    detail: format!(
                        "the worker reported {}, which only the controller's cascade sets",
                        Status::Blocked(blocked.reason)
                    ),
                },
                &ctx,
            );
            return self.fail(b, item, worker, error, &result.artifacts).await;
        }
        // Questions and blocks only the user can meet go through the
        // router (section 7).
        if let Some(changed) = self.judge_questions(b, item, worker, result).await? {
            return Ok(changed);
        }
        if let Some(blocked) = &result.blocked {
            if blocked.reason.is_cascade() {
                let error = classify(
                    &FailureInput::Verifier {
                        verdict: VerifierVerdict::ClaimMismatch,
                        detail: format!(
                            "the worker reported {}, which only the controller's cascade sets",
                            Status::Blocked(blocked.reason)
                        ),
                    },
                    &ctx,
                );
                return self.fail(b, item, worker, error, &result.artifacts).await;
            }
            if blocked.reason == BlockedReason::NeedsTool {
                // Section 7: `needs_tool` is a capability gap for the
                // ladder, never a question. Order 2 loads a tool the host
                // has and builds one it does not (section 8).
                let tool = blocked
                    .needs
                    .first()
                    .cloned()
                    .unwrap_or_else(|| blocked.detail.clone());
                let error = classify(
                    &FailureInput::CapabilityGap {
                        gap: GapKind::Tool,
                        name: crate::routing::tool_subject(&tool).to_string(),
                    },
                    &ctx,
                );
                return self.fail(b, item, worker, error, &result.artifacts).await;
            }
            // No item parks with a blank question: a blocked report that
            // says nothing falls back to the report's summary, then to a
            // sentence naming the reason.
            let detail = [blocked.detail.trim(), result.summary.trim()]
                .into_iter()
                .find(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    format!(
                        "the worker reported {} without saying what it needs",
                        Status::Blocked(blocked.reason)
                    )
                });
            let text = if blocked.needs.is_empty() {
                detail
            } else {
                format!("{detail} (needs {})", blocked.needs.join(", "))
            };
            return self.park(b, item, blocked.reason, &text).await;
        }
        if result.summary.trim().is_empty() {
            let error = classify(
                &FailureInput::Verifier {
                    verdict: VerifierVerdict::Incomplete,
                    detail: "the report claims done with an empty summary".to_string(),
                },
                &ctx,
            );
            return self.fail(b, item, worker, error, &result.artifacts).await;
        }
        let rules = match self.replay_rules(item, result).await? {
            Ok(rules) => rules,
            Err(why) => {
                let error = classify(
                    &FailureInput::Verifier {
                        verdict: VerifierVerdict::ClaimMismatch,
                        detail: why,
                    },
                    &ctx,
                );
                return self.fail(b, item, worker, error, &result.artifacts).await;
            }
        };
        let mut proofs = match self.verify_claims(item, result).await? {
            Ok(proofs) => proofs,
            Err((verdict, why)) => {
                let error = classify(
                    &FailureInput::Verifier {
                        verdict,
                        detail: why,
                    },
                    &ctx,
                );
                return self.fail(b, item, worker, error, &result.artifacts).await;
            }
        };
        let verified_commit = proofs
            .iter()
            .find(|(kind, _, by)| kind == "commit" && by.as_deref() == Some(BY_GIT))
            .map(|(_, commit, _)| commit.clone());
        if let Some(why) = self.verify_merge_recovery(item, verified_commit).await? {
            let error = classify(
                &FailureInput::Verifier {
                    verdict: VerifierVerdict::ClaimMismatch,
                    detail: why,
                },
                &ctx,
            );
            return self.fail(b, item, worker, error, &result.artifacts).await;
        }
        // A capability item: proven on the executor that needs it, or, with
        // no registered probe, available (`proof.rs`). Catalog presence is
        // never proof.
        let mut proven = String::new();
        if item.kind == WorkKind::Capability {
            match self.judge_capability(&b.snap, item).await? {
                CapabilityVerdict::Proven(operations) => {
                    proven = format!(" (operation proven: {})", operations.join(", "));
                }
                CapabilityVerdict::AvailabilityOnly(rows) => {
                    proofs.extend(rows);
                    proven = " (availability only: no registered operation probe)".to_string();
                }
                CapabilityVerdict::Unproven(verdict, why) => {
                    let error = classify(
                        &FailureInput::Verifier {
                            verdict,
                            detail: why,
                        },
                        &ctx,
                    );
                    return self.fail(b, item, worker, error, &result.artifacts).await;
                }
            }
        }
        // A fix item (the ladder's item for a recurring or unknown failure)
        // is done only when it landed something checked: a commit git
        // verified in its worktree, or a classifier rule that replayed. A
        // report that changed nothing is a conclusion, not a fix: it goes
        // to the owner as the item's question.
        if let Some(fingerprint) = fix_fingerprint(item.kind, &item.artifact_refs) {
            let committed = proofs
                .iter()
                .any(|(kind, _, by)| kind == "commit" && by.as_deref() == Some(BY_GIT));
            if !committed && rules.is_empty() {
                return self
                    .park_unlanded_fix(b, item, worker, fingerprint, result, &proofs)
                    .await;
            }
        }
        for artifact in super::breaker::reported_artifacts(b, &item.id, worker, &result.artifacts) {
            // A landed rule is verified by the replay above, not by being
            // in the report; an adapter's command record is what checks
            // were verified against.
            let verified = if artifact.kind == CLASSIFIER_RULE {
                REPLAYED
            } else {
                RESULT_REPORT
            };
            b.evidence(&item.id, &artifact.kind, &artifact.value, Some(verified));
        }
        b.learned.extend(rules);
        b.evidence(&item.id, SUMMARY, result.summary.trim(), None);
        let proved = |kind: &str| proofs.iter().any(|(k, _, _)| k == kind);
        for (kind, reference, by) in &proofs {
            b.evidence(&item.id, kind, reference, by.as_deref());
        }
        // Claims nothing checked stay on the record, unverified.
        if !proved("changed_path") {
            for path in &result.changed_paths {
                b.evidence(&item.id, "changed_path", path, None);
            }
        }
        if !proved("commit") {
            if let Some(commit) = &result.commit {
                b.evidence(&item.id, "commit", commit, None);
            }
        }
        if !proved("check_run") {
            for check in &result.checks_run {
                b.evidence(&item.id, "check_run", check, None);
            }
        }
        for limit in &result.known_limits {
            b.evidence(&item.id, "known_limit", limit, None);
        }
        self.judged(b, item, worker, Verdict::Verified).await?;
        b.own(
            &item.id,
            Status::Verifying,
            "controller",
            "checking the result report",
            None,
        );
        Ok(b.close(
            &item.id,
            Status::Done,
            "controller",
            format!(
                "verified on {worker}{proven}: {} artifact(s); {}",
                result.artifacts.len(),
                first_line(&result.summary)
            ),
        ))
    }

    /// The classifier rules an `internal` item's report lands (section 9,
    /// scenario 14), each checked as the item's `done_when` says: replaying
    /// a failure the item was filed for (the `item` refs it carries) through
    /// the classifier with the rule must yield a class other than
    /// `unknown`. `Err` names the rule that fails, which fails the report.
    /// Any other item's rules are not rules, just artifacts.
    async fn replay_rules(
        &self,
        item: &WorkItem,
        result: &rustykrab_core::work::ResultReport,
    ) -> Result<Result<Vec<LearnedRule>, String>, Error> {
        let raw: Vec<&str> = result
            .artifacts
            .iter()
            .filter(|a| a.kind == CLASSIFIER_RULE)
            .map(|a| a.value.as_str())
            .collect();
        if raw.is_empty() {
            return Ok(Ok(Vec::new()));
        }
        let mut failures: Vec<WorkError> = Vec::new();
        for r in item.artifact_refs.iter().filter(|r| r.kind == "item") {
            if let Some(e) = ladder::last_error(&self.store.work_events(&r.value).await?) {
                failures.push(e);
            }
        }
        let ctx = Context {
            tool: None,
            worker_kind: None,
        };
        let mut rules = Vec::new();
        for text in raw {
            let rule = match LearnedRule::parse(&item.id, text) {
                Ok(rule) => rule,
                Err(why) => return Ok(Err(format!("classifier_rule {text:?}: {why}"))),
            };
            // The rule has to do the classifying: a failure the built-in
            // table already knows "replays" as known whatever the rule says.
            let replays = failures.iter().any(|f| {
                f.class == ErrorClass::Unknown
                    && apply_learned(f.clone(), std::slice::from_ref(&rule), &ctx).class
                        != ErrorClass::Unknown
            });
            if !replays {
                return Ok(Err(format!(
                    "classifier_rule {text:?} does not classify the failure this item was filed for"
                )));
            }
            rules.push(rule);
        }
        Ok(Ok(rules))
    }

    /// What the controller checks of a claimed result beyond its summary
    /// (section 5), as evidence rows to add, or the verdict and why when
    /// the result claims more than the evidence shows:
    ///
    /// - a repository-scoped item's commit and changed paths, against its
    ///   workspace ([`workspace::verify`]); any result that claims a
    ///   commit or paths with no workspace to check them against claims
    ///   beyond the evidence;
    /// - every check it names, against the commands its adapter recorded
    ///   the agent running ([`COMMAND_RUN`]), where any were recorded.
    ///
    /// A capability item's claim is judged after these, by
    /// [`Controller::judge_capability`] (`proof.rs`).
    async fn verify_claims(
        &self,
        item: &WorkItem,
        result: &rustykrab_core::work::ResultReport,
    ) -> Result<Result<Vec<Proof>, (VerifierVerdict, String)>, Error> {
        let mut proofs: Vec<Proof> = Vec::new();
        if Workspace::repo_of(&item.writable_resources).is_some()
            || result.commit.is_some()
            || !result.changed_paths.is_empty()
        {
            match self.workspace_of(&item.id).await? {
                Some(ws) => {
                    let claim_commit = result.commit.clone();
                    let claim_paths = result.changed_paths.clone();
                    let verdict = tokio::task::spawn_blocking(move || {
                        workspace::verify(
                            &ws,
                            CodeClaim {
                                commit: claim_commit.as_deref(),
                                changed_paths: &claim_paths,
                            },
                        )
                    })
                    .await
                    .map_err(|e| Error::Internal(format!("verification task failed: {e}")))?;
                    match verdict {
                        Ok(CodeVerdict::Unchanged { .. }) if unchanged_code_claim(item, result) => {
                            return Ok(Err((
                                VerifierVerdict::Incomplete,
                                "a code item's report claims done, but its repository is \
                                 unchanged (no commit on its branch, no changed paths) and it \
                                 names no check that was run: nothing shows the work was done \
                                 or that none was needed"
                                    .to_string(),
                            )))
                        }
                        Ok(CodeVerdict::Unchanged { base }) => {
                            proofs.push(("repository_unchanged".into(), base, Some(BY_GIT.into())));
                        }
                        Ok(CodeVerdict::Verified {
                            commit,
                            changed_paths,
                        }) => {
                            proofs.push(("commit".into(), commit, Some(BY_GIT.into())));
                            for path in changed_paths {
                                proofs.push(("changed_path".into(), path, Some(BY_GIT.into())));
                            }
                        }
                        Ok(CodeVerdict::Mismatch(why)) => {
                            return Ok(Err((VerifierVerdict::ClaimMismatch, why)))
                        }
                        Ok(CodeVerdict::Incomplete(why)) => {
                            return Ok(Err((VerifierVerdict::Incomplete, why)))
                        }
                        Err(why) => {
                            return Ok(Err((
                                VerifierVerdict::Incomplete,
                                format!("the claim could not be checked: {why}"),
                            )))
                        }
                    }
                }
                None if result.commit.is_some() || !result.changed_paths.is_empty() => {
                    return Ok(Err((
                        VerifierVerdict::ClaimMismatch,
                        "the result claims a commit or changed paths, but the item has no \
                         workspace to check them against (name its repository as a \
                         repo:<path> writable resource)"
                            .to_string(),
                    )));
                }
                None => {}
            }
        }
        let ran: Vec<String> = result
            .artifacts
            .iter()
            .filter(|a| a.kind == COMMAND_RUN)
            .map(|a| a.value.to_lowercase())
            .collect();
        if !ran.is_empty() {
            for check in &result.checks_run {
                if check.trim().is_empty() {
                    continue;
                }
                if !check_claim_ran(check, &ran) {
                    return Ok(Err((
                        VerifierVerdict::ClaimMismatch,
                        format!(
                            "the result says the check `{check}` ran, but it is not among \
                             the {} command(s) the worker ran",
                            ran.len()
                        ),
                    )));
                }
                proofs.push(("check_run".into(), check.clone(), Some(COMMAND_RUN.into())));
            }
        }
        Ok(Ok(proofs))
    }

    /// A capability item's mode: its review facet, the one source of
    /// truth for build, acquisition or request. `None` for any other item
    /// and for a capability without one.
    pub(super) async fn capability_mode(
        &self,
        item: &str,
    ) -> Result<Option<rustykrab_core::work::CapabilityMode>, Error> {
        Ok(self
            .store
            .work_facets_get(item)
            .await?
            .and_then(|f| f.capability))
    }

    /// The routed class of `item` (section 10), read with its facet.
    pub(super) async fn class_of(&self, item: &WorkItem) -> Result<Option<String>, Error> {
        let mode = match item.kind {
            WorkKind::Capability => self.capability_mode(&item.id).await?,
            _ => None,
        };
        Ok(work_class(item, mode))
    }

    /// The workspace the item's latest run was given, from its lease-time
    /// evidence.
    pub(super) async fn workspace_of(&self, item: &str) -> Result<Option<Workspace>, Error> {
        Ok(self
            .store
            .work_evidence_list(item)
            .await?
            .iter()
            .rev()
            .find(|e| e.kind == WORKSPACE_EVIDENCE && e.verified_by.is_none() && e.hash.is_some())
            .and_then(|e| serde_json::from_str(&e.reference).ok()))
    }

    /// Queue a judged result of a routed class for its worker's routing
    /// record (section 10), written once the batch is.
    async fn judged(
        &self,
        b: &mut Batch,
        item: &WorkItem,
        worker: &str,
        verdict: Verdict,
    ) -> Result<(), Error> {
        let Some(class) = self.class_of(item).await? else {
            return Ok(());
        };
        let repairs = self.ladder_of(item).await?.used(Rung::Repair);
        // The run this result came from: the item's latest `run` pointer.
        let run = self
            .store
            .work_evidence_list(&item.id)
            .await?
            .into_iter()
            .rev()
            .find(|e| e.kind == RUN)
            .map(|e| e.reference);
        let usage = run
            .as_deref()
            .and_then(|r| self.worker(worker).and_then(|w| w.usage(r)));
        let wall_seconds = match (usage, self.store.work_lease_get(&item.id).await?) {
            (Some(u), _) if u.wall_ms > 0 => u.wall_ms / 1_000,
            (_, Some(lease)) => {
                u64::try_from((Utc::now() - lease.since).num_seconds()).unwrap_or(0)
            }
            _ => 0,
        };
        b.judged.push(Judged {
            worker: worker.to_string(),
            worker_kind: self.worker_kind(worker),
            item: item.id.clone(),
            class,
            verdict,
            repairs,
            wall_seconds,
            usage,
            at: b.now,
        });
        Ok(())
    }

    /// A failed run: its partial artifacts and its error as evidence, then
    /// the ladder.
    pub(super) async fn fail(
        &self,
        b: &mut Batch,
        item: &WorkItem,
        worker: &str,
        error: WorkError,
        artifacts: &[rustykrab_core::work::ArtifactRef],
    ) -> Result<Vec<WorkItemId>, Error> {
        // What the built-in classifiers left unknown, a landed rule may
        // know (section 9, scenario 14).
        let error = apply_learned(
            error,
            &self.state().learned,
            &Context {
                tool: None,
                worker_kind: Some(self.worker_kind(worker)),
            },
        );
        for artifact in super::breaker::reported_artifacts(b, &item.id, worker, artifacts) {
            b.evidence(&item.id, &artifact.kind, &artifact.value, None);
        }
        b.evidence.push(rustykrab_core::work::Evidence {
            item: item.id.clone(),
            kind: ERROR.to_string(),
            reference: format!(
                "{}/{}: {}",
                error.class.as_str(),
                error.subclass.as_str(),
                error.detail
            ),
            hash: Some(error.fingerprint.clone()),
            verified_by: Some(error.observed_by.clone()),
            at: b.now,
        });
        // A claim beyond the evidence is recorded as what it is (section
        // 5): the item passes through `verifying` into
        // `blocked(verification_failed)` before the ladder moves it on.
        if error.class == ErrorClass::Verification
            && b.status(&item.id).is_some_and(|s| s.is_active())
        {
            b.own(
                &item.id,
                Status::Verifying,
                "controller",
                "checking the result report",
                None,
            );
            b.move_to(
                &item.id,
                Status::Blocked(BlockedReason::VerificationFailed),
                "controller",
                format!("verification failed on {worker}: {}", error.detail),
            );
        }
        if let Some(verdict) = verdict_of(&error) {
            self.judged(b, item, worker, verdict).await?;
        }
        // The same failure in the same state again: no identical attempt,
        // one investigation (`breaker.rs`).
        if let Some(trip) = self.judge_attempt(b, item, &error).await? {
            return self.trip(b, item, &error, trip).await;
        }
        self.climb(b, item, worker, error).await
    }

    /// A block or a question only the user can answer (section 7): the
    /// item's plan B runs first when it has one (6.4); otherwise the item
    /// parks in its typed state and its root's notice asks.
    pub(super) async fn park(
        &self,
        b: &mut Batch,
        item: &WorkItem,
        reason: BlockedReason,
        text: &str,
    ) -> Result<Vec<WorkItemId>, Error> {
        let mut state = self.ladder_of(item).await?;
        if reason.needs_user() && has_open_plan_b(&b.snap, &item.id) {
            b.rung(
                &item.id,
                &mut state,
                RungEvent {
                    rung: Rung::PlanB,
                    at: b.now,
                    error: None,
                    outcome: format!("{}: {text}; plan B runs before asking", reason.as_str()),
                },
            );
            return Ok(b.close(
                &item.id,
                Status::Failed,
                "controller",
                format!("{} with a plan B: the plan B runs", reason.as_str()),
            ));
        }
        b.rung(
            &item.id,
            &mut state,
            RungEvent {
                rung: Rung::Surface,
                at: b.now,
                error: None,
                outcome: format!("parked {}: {text}", reason.as_str()),
            },
        );
        let changed = b.move_to(&item.id, Status::Blocked(reason), "controller", text);
        b.notify(
            &item.id,
            Cause::Asked {
                item: item.id.clone(),
                text: format!("{} {}: {text}", label(item), reason.as_str()),
            },
        );
        Ok(changed)
    }

    // ── climb the ladder (sections 8 and 6.4) ───────────────────────────

    /// Ask the ladder for the next move on `error` and carry it out, every
    /// rung an event on the item. Returns the ids to settle.
    pub(super) async fn climb(
        &self,
        b: &mut Batch,
        item: &WorkItem,
        worker: &str,
        error: WorkError,
    ) -> Result<Vec<WorkItemId>, Error> {
        let events = self.store.work_events(&item.id).await?;
        let mut state = ladder_from(&events, item);
        let hist = history(&events);
        let mut excluded = hist.excluded.clone();
        excluded.insert(worker.to_string());

        // Recurrence counts items, not attempts: the same fingerprint on
        // the same item counts once. The cumulative guard's own stop is
        // not a recurring defect: each item spent its own budget, so it
        // goes to the owner, never to an improvement item.
        let guard = error.observed_by == CUMULATIVE_GUARD;
        let first_here = !guard
            && !state.history.iter().any(|e| {
                e.error
                    .as_ref()
                    .is_some_and(|x| x.fingerprint == error.fingerprint)
            });
        let seen = if guard {
            0
        } else {
            self.state().recurrence.count(&error.fingerprint) + u32::from(first_here)
        };
        if first_here {
            b.observe.push(error.fingerprint.clone());
        }
        let replans = match item.parent.as_deref().and_then(|p| b.snap.item(p)).cloned() {
            Some(parent) => self.ladder_of(&parent).await?.left(Rung::Replan),
            None => 0,
        };
        let has_plan_b = has_open_plan_b(&b.snap, &item.id);
        // Keep historical error/rung evidence intact; use the decoded need
        // for catalog lookup and routing, as filing and proof do.
        let gap = gap_of(&error).map(|mut gap| {
            if gap.kind == GapKind::Tool {
                gap.subject = crate::routing::tool_subject(&gap.subject).to_string();
            }
            gap
        });
        let user_gap = gap
            .as_ref()
            .is_some_and(|g| matches!(g.kind, GapKind::Credential | GapKind::Consent));
        let tool_exists = match &gap {
            Some(g) if g.kind == GapKind::Tool => {
                self.catalog.refresh();
                Some(self.catalog.tool_state(&g.subject) != ToolState::Unknown)
            }
            _ => None,
        };
        // Acquiring a registered tool cannot widen an adapter's ceiling.
        // This applies to a host worker too, not only to native coding agents.
        // Host binaries use exec and their registered BinaryAvailable probe;
        // they are not RustyKrab tool-ceiling requirements.
        if let (Some(g), Some(true)) = (&gap, tool_exists) {
            let binary = matches!(
                super::proof::registered_action(&crate::routing::CapabilityRef {
                    gap: g.kind,
                    subject: g.subject.clone(),
                }),
                Some(crate::capability_proof::RegisteredAction::BinaryAvailable { .. })
            );
            let missing = self.worker(worker).is_some_and(|w| {
                !w.capabilities()
                    .tools
                    .iter()
                    .any(|t| t == &g.subject || t == "*")
            });
            if g.kind == GapKind::Tool && !binary && missing {
                return self
                    .route_for_tool(b, item, worker, &error, &g.subject, &mut state, &excluded)
                    .await;
            }
        }
        // Failed verification and persistent non-progress need an upgrade.
        // Renaming the same local model must not spend the only switch rung.
        let floor = (error.class == ErrorClass::Verification
            || error.subclass == ErrorSubclass::Loop)
            .then(|| self.escalation_floor(worker, error.subclass == ErrorSubclass::Loop))
            .flatten()
            .into_iter()
            .chain(self.history_floor(&hist))
            .max();
        let class = self.class_of(item).await?;
        let ctx = LadderContext {
            error: &error,
            recurrence_count: seen,
            promote_threshold: self.config.promote_threshold,
            has_plan_b,
            replans_left_on_parent: replans,
            policy_stop: error.class == ErrorClass::Policy,
            only_user_can_meet: user_gap && has_plan_b,
            tool_exists,
        };
        let id = item.id.clone();
        for _ in 0..MAX_CLIMB {
            let decision = ladder::next(&state, &ctx);
            let rung = decision.rung();
            // A planning run whose ladder is spent fails quietly: a planned
            // request's plan B then runs it as one item, and a re-plan's
            // parent surfaces once, with the stalled subtree (6.1, 6.4).
            if graph::is_planning(item)
                && matches!(decision, Decision::Replan | Decision::Surface(_))
            {
                self.rung(
                    b,
                    &id,
                    &mut state,
                    rung,
                    &error,
                    "the planning run ended without an accepted graph".into(),
                );
                return Ok(b.close(
                    &id,
                    Status::Failed,
                    "controller",
                    "planning ended without an accepted graph",
                ));
            }
            match decision {
                Decision::Improve { .. } => {
                    // Release the finished run before attaching a prerequisite.
                    // Graph validation rejects self-dependencies and cycles.
                    let changed = b.move_to(
                        &id,
                        Status::Queued,
                        "controller",
                        "waiting for failure resolution",
                    );
                    // A failure in the daemon's own code is fixed in its
                    // own source, when the daemon knows where that is.
                    let source = self.source_checkout(&[]).await;
                    match self.file_internal(b, item, &error, source.as_ref()) {
                        Ok(filed) => {
                            self.rung(
                                b,
                                &id,
                                &mut state,
                                rung,
                                &error,
                                format!("{RESOLUTION_WAIT}{filed}"),
                            );
                            return Ok(changed.into_iter().chain([filed]).collect());
                        }
                        Err(why) => self.rung(
                            b,
                            &id,
                            &mut state,
                            rung,
                            &error,
                            format!("resolution item not filed: {why}"),
                        ),
                    }
                }
                Decision::SwitchWorker
                    if !self.has_alternative(item, class.as_deref(), &excluded, floor) =>
                {
                    self.rung(
                        b,
                        &id,
                        &mut state,
                        rung,
                        &error,
                        "skipped: no other worker qualifies".to_string(),
                    );
                }
                Decision::SwitchWorker => {
                    let outcome = match floor {
                        Some(tier) => format!("{SWITCHED}{worker}{ESCALATING_ABOVE}{tier}"),
                        None => format!("{SWITCHED}{worker}"),
                    };
                    self.rung(b, &id, &mut state, rung, &error, outcome);
                    return Ok(b.move_to(&id, Status::Queued, "controller", "switch worker"));
                }
                Decision::Retry => {
                    self.rung(
                        b,
                        &id,
                        &mut state,
                        rung,
                        &error,
                        format!("retry on {worker}"),
                    );
                    return Ok(b.move_to(&id, Status::Queued, "controller", "retry"));
                }
                Decision::Repair { with_diagnosis } => {
                    let outcome = if with_diagnosis {
                        "repair with the failure evidence and a diagnosis step"
                    } else {
                        "repair with the failure evidence"
                    };
                    self.rung(b, &id, &mut state, rung, &error, outcome.to_string());
                    return Ok(b.move_to(&id, Status::Queued, "controller", "repair"));
                }
                Decision::Acquire(need) | Decision::Build(need) | Decision::Request(need) => {
                    let reason = parked_reason(need.gap);
                    let mut changed = b.move_to(
                        &id,
                        Status::Blocked(reason),
                        "controller",
                        format!(
                            "waiting on a capability: {} {}",
                            need.gap.as_str(),
                            need.subject
                        ),
                    );
                    match self.file_capability(b, item, rung, &need) {
                        Ok(capability) => {
                            self.rung(
                                b,
                                &id,
                                &mut state,
                                rung,
                                &error,
                                format!("filed capability item {capability}"),
                            );
                            if reason.needs_user() {
                                let kind = QuestionKind::for_blocked(reason);
                                let text = match kind {
                                    QuestionKind::Credential => format!(
                                        "{} needs the credential `{}`",
                                        label(item),
                                        need.subject
                                    ),
                                    _ => format!(
                                        "{} needs the {} {}",
                                        label(item),
                                        need.gap.as_str(),
                                        need.subject
                                    ),
                                };
                                self.record_question(
                                    b,
                                    NewQuestion::open(&id, kind, text, "capability"),
                                )
                                .await?;
                            }
                            changed.push(capability);
                            return Ok(changed);
                        }
                        Err(why) => {
                            self.rung(
                                b,
                                &id,
                                &mut state,
                                rung,
                                &error,
                                format!("capability item not filed: {why}"),
                            );
                        }
                    }
                }
                Decision::PlanB => {
                    self.rung(
                        b,
                        &id,
                        &mut state,
                        rung,
                        &error,
                        "failed; plan B released".into(),
                    );
                    return Ok(b.close(
                        &id,
                        Status::Failed,
                        "controller",
                        "ladder spent; plan B runs",
                    ));
                }
                Decision::Replan if self.config.replan && self.has_planner() => {
                    // The item fails, the cascade holds what is behind it,
                    // and the parent re-plans (6.4, step 3): a planning
                    // item under it, briefed with this ladder.
                    self.rung(
                        b,
                        &id,
                        &mut state,
                        rung,
                        &error,
                        "failed; the parent re-plans".into(),
                    );
                    let mut changed = b.close(
                        &id,
                        Status::Failed,
                        "controller",
                        "ladder spent; the parent re-plans",
                    );
                    let parent = item.parent.as_deref().and_then(|p| b.snap.item(p)).cloned();
                    let filed = match parent {
                        Some(parent) => {
                            let why = format!(
                                "{} failed after its ladder ({}/{}).",
                                label(item),
                                error.class.as_str(),
                                error.subclass.as_str()
                            );
                            self.file_replan(b, &parent, Some(item), why, Some(&error))
                                .await
                        }
                        None => Err("no parent".to_string()),
                    };
                    match filed {
                        Ok(replan) => changed.push(replan),
                        Err(why) => {
                            tracing::warn!(item = %id, %why, "re-plan not filed; surfacing");
                            b.notify(
                                &id,
                                Cause::Asked {
                                    item: id.clone(),
                                    text: format!(
                                        "{} failed after its ladder ({}/{}). How should the \
                                         rest go on?",
                                        label(item),
                                        error.class.as_str(),
                                        error.subclass.as_str()
                                    ),
                                },
                            );
                        }
                    }
                    return Ok(changed);
                }
                Decision::Replan => {
                    // No planner: the item fails, the cascade holds what is
                    // behind it, and the parent surfaces once (6.4, step 4).
                    self.rung(
                        b,
                        &id,
                        &mut state,
                        rung,
                        &error,
                        "failed; no re-plan yet, surfaced at the parent".into(),
                    );
                    let changed = b.close(
                        &id,
                        Status::Failed,
                        "controller",
                        "ladder spent; surfaced at the parent",
                    );
                    b.notify(
                        &id,
                        Cause::Asked {
                            item: id.clone(),
                            text: format!(
                                "{} failed after its ladder ({}/{}). How should the rest go on?",
                                label(item),
                                error.class.as_str(),
                                error.subclass.as_str()
                            ),
                        },
                    );
                    return Ok(changed);
                }
                Decision::Surface(surfacing) => {
                    let reason = surface_reason(&error, surfacing.reason);
                    self.rung(
                        b,
                        &id,
                        &mut state,
                        Rung::Surface,
                        &error,
                        surfacing.ask.clone(),
                    );
                    let changed = b.move_to(
                        &id,
                        Status::Blocked(reason),
                        "controller",
                        surfacing.ask.clone(),
                    );
                    // Surfacing is a question: the answer resumes the item
                    // with the user's guidance in its brief (section 7).
                    self.record_question(
                        b,
                        NewQuestion::open(
                            &id,
                            QuestionKind::for_blocked(reason),
                            surfacing.ask,
                            "surfaced",
                        ),
                    )
                    .await?;
                    return Ok(changed);
                }
                Decision::Park(reason) => {
                    self.rung(
                        b,
                        &id,
                        &mut state,
                        Rung::Surface,
                        &error,
                        format!("parked: {}", reason.as_str()),
                    );
                    let changed = b.move_to(
                        &id,
                        Status::Blocked(reason),
                        "controller",
                        error.detail.clone(),
                    );
                    self.record_question(
                        b,
                        NewQuestion::open(
                            &id,
                            QuestionKind::for_blocked(reason),
                            format!("{} {}: {}", label(item), reason.as_str(), error.detail),
                            "only_the_user",
                        ),
                    )
                    .await?;
                    return Ok(changed);
                }
            }
        }
        // The climb did not settle within its bound: surface rather than loop.
        let reason = surface_reason(&error, SurfaceReason::LadderSpent);
        self.rung(
            b,
            &id,
            &mut state,
            Rung::Surface,
            &error,
            "the ladder did not settle".into(),
        );
        let changed = b.move_to(
            &id,
            Status::Blocked(reason),
            "controller",
            "the ladder did not settle",
        );
        b.notify(
            &id,
            Cause::Asked {
                item: id.clone(),
                text: format!("{} could not be resolved: {}", label(item), error.detail),
            },
        );
        Ok(changed)
    }

    fn rung(
        &self,
        b: &mut Batch,
        item: &str,
        state: &mut LadderState,
        rung: Rung,
        error: &WorkError,
        outcome: String,
    ) {
        b.rung(
            item,
            state,
            RungEvent {
                rung,
                at: b.now,
                error: Some(error.clone()),
                outcome,
            },
        );
    }

    /// Route `item`, which `worker` could not run for
    /// want of the RustyKrab tool `tool`, to a worker whose tool ceiling has
    /// it: a worker switch whose outcome names the tool ([`ROUTED_FOR`]),
    /// so the next lease requires it. No capability item is filed. When no
    /// registered worker could take it with the tool, the item surfaces
    /// once with a question instead.
    #[allow(clippy::too_many_arguments)]
    async fn route_for_tool(
        &self,
        b: &mut Batch,
        item: &WorkItem,
        worker: &str,
        error: &WorkError,
        tool: &str,
        state: &mut LadderState,
        excluded: &HashSet<String>,
    ) -> Result<Vec<WorkItemId>, Error> {
        let has_tool =
            |w: &dyn Worker| w.capabilities().tools.iter().any(|t| t == tool || t == "*");
        let mut effective = item.clone();
        if !effective.required_tools.iter().any(|t| t == tool) {
            effective.required_tools.push(tool.to_string());
        }
        let routable = self.registry.workers().iter().any(|w| {
            w.name() != worker
                && !excluded.contains(w.name())
                && covers(w.as_ref(), &effective)
                && has_tool(w.as_ref())
        });
        let id = item.id.clone();
        if routable {
            self.rung(
                b,
                &id,
                state,
                Rung::SwitchWorker,
                error,
                format!("{SWITCHED}{worker}{ROUTED_FOR}`{tool}`"),
            );
            return Ok(b.move_to(
                &id,
                Status::Queued,
                "controller",
                format!("routed: {worker} does not offer the RustyKrab tool `{tool}`"),
            ));
        }
        let ask = format!(
            "{} needs the RustyKrab tool `{tool}`, which {worker} does not offer, \
             and no other registered worker covers the item with it in its tool ceiling. \
             Add a worker that has it, or change what the item needs.",
            label(item)
        );
        self.rung(b, &id, state, Rung::Surface, error, ask.clone());
        let reason = BlockedReason::NeedsDecision;
        let changed = b.move_to(&id, Status::Blocked(reason), "controller", ask.clone());
        self.record_question(
            b,
            NewQuestion::open(&id, QuestionKind::for_blocked(reason), ask, "no_route"),
        )
        .await?;
        Ok(changed)
    }

    fn escalation_floor(&self, worker: &str, skip_same_model: bool) -> Option<u32> {
        let failed = self.worker(worker)?;
        let models = failed.capabilities().models;
        self.registry
            .workers()
            .iter()
            .filter(|w| {
                w.name() == worker
                    || (skip_same_model
                        && w.kind() == failed.kind()
                        && w.capabilities().models.iter().any(|m| models.contains(m)))
            })
            .map(|w| self.routing.cost_tier(w.as_ref()))
            .max()
    }

    /// Owner-authorized resumption does not erase a surfaced loop. Keep its
    /// routing consequence separately from the finite, already-spent ladder.
    /// The same matcher is used for dispatch and demand/availability reads.
    fn history_floor(&self, history: &super::load::History) -> Option<u32> {
        history
            .floor
            .into_iter()
            .chain(
                history
                    .failed
                    .iter()
                    .filter(|_| !history.looped.is_empty())
                    .filter_map(|worker| self.escalation_floor(worker, true)),
            )
            .max()
    }

    /// Whether a healthy worker other than `excluded`, and above `floor`'s
    /// cost tier when one is set, could take `item`.
    pub(super) fn has_alternative(
        &self,
        item: &WorkItem,
        _class: Option<&str>,
        excluded: &HashSet<String>,
        floor: Option<u32>,
    ) -> bool {
        self.registry.workers().iter().any(|w| {
            !excluded.contains(w.name())
                && self.dispatch_available(w.as_ref())
                && covers(w.as_ref(), item)
                && floor.is_none_or(|f| self.routing.cost_tier(w.as_ref()) > f)
        })
    }

    // ── 3. select, match, lease and run ─────────────────────────────────

    /// How many items a worker may run at once: one per local worker under
    /// the 12.1 rule, else what it advertises.
    fn capacity(&self, worker: &dyn Worker) -> usize {
        if self.config.serialise_local && worker.kind() == WorkerKind::Local {
            1
        } else {
            worker.concurrency().max(1)
        }
    }

    async fn select_and_lease(
        &self,
        report: &mut TickReport,
        upstream: &UpstreamBases,
    ) -> Result<(), Error> {
        let snap = self.load().await?;
        let list = graph::priority_list(&snap, self.clock.now());
        let ready: Vec<WorkItem> = list
            .entries
            .iter()
            .filter_map(|entry| snap.item(&entry.item))
            .filter(|item| item.status == Status::Ready)
            .cloned()
            .collect();
        // The single-writer rule, over every active item whatever its tree.
        let mut busy: Vec<(Vec<String>, Option<String>)> = snap
            .items()
            .iter()
            .filter(|i| i.status.is_active() && !snap.has_children(&i.id))
            .map(|i| {
                let isolated = self
                    .state()
                    .runs
                    .get(&i.id)
                    .and_then(|r| r.isolated_repo.clone());
                (i.writable_resources.clone(), isolated)
            })
            .collect();
        let (mut load, mut occupied) = self.load_by_worker();
        for item in ready {
            // A cancel in flight stopped this item's run, or is about to
            // close it: never lease it again meanwhile.
            if self.state().cancelling.contains(&item.id) {
                continue;
            }
            // A newly filed repository not observed during preparation waits
            // for the next pass. Never perform remote I/O under the command lock.
            if self.config.worktree_root.is_some()
                && Workspace::repo_of(&item.writable_resources)
                    .is_some_and(|repo| !upstream.contains_key(&repo))
            {
                continue;
            }
            if !item
                .preconditions
                .iter()
                .all(|p| self.catalog.precondition_holds(p))
            {
                continue;
            }
            let budget = item.budget.without_execution_limits();
            let events = self.store.work_events(&item.id).await?;
            let hist = self.activatable(history(&events));
            let mode = match item.kind {
                WorkKind::Capability => self.capability_mode(&item.id).await?,
                _ => None,
            };
            // One building run at a time beside a local model: a build
            // waits for the one in progress, whichever worker would take it.
            if self.waits_for_build(&item, &occupied) {
                continue;
            }
            let Some(worker) = self.pick(&item, &hist, &load, &occupied, &busy) else {
                // No eligible/free resource: keep the ready item queued.
                // No attempt has started, so spend no failure/retry budget.
                continue;
            };
            let (inputs, more) = self.build_inputs(&snap, &item).await?;
            let mut prior = self.store.work_evidence_list(&item.id).await?;
            if hist.repair.is_none() {
                // A plain retry is not told of the failure, but what the
                // earlier run found and changed is still handed over.
                prior.retain(|e| crate::previous_run::EVIDENCE.contains(&e.kind.as_str()));
            }
            let mut brief = brief_for(&item, inputs.clone(), more, prior, &hist, budget);
            // Answers resume the item, not the conversation (section 7):
            // the next run's brief carries them as decisions.
            let root = snap
                .ancestors(&item.id)
                .last()
                .cloned()
                .unwrap_or_else(|| item.id.clone());
            brief
                .decisions_made
                .extend(self.answers_for(&item, &root).await?);
            brief.discussion = self.discussion_for(&item.id).await?;
            let run_id = match self.continued_conversation(&item.id).await {
                Some(conversation) => conversation,
                None => uuid::Uuid::new_v4().to_string(),
            };
            brief.run = Some(run_id.clone());
            brief.project_context = match self.project_context(&snap, &item).await {
                Ok(context) => context,
                Err(why) => {
                    report.transitions += self.hold_context(&item, why.to_string()).await?;
                    continue;
                }
            };
            brief.workspace = match self
                .plan_workspace_at(
                    &item,
                    &run_id,
                    brief.project_context.as_mut(),
                    Some(upstream),
                )
                .await
            {
                Ok(workspace) => workspace,
                Err(why) => {
                    report.transitions += self.hold_workspace(&item, why).await?;
                    continue;
                }
            };
            brief.constraints = match self.merge_execution_constraints(&snap, &item).await {
                Ok(constraints) => constraints,
                Err(why) => {
                    report.transitions += self.hold_context(&item, why.to_string()).await?;
                    continue;
                }
            };
            if let Some(context) = &brief.project_context {
                if let Err(why) = Self::check_execution_context(context) {
                    report.transitions += self.hold_context(&item, why.to_string()).await?;
                    continue;
                }
            }
            brief.capability = mode;
            // What this attempt runs with, right after its run row (same
            // stamp, written after it): what the breaker compares failed
            // attempts by.
            let mut attempt = self
                .attempt_state(&snap, &item, &brief, worker.as_ref(), &events)
                .await?;
            let leased_at = Utc::now();
            attempt.at = leased_at;
            let mut lease_evidence = vec![
                rustykrab_core::work::Evidence {
                    item: item.id.clone(),
                    kind: RUN.into(),
                    reference: run_id.clone(),
                    hash: None,
                    verified_by: None,
                    at: leased_at,
                },
                attempt,
                // Which build of the daemon ran it: a fix only takes effect
                // once it is built and deployed, and a later investigation
                // has to tell a recurrence on an older build from a failed
                // fix.
                self.build_evidence(&item.id, &run_id),
            ];
            // A fix item is given what is on record about its failure.
            if let Some((kit, bundle)) = self.investigation_kit(&item, &run_id).await {
                brief.investigation = Some(kit);
                lease_evidence.push(bundle);
            }
            if !brief.discussion.is_empty() {
                lease_evidence.push(rustykrab_core::work::Evidence {
                    item: item.id.clone(),
                    kind: "work_discussion".into(),
                    reference: serde_json::to_string(&brief.discussion)
                        .map_err(|e| Error::Internal(e.to_string()))?,
                    hash: None,
                    verified_by: Some("controller".into()),
                    at: Utc::now(),
                });
            }
            // The item's first lease on a project revision (since this
            // controller started) records the complete context; a repeat
            // records its execution slice, the part the run's prompt shows.
            // An item leased dozens of times on one revision otherwise
            // stored the whole project history each time.
            let full_context = brief
                .project_context
                .as_ref()
                .map(|context| (item.id.clone(), context.snapshot.revision.id.to_string()));
            if let Some(context) = &brief.project_context {
                let first = full_context
                    .as_ref()
                    .is_some_and(|key| !self.recorded_full_contexts().contains(key));
                lease_evidence.push(if first {
                    Self::context_evidence(&item.id, context)?
                } else {
                    Self::context_evidence(&item.id, &context.execution_slice())?
                });
            }
            if let Some(ws) = &brief.workspace {
                lease_evidence.push(rustykrab_core::work::Evidence {
                    item: item.id.clone(),
                    kind: WORKSPACE_EVIDENCE.into(),
                    reference: serde_json::to_string(ws)
                        .map_err(|e| Error::Internal(e.to_string()))?,
                    hash: Some(ws.base.clone()),
                    verified_by: None,
                    at: Utc::now(),
                });
            }
            let merge_progress = self
                .merge_progress_for(&item, brief.workspace.as_ref())
                .await?;
            if let Err(e) = self
                .store
                .work_lease_acquire_recorded(
                    &item.id,
                    worker.name(),
                    self.config.lease_ttl_seconds,
                    inputs,
                    lease_evidence,
                )
                .await
            {
                tracing::warn!(item = %item.id, error = %e, "lease refused");
                continue;
            }
            if let Some(key) = full_context {
                self.recorded_full_contexts().insert(key);
            }
            let name = worker.name().to_string();
            let mut run = self.spawn_run(worker.clone(), brief);
            run.merge_progress = merge_progress;
            run.ancestors = snap.ancestors(&item.id);
            let isolated_repo = run.isolated_repo.clone();
            occupied.build |= run.builds;
            self.state().runs.insert(item.id.clone(), run);
            let mut spec = TransitionSpec::new(&item.id, Status::Running, format!("worker:{name}"));
            spec.expected_from = Some(Status::Leased);
            spec.reason = Some("run started".to_string());
            match self.store.work_apply(vec![WorkOp::Transition(spec)]).await {
                Ok(_) => report.transitions += 2,
                Err(e) => {
                    report.transitions += 1;
                    tracing::warn!(item = %item.id, error = %e, "running not recorded");
                }
            }
            busy.push((item.writable_resources.clone(), isolated_repo));
            *load.entry(name).or_default() += 1;
            // A second ready item in this pass must not be leased into the
            // slot or model this run now holds.
            self.occupy(worker.as_ref(), &mut occupied);
            report.leased.push(item.id);
        }
        Ok(())
    }

    /// Start from fresh upstream plus explicit execution dependencies, never
    /// every completed branch in a project. A fix item is pinned by [`Self::fix_base`]: in the
    /// daemon's own source to the running build's commit, elsewhere to the
    /// commit the failing run started from, and to HEAD only when neither
    /// is on record.
    #[cfg(test)]
    pub(super) async fn plan_workspace(
        &self,
        item: &WorkItem,
        run: &str,
        context: Option<&mut crate::handoff::ProjectContext>,
    ) -> Result<Option<Workspace>, workspace::ContinuationError> {
        self.plan_workspace_at(item, run, context, None).await
    }

    pub(super) async fn plan_workspace_at(
        &self,
        item: &WorkItem,
        run: &str,
        context: Option<&mut crate::handoff::ProjectContext>,
        upstream: Option<&UpstreamBases>,
    ) -> Result<Option<Workspace>, workspace::ContinuationError> {
        let Some(root) = self.config.worktree_root.clone() else {
            return Ok(None);
        };
        let Some(repo) = Workspace::repo_of(&item.writable_resources) else {
            return Ok(None);
        };
        if let Some(recovery) = self.merge_recovery(item).await.map_err(|e| e.to_string())? {
            if let Some(context) = context {
                // Include the goals/constraints and saved owner answers of
                // actual waiters in the repair's execution view. References
                // added by the controller are context, never scheduling edges
                // back onto the blocked original (which would deadlock it).
                context.execution_items.extend(
                    item.artifact_refs
                        .iter()
                        .filter(|a| a.kind == "item")
                        .map(|a| a.value.clone()),
                );
                context.execution_items.sort();
                context.execution_items.dedup();
            }
            return Ok(Some(Workspace::plan(
                &root,
                &repo,
                &recovery.conflict.left,
                &item.id,
                run,
            )));
        }
        // A fix item reads the code the failure ran on: the running build in
        // the daemon's own source, else the commit the failing run started
        // from, not wherever the repository has moved to since.
        if let Some(base) = self.fix_base(item, &repo).await {
            return Ok(Some(Workspace::plan(&root, &repo, &base, &item.id, run)));
        }
        let mut commits: Vec<(String, String)> = context
            .as_ref()
            .into_iter()
            .flat_map(|ctx| &ctx.work)
            .filter(|w| w.status == Status::Done && w.repository.as_deref() == repo.to_str())
            .filter(|w| {
                context
                    .as_ref()
                    .is_some_and(|ctx| ctx.execution_items.contains(&w.item))
            })
            .flat_map(|w| {
                w.evidence
                    .iter()
                    .filter(|e| e.kind == "commit")
                    .map(|e| (w.item.clone(), e.value.clone()))
            })
            .collect();
        // A completed, host-verified repair can be reused for its exact parents.
        // It is not a license to integrate unrelated project branches. The
        // ancestry check below requires both parents in the requested history.
        let mut resolutions = Vec::new();
        if let Some(ctx) = context.as_ref().filter(|_| !commits.is_empty()) {
            for row in self
                .store
                .work_evidence_of_kind(super::merge_recovery::MERGE_RECOVERY)
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .filter(|e| e.verified_by.as_deref() == Some("controller"))
            {
                let recovery: super::merge_recovery::Recovery =
                    serde_json::from_str(&row.reference).map_err(|e| e.to_string())?;
                if recovery.project != ctx.snapshot.project.id.to_string()
                    || recovery.conflict.repository != repo
                {
                    continue;
                }
                if let Some(work) = ctx.work.iter().find(|w| {
                    w.item == recovery.repair
                        && w.status == Status::Done
                        && w.repository.as_deref() == repo.to_str()
                }) {
                    for ev in work.evidence.iter().filter(|e| e.kind == "commit") {
                        resolutions.push((
                            work.item.clone(),
                            ev.value.clone(),
                            recovery.conflict.left.clone(),
                            recovery.conflict.right.clone(),
                        ));
                    }
                }
            }
        }
        let head = match upstream {
            Some(upstream) => upstream
                .get(&repo)
                .ok_or_else(|| "repository was not prepared in this pass".to_owned())?
                .clone()?,
            None => workspace::fresh_base(&repo).await?,
        };
        let at = repo.clone();
        let (base, commits) = tokio::task::spawn_blocking(move || {
            loop {
                let before = commits.len();
                for (id, commit, left, right) in &resolutions {
                    if commits.iter().any(|(_, c)| c == commit) {
                        continue;
                    }
                    let mut covered = true;
                    for parent in [left, right] {
                        let mut found = false;
                        for candidate in
                            std::iter::once(&head).chain(commits.iter().map(|(_, c)| c))
                        {
                            found |= workspace::is_ancestor(&at, parent, candidate)?;
                        }
                        // Recheck retained evidence against actual Git ancestry.
                        covered &= found && workspace::is_ancestor(&at, parent, commit)?;
                    }
                    if covered {
                        commits.push((id.clone(), commit.clone()));
                    }
                }
                if commits.len() == before {
                    break;
                }
            }
            let candidates: Vec<_> = commits.iter().map(|(_, c)| c.clone()).collect();
            let base = workspace::continuation_base_checked(&at, &head, &candidates)?;
            Ok::<_, workspace::ContinuationError>((base, commits))
        })
        .await
        .map_err(|e| e.to_string())??;
        if let Some(context) = context {
            context.execution_items.extend(
                commits
                    .iter()
                    .filter(|(_, commit)| commit == &base)
                    .map(|(item, _)| item.clone()),
            );
            context.execution_items.sort();
            context.execution_items.dedup();
            context.base_sources = commits.into_iter().map(|(item, _)| item).collect();
        }
        Ok(Some(Workspace::plan(&root, &repo, &base, &item.id, run)))
    }

    /// Live runs and capability probes per worker, and what they occupy:
    /// the models serialised local runs and probes hold, and every
    /// exclusive resource slot ([`Worker::resource_slot`]) any of them
    /// waits on.
    pub(super) fn load_by_worker(&self) -> (HashMap<String, usize>, Occupied) {
        let state = self.state();
        let mut load: HashMap<String, usize> = HashMap::new();
        let mut occupied = Occupied::default();
        let busy = state
            .runs
            .values()
            .map(|run| (&run.worker, 1))
            .chain(state.probing.iter().map(|(w, n)| (w, *n)));
        for (worker, n) in busy {
            *load.entry(worker.clone()).or_default() += n;
            if let Some(w) = self.worker(worker) {
                self.occupy(w.as_ref(), &mut occupied);
            }
        }
        occupied.build = state.runs.values().any(|run| run.builds);
        (load, occupied)
    }

    /// Whether `item` waits for the machine's build slot
    /// ([`ControllerConfig::serialise_builds`]): its run would build (it
    /// would get a writable repository workspace, the condition under
    /// which [`Self::plan_workspace_at`] plans one, and it is not a
    /// read-only review), whatever its kind, and another building run holds
    /// the slot. It stays `ready`, as an item waits for a busy worker: no
    /// attempt starts, so nothing is spent, stalled or failed.
    pub(super) fn waits_for_build(&self, item: &WorkItem, occupied: &Occupied) -> bool {
        self.config.serialise_builds
            && occupied.build
            && self.config.worktree_root.is_some()
            && Workspace::repo_of(&item.writable_resources).is_some()
            && !read_only_review(item)
    }

    /// Record what a run or probe on `worker` holds: its resource slot,
    /// and for a serialised local worker its models (12.1).
    pub(super) fn occupy(&self, worker: &dyn Worker, occupied: &mut Occupied) {
        if let Some(slot) = worker.resource_slot() {
            occupied.slots.insert(slot);
        }
        if self.config.serialise_local && worker.kind() == WorkerKind::Local {
            occupied.models.extend(worker.capabilities().models);
        }
    }

    /// Whether something `worker` needs is held: its resource slot by
    /// another run or probe, or for a serialised local worker its model,
    /// by a run or by work outside the controller.
    fn is_occupied(&self, worker: &dyn Worker, occupied: &Occupied) -> bool {
        worker
            .resource_slot()
            .is_some_and(|slot| occupied.slots.contains(&slot))
            || self.config.serialise_local
                && worker.kind() == WorkerKind::Local
                && worker
                    .capabilities()
                    .models
                    .iter()
                    .any(|model| occupied.models.contains(model) || self.activity.busy(model))
    }

    /// Whether `worker` could take one more run or probe now: under its
    /// capacity, its resource slot free, and for a serialised local worker
    /// its model free (12.1).
    pub(super) fn has_free_slot(&self, worker: &dyn Worker) -> bool {
        let (load, occupied) = self.load_by_worker();
        load.get(worker.name()).copied().unwrap_or(0) < self.capacity(worker)
            && !self.is_occupied(worker, &occupied)
    }

    /// Pick the cheapest compatible resource with available capacity. A
    /// verified execution failure may impose a tier floor, and an item
    /// routed for a tool needs a worker with that tool in its ceiling; task
    /// labels and historical class records never constrain eligibility.
    pub(super) fn pick(
        &self,
        item: &WorkItem,
        hist: &super::load::History,
        load: &HashMap<String, usize>,
        occupied: &Occupied,
        busy: &[(Vec<String>, Option<String>)],
    ) -> Option<Arc<dyn Worker>> {
        // The worker's accepts/coverage sees precisely the tool requirements
        // that brief_for will send, including recovery activations.
        let mut effective = item.clone();
        effective.required_tools = super::brief::effective_requirements(item, hist).required_tools;
        let item = &effective;
        let (excluded, floor) = (&hist.excluded, self.history_floor(hist));
        let workers = self.registry.workers();
        workers
            .iter()
            .enumerate()
            .filter(|(_, w)| {
                self.dispatch_available(w.as_ref())
                    && !excluded.contains(w.name())
                    && covers(w.as_ref(), item)
                    && hist
                        .requires
                        .iter()
                        .all(|t| w.capabilities().tools.iter().any(|x| x == t || x == "*"))
                    && !busy.iter().any(|(resources, isolated)| {
                        let own = (self.config.worktree_root.is_some() && w.isolates_worktree())
                            .then(|| {
                                item.writable_resources
                                    .iter()
                                    .find(|r| r.starts_with(crate::workspace::REPO_PREFIX))
                            })
                            .flatten();
                        item.writable_resources.iter().any(|r| {
                            resources.contains(r)
                                && !(own == Some(r) && isolated.as_ref() == Some(r))
                        })
                    })
                    && floor.is_none_or(|f| self.routing.cost_tier(w.as_ref()) > f)
                    && load.get(w.name()).copied().unwrap_or(0) < self.capacity(w.as_ref())
                    && !self.is_occupied(w.as_ref(), occupied)
            })
            .map(|(i, w)| (self.routing.cost_tier(w.as_ref()), i, w))
            .min_by_key(|(tier, index, _)| (*tier, *index))
            .map(|(_, _, w)| Arc::clone(w))
    }

    // ── 4. aging ────────────────────────────────────────────────────────

    /// Compact what 4.6 lets age: at idle, when nothing runs, and otherwise
    /// at least every `aging_max_gap`, so steady load cannot starve it.
    async fn age(&self, now: DateTime<Utc>, report: &mut TickReport) -> Result<(), Error> {
        {
            let mut state = self.state();
            let idle = state.runs.is_empty();
            let overdue = state
                .last_aged
                .is_none_or(|at| now - at >= self.config.aging_max_gap);
            if !idle && !overdue {
                return Ok(());
            }
            state.last_aged = Some(now);
        }
        let snap = self.load().await?;
        let ids = graph::aging_candidates(&snap, now, &self.config.aging);
        if ids.is_empty() {
            return Ok(());
        }
        self.store.work_archive_compact(&ids, now).await?;
        report.archived.extend(ids);
        Ok(())
    }
}

/// What live runs and probes hold that another worker may also need
/// ([`Controller::load_by_worker`]): the models serialised local workers
/// advertise (12.1), and the keys of the exclusive resource slots their
/// executors wait on ([`Worker::resource_slot`]). Model labels alone miss
/// two workers that name one model differently but share its slot.
#[derive(Debug, Clone, Default)]
pub(super) struct Occupied {
    pub(super) models: HashSet<String>,
    pub(super) slots: HashSet<String>,
    /// A live run builds ([`Controller::waits_for_build`]).
    pub(super) build: bool,
}

/// Whether a run on `brief` builds: it has a repository workspace (a
/// worktree, and with it a build directory of its worker's) and is not a
/// read-only review, which the adapters give no build directory and a
/// read-only sandbox. The item's kind does not decide it: items filed
/// through the API or chat are stored as `task` whatever their draft said
/// (`WorkItemDraft::kind`), and on 12 November 2026 two such items built
/// side by side beside a resident model although builds were serialised.
fn builds(brief: &Brief) -> bool {
    brief.workspace.is_some()
        && !brief
            .artifact_refs
            .iter()
            .any(|r| r.kind == rustykrab_core::dream_review::REVIEW_ONLY && r.value == "true")
}

impl Controller {
    /// Start `worker` on `brief` under tokio, with the run binding the work
    /// tools read their provenance from, and the run's heartbeat task
    /// (`liveness.rs`), which renews its lease from the worker's activity
    /// without waiting for a tick.
    pub(super) fn spawn_run(&self, worker: Arc<dyn Worker>, brief: Brief) -> Run {
        let item = brief.item.clone();
        let mut run = spawn(worker.clone(), brief, self.clock.now());
        run._heartbeat = super::liveness::Heartbeat {
            item,
            run_id: run.run_id.clone(),
            worker,
            store: self.store.clone(),
            clock: self.clock.clone(),
            liveness: run.liveness.clone(),
            every: super::liveness::heartbeat_interval(self.config.lease_ttl_seconds),
            run: run.handle.abort_handle(),
        }
        .spawn();
        run
    }
}

/// Start `worker` on `brief` under tokio, with the run binding the work
/// tools read their provenance from. Its heartbeat is
/// [`Controller::spawn_run`]'s to start. The worker gets the brief with the
/// secrets earlier runs wrote down taken out (`outgoing.rs`).
fn spawn(worker: Arc<dyn Worker>, brief: Brief, since: DateTime<Utc>) -> Run {
    let name = worker.name().to_string();
    let run_id = brief.run.clone().unwrap_or_default();
    let builds = builds(&brief);
    let isolated_repo = if worker.isolates_worktree() {
        brief
            .workspace
            .as_ref()
            .map(|ws| format!("{}{}", crate::workspace::REPO_PREFIX, ws.repo.display()))
    } else {
        None
    };
    let binding = WorkRunContext {
        item: brief.item.clone(),
        actor: format!("worker:{name}"),
    };
    let handle = tokio::spawn(WORK_RUN_CONTEXT.scope(binding, async move {
        // In the run's own task, so a long project history costs the tick
        // nothing. A panic here ends the run before its worker sees a word.
        let clean = || super::outgoing::without_secrets(brief);
        let brief = match tokio::runtime::Handle::current().runtime_flavor() {
            tokio::runtime::RuntimeFlavor::CurrentThread => clean(),
            _ => tokio::task::block_in_place(clean),
        };
        worker.run(brief).await
    }));
    Run {
        worker: name,
        isolated_repo,
        builds,
        run_id,
        started: std::time::Instant::now(),
        handle,
        since,
        reported: false,
        liveness: Default::default(),
        _heartbeat: super::liveness::HeartbeatGuard::none(),
        merge_progress: None,
        ancestors: Vec::new(),
    }
}
