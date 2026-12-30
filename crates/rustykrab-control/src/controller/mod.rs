//! The controller loop (plan section 6): a deterministic loop in code, never
//! a model, that schedules the work-item graph, runs leased items on
//! workers, verifies what they report, climbs the ladder on every failure
//! and writes one notice per parent into the outbox.
//!
//! One [`ControlHandle::tick`] is, in order:
//!
//! 1. **Sweep** (6.7, every tick; `sweep` in `tick.rs`), one store
//!    transaction: stored holds and, on the first tick, roll-ups that
//!    disagree with what the edges derive are corrected with `resume`
//!    events and an `internal` item (section 9); expiries apply with their
//!    cascade; on the first tick a leaf whose worker still holds its run (a
//!    peer's task, `reattach.rs`) is re-attached and keeps its lease;
//!    leases past their TTL either stall (a live run: the ladder climbs) or
//!    return to `ready` (no run: a restart); on the first tick every other
//!    active leaf this process is not running returns to `ready`;
//!    items parked on a capability item that is now `done` are released
//!    (for a need with a registered probe, only once it has `Proof` for the
//!    item's current repair generation: `proof.rs`); then readiness (time
//!    triggers), roll-ups and parent verification are settled.
//! 2. **Reconcile** (step 5 and section 5): each finished run is verified
//!    (repository-scoped work and Git claims against git), its evidence attached and its typed
//!    transition, cascade, `discovered` filings and ladder rungs written in
//!    one transaction; the producing worker's routing record is written
//!    after it. A capability item for a need with a registered probe is
//!    `done` only when the worker that failed the item waiting on it
//!    performs the operation and the host observes it work (`proof.rs`);
//!    its done claim waits for that worker's free slot, as a lease would. A run the host ended on its way down
//!    ([`crate::worker::RunFailure::Interrupted`]) is no failure: its item
//!    returns to `ready` with a `resume` event and its lease released, no
//!    rung climbed and no repair counted.
//! 3. **Select, match, lease and run** (steps 1 to 4), skipped while the
//!    controller is draining ([`ControlHandle::set_draining`]): ready leaves by
//!    distinct transitive waiter count, then inherited explicit urgency and
//!    age, the single-writer rule over every active item, the
//!    local-model rule of 12.1 (one run per local model, and none while
//!    [`ModelActivity`] says an interactive turn holds it), the cheapest
//!    available compatible resource by cost, without category gates; the
//!    lease carries the fan-in inputs of 4.3 and 6.3 and, for a repository-scoped
//!    item, its workspace, and the run is spawned under tokio. Legacy budget
//!    holds retire without clearing independent permission holds (`spend.rs`).
//!    Each lease records the attempt's
//!    state, and a failure judged later is compared with the item's last
//!    ones by the repeated-outcome breaker (`breaker.rs`). A run that ends
//!    or is stopped has its spend recorded (`spend.rs`).
//! 4. **Aging** (4.6), when nothing is running.
//!
//! Every transaction that closes a root, expires an item or surfaces a
//! question also writes that root's outbox notice (6.6), at most one per
//! root per tick: a later reconcile for a root already noticed this tick
//! waits for the next tick instead of writing a second notice.
//!
//! Layout: `batch.rs` builds one transaction over a working snapshot;
//! `load.rs` reads the store back (the snapshot, rung histories, a
//! firing's conversation); `spend.rs` records usage and retires obsolete
//! execution-budget holds without inventing owner decisions;
//! `breaker.rs` is the repeated-outcome circuit breaker; `proof.rs` asks the
//! failing worker to probe a capability's operation and gates its `done` and
//! the revival behind it on the proof; `reattach.rs` keeps a run that
//! outlived a restart (a peer's task) on its lease;
//! `brief.rs` builds a run's inputs and brief; `filing.rs` is every filing
//! path and the user's approve, reject and cancel; `tick.rs` is the loop;
//! `notice.rs` renders the 6.6 message.

mod batch;
mod breaker;
mod brief;
mod commit;
mod credentials;
mod discussion;
mod dispatchability;
mod execution_progress;
mod filing;
mod investigation;
mod liveness;
mod load;
mod merge_recovery;
mod notice;
mod outgoing;
mod planning;
mod preferences;
mod priority;
mod project_context;
mod proof;
mod questions;
mod queue_waits;
mod reattach;
mod review;
mod spend;
mod tick;

pub use credentials::{credential_key, stored_under, CredentialLinks, StoredCredentials};
pub use planning::stalled_parents;

#[cfg(test)]
mod tests;

/// The evidence kind a verified result's full summary is kept under: what
/// a host delivering the result (a scheduled job's firing) reads back.
pub use brief::SUMMARY as SUMMARY_EVIDENCE;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use rustykrab_core::work::{
    Budget, GraphCaps, PlanOutcome, Precondition, ResultReport, WorkItem, WorkItemDraft,
    WorkItemId, WorkKind, WorkPlan, WorkerKind,
};
use rustykrab_core::Error;
use rustykrab_store::{JudgmentRow, Spend, Store};
use rustykrab_tools::work_backend::{
    AskOutcome, AskRequest, CapabilityAsk, Principal, Provenance, StatusQuery, ToolState,
    WorkBackend, WorkStatusView,
};
use tokio::task::JoinHandle;

use crate::errors::{LearnedRule, Recurrence, DEFAULT_PROMOTE_THRESHOLD};
use crate::graph::{ApprovalPolicy, FilingSource, SplitMode};
use crate::handle::{
    AnswerReply, ControlHandle, GraphView, JudgmentView, LockState, LoopStatus, TickReport,
};
use crate::lock::{LoopLock, LOCK_FILE};
use crate::questions::Judgment;
use crate::registry::WorkerRegistry;
use crate::routing::Judged;
use crate::worker::Worker;

// ── injected seams ───────────────────────────────────────────────────────

/// Where the controller reads the time. Every decision that depends on
/// time (triggers, expiry, lease TTLs, aging) reads it here, so tests move
/// time by hand. The store stamps its own rows with the wall clock.
pub trait Clock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

/// The wall clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// A clock that moves only when told to.
#[derive(Debug)]
pub struct ManualClock {
    at: Mutex<DateTime<Utc>>,
}

impl ManualClock {
    pub fn new(at: DateTime<Utc>) -> ManualClock {
        ManualClock { at: Mutex::new(at) }
    }

    pub fn set(&self, at: DateTime<Utc>) {
        *self.at.lock().unwrap_or_else(|e| e.into_inner()) = at;
    }

    pub fn advance(&self, by: TimeDelta) {
        let mut at = self.at.lock().unwrap_or_else(|e| e.into_inner());
        *at += by;
    }
}

impl Clock for ManualClock {
    fn now(&self) -> DateTime<Utc> {
        *self.at.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The host's registry and configuration, by name only: which tools exist,
/// which MCP servers and credentials are configured, and the host checks
/// behind lease-time preconditions. The composition root implements it over
/// the tool registry; [`StaticCatalog`] is a fixed table.
pub trait ToolCatalog: Send + Sync {
    fn tool_state(&self, name: &str) -> ToolState;

    fn mcp_server_configured(&self, name: &str) -> bool;

    /// Whether a credential is stored, which fires `on_credential` triggers.
    fn credential_available(&self, _name: &str) -> bool {
        false
    }

    /// A lease-time precondition (plan section 4). An item whose
    /// precondition does not hold stays `ready` and is re-checked on the
    /// next tick.
    fn precondition_holds(&self, _check: &Precondition) -> bool {
        true
    }

    /// Look again for what appeared since the catalog was built: a skill a
    /// capability build wrote at run time (section 8, rung 2b). The
    /// controller calls it before it decides a tool is missing and before
    /// it verifies a build.
    fn refresh(&self) {}
}

/// A fixed [`ToolCatalog`]: what is not listed is unknown or unconfigured.
#[derive(Debug, Clone, Default)]
pub struct StaticCatalog {
    pub tools: HashMap<String, ToolState>,
    pub mcp_servers: HashSet<String>,
    pub credentials: HashSet<String>,
}

impl ToolCatalog for StaticCatalog {
    fn tool_state(&self, name: &str) -> ToolState {
        self.tools.get(name).copied().unwrap_or(ToolState::Unknown)
    }

    fn mcp_server_configured(&self, name: &str) -> bool {
        self.mcp_servers.contains(name)
    }

    fn credential_available(&self, name: &str) -> bool {
        self.credentials.contains(name)
    }
}

/// The routing record's seam (plan sections 5 and 10). [`CheapestFirst`]
/// routes by capabilities and cost tier only;
/// [`crate::routing::RecordRouting`] reads each worker's record for the
/// item's class of work and writes it from every judged result.
#[async_trait]
pub trait Routing: Send + Sync {
    /// Whether the worker's record qualifies it for this item's class of
    /// work: `class` is [`crate::routing::work_class`] of the item and its
    /// capability facet, `None` for work not routed by record.
    fn qualifies(&self, _worker: &dyn Worker, _item: &WorkItem, _class: Option<&str>) -> bool {
        true
    }

    /// Cheaper tiers are preferred.
    fn cost_tier(&self, worker: &dyn Worker) -> u32 {
        default_cost_tier(worker.kind())
    }

    /// Called once a judged result of a routed class is written: verified,
    /// claimed but not verified, or failed.
    async fn record(&self, _judged: &Judged) {}

    /// Called once an accepted routing proposal moved a class's default
    /// tier in the store, so routing reads the new one from now on.
    async fn defaults_moved(&self) {}
}

/// Phase 1 routing: every covering worker qualifies, cheapest tier first.
#[derive(Debug, Clone, Copy, Default)]
pub struct CheapestFirst;

impl Routing for CheapestFirst {}

/// Local work is cheapest, then peers, then the coding agents.
pub fn default_cost_tier(kind: WorkerKind) -> u32 {
    match kind {
        WorkerKind::Any | WorkerKind::Local => 0,
        WorkerKind::Peer => 1,
        WorkerKind::Codex => 2,
        WorkerKind::ClaudeCode => 3,
    }
}

/// Work on a local model the controller does not run itself: an
/// interactive turn, a credential wake (plan section 12.1). While a model
/// is busy the controller leases no local worker on it, so a scheduled
/// firing waits for the turn instead of evicting its prefix cache. The
/// composition root implements it over the gateway's activity tracker.
pub trait ModelActivity: Send + Sync {
    /// Whether `model` (a local worker's advertised model) is serving work
    /// outside the controller right now.
    fn busy(&self, _model: &str) -> bool {
        false
    }
}

/// Nothing runs outside the controller.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoActivity;

impl ModelActivity for NoActivity {}

// ── configuration ───────────────────────────────────────────────────────

/// What policy sets for the loop.
#[derive(Debug, Clone)]
pub struct ControllerConfig {
    /// Filing caps (section 6.1) and the inputs block's caps (6.3).
    pub caps: GraphCaps,
    /// A lease not renewed within this many seconds has stalled.
    pub lease_ttl_seconds: u64,
    /// How long after closing an item of each kind ages into the archive
    /// (4.6). A kind with no window never ages.
    pub aging: HashMap<WorkKind, TimeDelta>,
    /// Aging prefers idle ticks, when no run is in flight, but runs at
    /// least this often whatever is running, so a daemon that always has a
    /// long run going (an external agent, a peer) still ages. Compaction
    /// never touches an item open work names, so it is safe mid-run.
    pub aging_max_gap: TimeDelta,
    /// The outbox channel notices are written for.
    pub notice_channel: String,
    /// The approval triggers: item count and delegated
    /// writable resources.
    pub approval: ApprovalPolicy,
    pub split_mode: SplitMode,
    /// Supersede filings allowed per root within `supersede_window`: the
    /// caps' re-plans per parent by default (one, a placeholder until
    /// Phase 0 measures it; plan sections 6.1 and 17).
    pub supersede_limit: u32,
    pub supersede_window: TimeDelta,
    /// 12.1: at most one running item per local worker, and per local
    /// model, so scheduled and interactive work never share a KV slot.
    pub serialise_local: bool,
    /// One building run at a time on this machine: an item whose run gets a
    /// writable repository workspace (any kind but a read-only review) is
    /// not leased while another such run is live, whichever workers would run them (`tick.rs`,
    /// [`Controller::waits_for_build`]). The daemon sets it when a worker's
    /// model runs on this machine, the same condition that shares the
    /// local model slot: two workspace builds beside a resident local model
    /// pushed a 36 GB machine into 27 GB of swap (12 November 2026). It
    /// trades throughput for finishing. Off (the default, and with no local
    /// model) leasing is as before.
    pub serialise_builds: bool,
    /// Default finite recovery policy; execution estimates are ignored.
    pub default_budget: Budget,
    /// Items a fingerprint must fail on before the ladder files the
    /// improvement (section 9).
    pub promote_threshold: u32,
    /// How far back recurrence counts are rebuilt from rung events on the
    /// first tick.
    pub recurrence_window: TimeDelta,
    /// Where `code` runs get their worktrees (section 5): the daemon's
    /// `<data dir>/worktrees`. `None`: no workspace is planned, and a
    /// `code` result's claims cannot be checked against git.
    pub worktree_root: Option<PathBuf>,
    /// Child transitions within this window reach the user as one message
    /// (6.6); a question goes at once. Zero (the default) sends every
    /// notice as soon as it is written; the daemon sets a window.
    pub coalesce_window: TimeDelta,
    /// A chain open this long with no message about it gets a digest (6.6).
    pub digest_window: TimeDelta,
    /// Planning recovery policy; execution estimates are ignored.
    pub plan_budget: Budget,
    /// Re-plan at the parent when a chain fails or stalls (6.4), when a
    /// `planner` worker is registered.
    pub replan: bool,
    /// Where a fix item's investigation bundle is written when it is
    /// leased: the daemon's `<data dir>/investigations`. `None`: no bundle
    /// is written and the brief carries no investigation kit.
    pub investigation_root: Option<PathBuf>,
    /// The daemon's rolling log directory (`<data dir>/logs`), which a
    /// bundle's per-run log slices are cut from. `None`: bundles carry no
    /// daemon log.
    pub daemon_log_dir: Option<PathBuf>,
    /// The commit this daemon was built from, when the build recorded one.
    /// Recorded with every run (`daemon_build` evidence), and what tells
    /// the daemon's own source checkout from any other repository.
    pub build: Option<crate::investigate::BuildId>,
    /// Failed attempts in a row with the same failure fingerprint and the
    /// same attempt state that trip the repeated-outcome circuit breaker
    /// (`breaker.rs`): the item gets no further identical attempt and waits
    /// on one investigation of the failure. Zero turns the breaker off.
    /// The daemon reads `RUSTYKRAB_BREAKER_REPEATS`.
    pub breaker_repeats: u32,
    /// How long a capability probe may take (`proof.rs`): the deadline of
    /// the [`crate::capability_proof::ProbeRequest`] the controller sends,
    /// capped at 30 seconds.
    pub probe_deadline: Duration,
}

/// [`ControllerConfig::breaker_repeats`] unless configured.
pub const DEFAULT_BREAKER_REPEATS: u32 = 3;

impl Default for ControllerConfig {
    fn default() -> Self {
        let month = TimeDelta::days(30);
        let caps = GraphCaps::default();
        ControllerConfig {
            caps,
            lease_ttl_seconds: 1_800,
            aging: WorkKind::ALL.iter().map(|k| (*k, month)).collect(),
            aging_max_gap: TimeDelta::minutes(15),
            notice_channel: "default".to_string(),
            approval: ApprovalPolicy::default(),
            split_mode: SplitMode::Allow,
            supersede_limit: caps.max_replans_per_parent,
            supersede_window: TimeDelta::hours(1),
            serialise_local: true,
            serialise_builds: false,
            default_budget: Budget::default(),
            promote_threshold: DEFAULT_PROMOTE_THRESHOLD,
            recurrence_window: month,
            worktree_root: None,
            coalesce_window: TimeDelta::zero(),
            digest_window: TimeDelta::hours(24),
            plan_budget: Budget::default(),
            replan: true,
            investigation_root: None,
            daemon_log_dir: None,
            build: None,
            breaker_repeats: DEFAULT_BREAKER_REPEATS,
            probe_deadline: proof::PROBE_DEADLINE_CAP,
        }
    }
}

// ── the controller ───────────────────────────────────────────────────────

type RunResult = Result<ResultReport, Error>;

/// A spawned worker run.
struct Run {
    worker: String,
    /// Repository resource isolated by this run; other writes remain exclusive.
    isolated_repo: Option<String>,
    /// Whether the run builds: it has a repository workspace and is not a
    /// read-only review, whatever its item's kind
    /// ([`ControllerConfig::serialise_builds`]).
    builds: bool,
    /// The id the controller gave the run (the brief's `run`), which the
    /// worker's [`Worker::usage`] answers for.
    run_id: String,
    /// When it started, on the wall clock: the run's wall time when the
    /// worker keeps none.
    started: std::time::Instant,
    handle: JoinHandle<RunResult>,
    /// When the run started, or last showed progress, on the controller's
    /// clock: the lease TTL counts from here.
    since: DateTime<Utc>,
    /// The run already handed in its result through `result_report`; what
    /// its task returns is ignored.
    reported: bool,
    /// The worker's last observed activity, shared with the run's
    /// heartbeat task (`liveness.rs`).
    liveness: Arc<liveness::Liveness>,
    /// Stops the run's heartbeat task when the run is dropped.
    _heartbeat: liveness::HeartbeatGuard,
    merge_progress: Option<execution_progress::MergeProgress>,
    /// The item's ancestors when the run started, nearest first: what lets
    /// a cancel of any of them stop this run from memory, before it reads
    /// the store (`filing.rs`, [`Controller::stop_for_cancel`]). Parents
    /// do not change while an item runs.
    ancestors: Vec<WorkItemId>,
}

/// A result waiting for the reconcile step: a report handed in through
/// [`WorkBackend::report`], or a finished run deferred to the next tick.
struct Finished {
    worker: String,
    outcome: RunResult,
}

/// What the loop keeps in memory. Everything here is either rebuilt from
/// the store (recurrence, approvals) or dies with the process on purpose
/// (runs: a restart returns their items to `ready`).
struct State {
    runs: HashMap<WorkItemId, Run>,
    finished: HashMap<WorkItemId, Finished>,
    /// Capability probes in flight per worker (`proof.rs`): each holds one
    /// of its worker's slots, as a run does.
    probing: HashMap<String, usize>,
    /// Brief provider outage backoff; work remains ready and spends no rung.
    availability_backoff: HashMap<String, DateTime<Utc>>,
    recurrence: Recurrence,
    /// The first tick has run: resume checks are done.
    resumed: bool,
    /// Whether an item held for approval carries its approval event.
    approved: HashMap<WorkItemId, bool>,
    /// Supersede filings per root, for the rate limit.
    supersedes: Vec<(WorkItemId, DateTime<Utc>)>,
    /// Planning items with an accepted graph (`already_planned`).
    planned: HashSet<WorkItemId>,
    /// Classifier rules `internal` items landed (section 9), rebuilt from
    /// their evidence on the first tick.
    learned: Vec<LearnedRule>,
    /// What each item's runs spent (`work_spend`), read once on the first
    /// load and kept current as runs end. Usage is observational, not an allowance.
    spent: Option<HashMap<WorkItemId, Spend>>,
    /// When the last aging pass ran, for `aging_max_gap`.
    last_aged: Option<DateTime<Utc>>,
    /// Avoid rebuilding every parked project's history on every loop tick.
    last_handoff_recheck: Option<DateTime<Utc>>,
    /// When the last tick that completed finished.
    last_tick: Option<DateTime<Utc>>,
    /// When the last failed tick gave up, and its error class.
    last_failure: Option<(DateTime<Utc>, &'static str)>,
    /// Failed ticks since the last one that completed.
    consecutive_failures: u32,
    /// Test seam: the next tick returns this error before doing anything.
    #[cfg(test)]
    fail_next_tick: Option<Error>,
    /// The loop's hold on `controller.lock`, as it last found it.
    lock: Option<LockState>,
    /// The standing judgment in force (section 7), reloaded after a grant
    /// changes.
    judgment: Option<Arc<Judgment>>,
    /// Items a cancel has stopped and not yet recorded (it waits for
    /// `loop_lock`): the tick neither leases them, nor returns them to
    /// `ready` when their lease lapses, nor judges their runs.
    cancelling: HashSet<WorkItemId>,
    /// What recent cancel requests cancelled, newest last, with when: a
    /// request for items an earlier one (still in flight, or abandoned by
    /// its client) already cancelled answers with those ids rather than
    /// none (`Controller::cancel_locked`).
    recent_cancels: std::collections::VecDeque<(DateTime<Utc>, Vec<WorkItemId>)>,
    /// The tick in progress, for [`LoopStatus`] (`liveness.rs`).
    tick: Option<liveness::TickProgress>,
    /// What the last tick that ended took, and its slowest phase.
    last_timing: Option<liveness::TickTiming>,
    /// The daemon's own source checkout as last looked for, with the
    /// candidate repositories it was looked for among: asked again only
    /// when the candidates change.
    source: Option<(Vec<PathBuf>, Option<crate::investigate::SourceCheckout>)>,
}

/// The loop of plan section 6 over one store and the workers of a
/// [`WorkerRegistry`]. It implements [`ControlHandle`] for the gateway and
/// the CLI, and [`WorkBackend`] for the model-facing work tools.
pub struct Controller {
    store: Store,
    registry: Arc<WorkerRegistry>,
    config: ControllerConfig,
    clock: Arc<dyn Clock>,
    catalog: Arc<dyn ToolCatalog>,
    routing: Arc<dyn Routing>,
    activity: Arc<dyn ModelActivity>,
    /// Where a credential question's page link waits for its notice
    /// (section 7). `None`: a credential question files no request.
    links: Option<CredentialLinks>,
    /// Serialises the loop's writers: a tick, a filing, an approval, a
    /// cancel. Never held while a worker runs.
    loop_lock: tokio::sync::Mutex<()>,
    state: Mutex<State>,
    /// Controller-recorded project bindings read so far
    /// ([`project_context::RecordedBindings`]).
    recorded_bindings: tokio::sync::Mutex<project_context::RecordedBindings>,
    /// Each repository's upstream default-branch commit as last fetched
    /// (`tick.rs`, [`Controller::upstream_base`]): shared by the handoff
    /// rechecks and the lease preparation, and reused for a few minutes so
    /// most ticks run no network Git.
    upstream_cache: tokio::sync::Mutex<HashMap<PathBuf, tick::CachedBase>>,
    /// (item, project revision) pairs whose complete project context a
    /// lease recorded since this controller started; later leases of the
    /// pair record the execution slice (`tick.rs`).
    recorded_full_contexts: Mutex<HashSet<(WorkItemId, String)>>,
    /// Test seam: how many times the controller listed projects.
    #[cfg(test)]
    project_lists: std::sync::atomic::AtomicUsize,
    /// Test seam: how many times the controller loaded a snapshot.
    #[cfg(test)]
    loads: std::sync::atomic::AtomicUsize,
    /// Set on the way down ([`ControlHandle::set_draining`]): ticks lease
    /// nothing new.
    draining: AtomicBool,
}

impl Controller {
    /// A controller over a fixed set of workers (an in-memory registry), on
    /// the wall clock, with an empty catalog, cheapest-first routing and no
    /// external model-activity monitor.
    pub fn new(store: Store, workers: Vec<Arc<dyn Worker>>, config: ControllerConfig) -> Self {
        let recurrence = Recurrence::with_threshold(config.promote_threshold);
        Controller {
            registry: Arc::new(WorkerRegistry::fixed(store.clone(), workers)),
            store,
            config,
            clock: Arc::new(SystemClock),
            catalog: Arc::new(StaticCatalog::default()),
            routing: Arc::new(CheapestFirst),
            activity: Arc::new(NoActivity),
            links: None,
            loop_lock: tokio::sync::Mutex::new(()),
            state: Mutex::new(State {
                runs: HashMap::new(),
                finished: HashMap::new(),
                probing: HashMap::new(),
                availability_backoff: HashMap::new(),
                recurrence,
                resumed: false,
                approved: HashMap::new(),
                supersedes: Vec::new(),
                planned: HashSet::new(),
                learned: Vec::new(),
                spent: None,
                last_aged: None,
                last_handoff_recheck: None,
                last_tick: None,
                last_failure: None,
                consecutive_failures: 0,
                #[cfg(test)]
                fail_next_tick: None,
                lock: None,
                judgment: None,
                source: None,
                cancelling: HashSet::new(),
                recent_cancels: Default::default(),
                tick: None,
                last_timing: None,
            }),
            recorded_bindings: tokio::sync::Mutex::new(Default::default()),
            upstream_cache: tokio::sync::Mutex::new(HashMap::new()),
            recorded_full_contexts: Mutex::new(HashSet::new()),
            #[cfg(test)]
            project_lists: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            loads: std::sync::atomic::AtomicUsize::new(0),
            draining: AtomicBool::new(false),
        }
    }

    /// Lease to the workers of `registry` instead: the daemon's registry,
    /// which `worker add` grows while the loop runs.
    pub fn with_registry(mut self, registry: Arc<WorkerRegistry>) -> Self {
        self.registry = registry;
        self
    }

    pub fn registry(&self) -> &Arc<WorkerRegistry> {
        &self.registry
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_catalog(mut self, catalog: Arc<dyn ToolCatalog>) -> Self {
        self.catalog = catalog;
        self
    }

    pub fn with_routing(mut self, routing: Arc<dyn Routing>) -> Self {
        self.routing = routing;
        self
    }

    /// The busy signal of plan 12.1: local leases wait while `activity`
    /// says their model serves work outside the controller.
    pub fn with_activity(mut self, activity: Arc<dyn ModelActivity>) -> Self {
        self.activity = activity;
        self
    }

    /// Send a credential question's user to the credential page (section
    /// 7): its notice files a `fulfil` request and `links` holds the
    /// minted link until the notice is sent.
    pub fn with_credential_links(mut self, links: CredentialLinks) -> Self {
        self.links = Some(links);
        self
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn config(&self) -> &ControllerConfig {
        &self.config
    }

    /// The items with a live run in this process.
    pub fn running(&self) -> Vec<WorkItemId> {
        let mut ids: Vec<WorkItemId> = self.state().runs.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Tick until a tick changes nothing and no run is live, waiting up to
    /// `wait` for live runs to finish before each tick. For the CLI, tests
    /// and scripted daemons; the daemon itself ticks on a timer.
    pub async fn run_until_idle(
        &self,
        max_ticks: usize,
        wait: Duration,
    ) -> Result<TickReport, Error> {
        let mut total = TickReport::default();
        for _ in 0..max_ticks {
            self.wait_for_runs(wait).await;
            let report = ControlHandle::tick(self).await?;
            let quiet =
                report.leased.is_empty() && report.reconciled.is_empty() && report.transitions == 0;
            merge(&mut total, report);
            if quiet && self.state().runs.is_empty() && self.state().finished.is_empty() {
                break;
            }
        }
        Ok(total)
    }

    /// Wait until every live run has finished, or `limit` passes.
    pub async fn wait_for_runs(&self, limit: Duration) {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let busy = self.state().runs.values().any(|r| !r.handle.is_finished());
            if !busy || tokio::time::Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Try `lock` for the loop and record what it found, for
    /// [`ControlHandle::loop_status`]. The loop ticks only on `Held`; an
    /// error trying the lock counts as `Waiting` and is returned beside it.
    pub fn claim_loop_lock(&self, lock: &mut LoopLock) -> (LockState, Option<std::io::Error>) {
        let (found, error) = match lock.poll() {
            Ok(found) => (found, None),
            Err(e) => (LockState::Waiting, Some(e)),
        };
        self.state().lock = Some(found);
        (found, error)
    }

    /// Whether the controller is draining ([`ControlHandle::set_draining`]).
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn recorded_full_contexts(&self) -> MutexGuard<'_, HashSet<(WorkItemId, String)>> {
        self.recorded_full_contexts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn worker(&self, name: &str) -> Option<Arc<dyn Worker>> {
        self.registry.get(name)
    }

    fn worker_kind(&self, name: &str) -> WorkerKind {
        self.worker(name).map_or(WorkerKind::Any, |w| w.kind())
    }
}

impl Drop for Controller {
    /// Local runs die with their controller, as they would with the
    /// process; their items return to `ready` on the next start.
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        for run in state.runs.values() {
            run.handle.abort();
        }
    }
}

/// Add one tick's report to a running total.
pub(crate) fn merge(total: &mut TickReport, add: TickReport) {
    total.made_ready.extend(add.made_ready);
    total.leased.extend(add.leased);
    total.reconciled.extend(add.reconciled);
    total.expired.extend(add.expired);
    total.archived.extend(add.archived);
    total.transitions += add.transitions;
    total.notices += add.notices;
}

#[async_trait]
impl ControlHandle for Controller {
    async fn priority_list(&self) -> Result<Option<crate::graph::PriorityList>, Error> {
        Ok(Some(crate::graph::priority_list(
            &self.load().await?,
            self.clock.now(),
        )))
    }

    async fn reorder_priority(
        &self,
        revision: &str,
        ordered: &[WorkItemId],
        actor: &str,
    ) -> Result<crate::graph::PriorityList, Error> {
        let _loop = self.loop_lock.lock().await;
        self.reorder_priority_locked(revision, ordered, actor).await
    }

    /// The controller's own observation of foreground dispatch
    /// (`dispatchability.rs`); unknown while the loop is busy, stale or
    /// draining.
    async fn foreground_dispatchability(
        &self,
    ) -> Result<Option<crate::handle::DispatchDemand>, Error> {
        Controller::foreground_dispatchability(self).await
    }

    async fn queue_priorities(
        &self,
    ) -> Result<std::collections::HashMap<WorkItemId, crate::graph::SchedulingPriority>, Error>
    {
        Ok(crate::graph::scheduling_priorities(
            &self.load().await?,
            self.clock.now(),
        ))
    }
    async fn comment(
        &self,
        item: &str,
        text: &str,
        actor: &str,
    ) -> Result<rustykrab_core::work::WorkEvent, Error> {
        let _loop = self.loop_lock.lock().await;
        self.comment_locked(item, text, actor, None).await
    }
    async fn discussion(
        &self,
        item: &str,
        offset: usize,
        limit: usize,
    ) -> Result<rustykrab_tools::work_discuss::WorkDiscussion, Error> {
        self.discussion_view(item, offset, limit).await
    }
    async fn file_plan(
        &self,
        plan: WorkPlan,
        provenance: Provenance,
        source: FilingSource,
    ) -> Result<PlanOutcome, Error> {
        let _loop = self.loop_lock.lock().await;
        self.file_plan_locked(plan, provenance, source).await
    }

    async fn file_draft(
        &self,
        draft: WorkItemDraft,
        provenance: Provenance,
    ) -> Result<PlanOutcome, Error> {
        WorkBackend::file(self, draft, provenance).await
    }

    async fn approve(&self, root: &str, actor: &str) -> Result<Vec<WorkItemId>, Error> {
        let _loop = self.loop_lock.lock().await;
        self.approve_locked(root, actor).await
    }

    async fn reject(
        &self,
        root: &str,
        reason: Option<String>,
        actor: &str,
    ) -> Result<Vec<WorkItemId>, Error> {
        let _loop = self.loop_lock.lock().await;
        self.reject_locked(root, reason, actor).await
    }

    /// Stops the item's runs (and its open subtree's) at once, before
    /// waiting for `loop_lock`, which a slow tick can hold for minutes; the
    /// cancellation itself is recorded under the lock as before
    /// (`filing.rs`, [`Controller::stop_for_cancel`]).
    async fn cancel(
        &self,
        item: &str,
        reason: Option<String>,
        actor: &str,
    ) -> Result<Vec<WorkItemId>, Error> {
        let stopping = self.stop_for_cancel(item).await;
        let result = {
            let _loop = self.loop_lock.lock().await;
            self.cancel_locked(item, reason, actor).await
        };
        self.finish_cancel(stopping, result.is_ok()).await;
        result
    }

    /// Refuses with [`Error::LockWaiting`] while the loop last found
    /// `controller.lock` held by another process, checked under the loop's
    /// own lock so no caller needs a separate check that could race. `Held`,
    /// or no loop driving the controller (`None`), ticks.
    async fn tick(&self) -> Result<TickReport, Error> {
        // Read/reconstruct expensive project history before taking the command
        // lock; a concurrent answer must not wait behind that background work.
        // Ends the tick's timing however the tick ends, dropped included.
        let timing = liveness::TickTimer::begin(self, "prepare");
        let id = timing.id();
        let pass = async move {
            let (handoffs, upstream) = if self.state().lock == Some(LockState::Waiting) {
                (Ok(None), Ok(Default::default()))
            } else {
                tokio::join!(
                    self.prepare_handoff_rechecks(),
                    self.prepare_upstream_bases()
                )
            };
            self.phase("loop_lock");
            let _loop = self.loop_lock.lock().await;
            // Rebound after the guard so the record ends before loop_lock
            // is released, however the tick ends: a tick queued on the lock
            // then finds the record free.
            let timing = timing;
            // A tick that began while another was timed (the loop's tick
            // behind a manual one) claims the record once it holds the lock.
            let late = timing
                .id()
                .is_none()
                .then(|| liveness::TickTimer::begin(self, "loop_lock"));
            let locked = async {
                if self.state().lock == Some(LockState::Waiting) {
                    return Err(Error::LockWaiting(format!(
                        "another process holds {LOCK_FILE}; this controller is waiting on it and does not tick"
                    )));
                }
                self.tick_locked(handoffs, upstream).await
            };
            match late.as_ref().and_then(liveness::TickTimer::id) {
                Some(late) => liveness::TICK.scope(late, locked).await,
                None => locked.await,
            }
        };
        match id {
            Some(id) => liveness::TICK.scope(id, pass).await,
            None => pass.await,
        }
    }

    async fn graph(&self, root: &str) -> Result<GraphView, Error> {
        self.graph_view(root).await
    }

    async fn investigate(
        &self,
        target: &str,
    ) -> Result<Option<crate::investigate::FailureHistory>, Error> {
        self.failure_history(target).await
    }

    fn loop_status(&self) -> Option<LoopStatus> {
        let state = self.state();
        let (tick_started, tick_phase) = Self::tick_in_progress(&state);
        let previous = state.last_timing;
        Some(LoopStatus {
            tick_started,
            tick_phase: tick_phase.map(str::to_string),
            last_tick_ms: previous.map(|t| liveness::millis(t.total)),
            last_tick_slowest_phase: previous
                .and_then(|t| t.slowest)
                .map(|(name, _)| name.to_string()),
            last_tick_slowest_phase_ms: previous
                .and_then(|t| t.slowest)
                .map(|(_, took)| liveness::millis(took)),
            last_tick: state.last_tick,
            runs_in_flight: state.runs.len(),
            last_failed_tick: state.last_failure.map(|(at, _)| at),
            last_failure_class: state.last_failure.map(|(_, class)| class.to_string()),
            consecutive_failed_ticks: state.consecutive_failures,
            lock: state.lock,
            draining: self.is_draining(),
        })
    }

    fn set_draining(&self, draining: bool) {
        self.draining.store(draining, Ordering::SeqCst);
        if draining {
            tracing::info!("controller draining: leasing nothing new");
        }
    }

    async fn review_decision(
        &self,
        proposal: &str,
        decision: rustykrab_core::proposal::ReviewDecision,
        actor: &str,
    ) -> Result<rustykrab_core::proposal::ReviewOutcome, Error> {
        let _loop = self.loop_lock.lock().await;
        self.review_decision_locked(proposal, decision, actor).await
    }

    async fn answer(
        &self,
        question: &str,
        answer: &str,
        actor: &str,
    ) -> Result<AnswerReply, Error> {
        let _loop = self.loop_lock.lock().await;
        self.answer_locked(question, answer, actor).await
    }

    async fn submit_answer(
        &self,
        question: &str,
        answer: &str,
        actor: &str,
        submission_id: Option<&str>,
    ) -> Result<AnswerReply, Error> {
        self.save_answer_submission(question, answer, actor, submission_id)
            .await
    }

    async fn start_work(
        &self,
        item: &str,
        mode: rustykrab_core::work_preference::WorkStartMode,
        daily_limit: u32,
        note: &str,
        actor: &str,
    ) -> Result<rustykrab_core::work_preference::WorkStartReply, Error> {
        let _loop = self.loop_lock.lock().await;
        self.start_work_locked(item, mode, daily_limit, note, actor)
            .await
    }

    async fn grant_judgment(
        &self,
        text: &str,
        scope: &str,
        actor: &str,
    ) -> Result<JudgmentRow, Error> {
        let _loop = self.loop_lock.lock().await;
        self.grant_locked(text, scope, actor).await
    }

    async fn revoke_judgment(&self, id: &str, _actor: &str) -> Result<bool, Error> {
        let _loop = self.loop_lock.lock().await;
        self.revoke_locked(id).await
    }

    async fn judgment(&self) -> Result<JudgmentView, Error> {
        self.judgment_view().await
    }
}

#[async_trait]
impl WorkBackend for Controller {
    async fn comment(
        &self,
        item: &str,
        text: &str,
        provenance: Provenance,
    ) -> Result<rustykrab_core::work::WorkEvent, Error> {
        let _loop = self.loop_lock.lock().await;
        self.comment_locked(
            item,
            text,
            &provenance.actor,
            provenance.filed_by_item.as_deref(),
        )
        .await
    }
    async fn discussion(
        &self,
        item: &str,
        offset: usize,
        limit: usize,
        principal: &Principal,
    ) -> Result<rustykrab_tools::work_discuss::WorkDiscussion, Error> {
        if principal.item.as_deref().is_some_and(|held| held != item) {
            let allowed = self
                .discussion_for(principal.item.as_deref().unwrap())
                .await?
                .iter()
                .any(|e| e.item == item);
            if !allowed {
                return Err(questions::invalid(
                    "Read the current work item or its parent discussion.",
                ));
            }
        }
        let view = self.discussion_view(item, offset, limit).await?;
        // A worker reads other runs' words here; the owner reads their own
        // ledger as it was written.
        Ok(match principal.item {
            Some(_) => outgoing::discussion_without_secrets(view),
            None => view,
        })
    }
    async fn file(
        &self,
        draft: WorkItemDraft,
        provenance: Provenance,
    ) -> rustykrab_core::Result<PlanOutcome> {
        let plan = self.wrap_draft(draft, &provenance).await?;
        self.file_plan(plan, provenance, FilingSource::WorkFile)
            .await
    }

    async fn status(
        &self,
        query: StatusQuery,
        principal: &Principal,
    ) -> rustykrab_core::Result<Vec<WorkStatusView>> {
        self.status_views(query, principal).await
    }

    async fn report(
        &self,
        item: WorkItemId,
        report: ResultReport,
        provenance: Provenance,
    ) -> rustykrab_core::Result<()> {
        self.accept_report(item, report, provenance).await
    }

    fn tool_state(&self, name: &str) -> ToolState {
        self.catalog.tool_state(name)
    }

    fn mcp_server_configured(&self, name: &str) -> bool {
        self.catalog.mcp_server_configured(name)
    }

    async fn plan(
        &self,
        plan: WorkPlan,
        provenance: Provenance,
    ) -> rustykrab_core::Result<PlanOutcome> {
        self.file_plan(plan, provenance, FilingSource::Planner)
            .await
    }

    async fn ask(
        &self,
        item: WorkItemId,
        request: AskRequest,
        provenance: Provenance,
    ) -> rustykrab_core::Result<AskOutcome> {
        let _loop = self.loop_lock.lock().await;
        self.ask_locked(&item, request, provenance)
            .await
            .map(outgoing::answer_without_secrets)
    }

    async fn request_capability(
        &self,
        item: WorkItemId,
        request: CapabilityAsk,
        provenance: Provenance,
    ) -> rustykrab_core::Result<AskOutcome> {
        let _loop = self.loop_lock.lock().await;
        self.capability_locked(&item, request, provenance).await
    }
}
