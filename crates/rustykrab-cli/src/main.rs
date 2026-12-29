mod agent_defs;
mod ask_cmd;
mod chat;
#[cfg(feature = "computer-use")]
mod computer_backend;
mod consolidate;
mod daemon_client;
mod dreaming;
mod evaluation;
mod fleet;
mod integrations;
mod local_resources;
mod mcp_bridge;
mod models_cmd;
mod monitor_cmd;
mod native_resources;
mod overseer;
mod peers;
mod prompt_log;
mod scheduled_work;
mod task_queue;
mod transcript_cmd;
mod update_cmd;
mod work_channel;
mod work_cmd;
mod work_host;
mod worker_cmd;

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use rustykrab_control::handle::ControlHandle;

use chrono::Utc;

/// Re-exported so the version shown by `--version` is the same string
/// stamped onto persisted messages, job runs, and scheduled jobs. Keep
/// these from drifting: a `--version` that disagrees with what's in the
/// database makes the stamps useless for attribution.
const VERSION: &str = rustykrab_core::VERSION;
const GIT_HASH: &str = env!("RUSTYKRAB_GIT_HASH");
const GIT_DIRTY: &str = env!("RUSTYKRAB_GIT_DIRTY");
const BUILD_DATE: &str = env!("RUSTYKRAB_BUILD_DATE");

fn version_string() -> String {
    format!("{VERSION} ({GIT_HASH}{GIT_DIRTY}, {BUILD_DATE})")
}

/// The facts `version_string` prints, for `GET /api/version`.
fn build_info() -> rustykrab_gateway::BuildInfo {
    rustykrab_gateway::BuildInfo {
        version: VERSION.to_string(),
        commit: Some(format!("{GIT_HASH}{GIT_DIRTY}")),
        build_date: Some(BUILD_DATE.to_string()),
    }
}
use rustykrab_agent::{AgentHandle, HarnessProfile, HarnessRouter, ProcessSandbox, SubagentRunner};
use rustykrab_channels::slack::SlackInboundMessage;
use rustykrab_channels::telegram::ChannelMessage;
use rustykrab_channels::{SignalChannel, SlackChannel, TelegramChannel, VideoChannel, VideoConfig};
use rustykrab_core::model::ModelProvider;
use rustykrab_core::orchestration::OrchestrationConfig;
use rustykrab_core::types::{MessageContent, Role};
use rustykrab_gateway::AppState;
use rustykrab_memory::backend::HybridMemoryBackend;
#[cfg(not(feature = "embeddings"))]
use rustykrab_memory::embedding::HashEmbedder;
#[cfg(feature = "embeddings")]
use rustykrab_memory::embedding::LazyFastEmbedder;
use rustykrab_memory::storage::SqliteMemoryStorage;
use rustykrab_memory::{MemoryConfig, MemorySystem};
use rustykrab_skills::SkillRegistry;
use rustykrab_store::Store;
use rustykrab_tools::{CronBackend, MemoryBackend, MessageBackend};
use tokio::sync::mpsc;
use tracing_subscriber::fmt;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

/// Adapter bridging [HybridMemoryBackend] (rustykrab-memory) to the
/// [MemoryBackend] trait (rustykrab-tools) so the memory tools can use
/// the hybrid retrieval engine.
/// Adapter bridging [rustykrab_store::JobStore] to the [CronBackend] trait
/// (rustykrab-tools) so the cron tool can manage scheduled jobs.
struct CronAdapter {
    store: rustykrab_store::Store,
}

/// Merge explicit cron-tool args with the channel context of the calling
/// conversation. The model often forgets to pass `channel`/`chat_id` when
/// creating a job from inside a Telegram/Slack/Signal chat, which leaves
/// the job with no delivery target — every fire is then dropped at
/// runtime ("scheduled job has no delivery channel"). Caller-supplied
/// values still win; this only fills in fields the caller left blank.
fn inherit_channel_for_create(
    channel: Option<&str>,
    chat_id: Option<&str>,
    thread_id: Option<&str>,
    inherited: Option<&rustykrab_core::types::Conversation>,
) -> (Option<String>, Option<String>, Option<String>) {
    let channel_owned = channel
        .map(str::to_string)
        .or_else(|| inherited.and_then(|c| c.channel_source.clone()));
    let chat_id_owned = chat_id
        .map(str::to_string)
        .or_else(|| inherited.and_then(|c| c.channel_id.clone()));
    let thread_id_owned = thread_id
        .map(str::to_string)
        .or_else(|| inherited.and_then(|c| c.channel_thread_id.clone()));
    (channel_owned, chat_id_owned, thread_id_owned)
}

#[async_trait::async_trait]
impl CronBackend for CronAdapter {
    async fn create_job(
        &self,
        schedule: &str,
        task: &str,
        channel: Option<&str>,
        chat_id: Option<&str>,
        thread_id: Option<&str>,
        timezone: Option<&str>,
        allow_duplicate: bool,
    ) -> rustykrab_core::Result<serde_json::Value> {
        self.create_managed_job(
            schedule,
            task,
            channel,
            chat_id,
            thread_id,
            timezone,
            allow_duplicate,
            None,
        )
        .await
    }
    async fn create_managed_job(
        &self,
        schedule: &str,
        task: &str,
        channel: Option<&str>,
        chat_id: Option<&str>,
        thread_id: Option<&str>,
        timezone: Option<&str>,
        allow_duplicate: bool,
        execution: Option<rustykrab_core::work::CronExecution>,
    ) -> rustykrab_core::Result<serde_json::Value> {
        if execution.is_some() && !scheduled_work::enabled() {
            return Err(rustykrab_core::Error::Config(
                "resource-aware schedules require the work manager or RUSTYKRAB_CRON_WORK_ITEMS=1"
                    .into(),
            ));
        }
        let session_conv_id =
            rustykrab_core::active_tools::with_session_context(|ctx| ctx.conversation_id);
        let inherited = match session_conv_id {
            Some(conv_id) => self.store.conversations().get(conv_id).await.ok(),
            None => None,
        };
        let (ch, cid, tid) =
            inherit_channel_for_create(channel, chat_id, thread_id, inherited.as_ref());
        // The model rarely knows what zone the user lives in, so an absent
        // `timezone` means the operator's configured zone rather than UTC.
        // Resolving it here — not in the store — keeps the store honest
        // about interpreting exactly the zone it was handed.
        let tz = match timezone {
            Some(name) => rustykrab_core::timezone::parse(name)?,
            None => rustykrab_core::timezone::configured(),
        };
        let job = self
            .store
            .jobs()
            .create_managed_job(
                schedule,
                task,
                ch.as_deref(),
                cid.as_deref(),
                tid.as_deref(),
                tz.name(),
                allow_duplicate,
                execution,
            )
            .await?;
        Ok(serde_json::to_value(&job).expect("ScheduledJob is always serializable"))
    }

    async fn list_jobs(&self) -> rustykrab_core::Result<serde_json::Value> {
        let jobs = self.store.jobs().list_jobs().await?;
        Ok(serde_json::to_value(&jobs).expect("Vec<ScheduledJob> is always serializable"))
    }

    async fn delete_job(&self, job_id: &str) -> rustykrab_core::Result<serde_json::Value> {
        // Grab the conversation id (if any) before the row goes away so we
        // can reap the associated persistent conversation below. A missing
        // job propagates NotFound from `delete_job`, so the agent learns its
        // delete matched nothing instead of reading `{"deleted": false}` as
        // done.
        let conversation_id = match self.store.jobs().get_job(job_id).await {
            Ok(job) => job.conversation_id,
            Err(rustykrab_core::Error::NotFound(_)) => None,
            Err(e) => return Err(e),
        };

        self.store.jobs().delete_job(job_id).await?;

        if let Some(cid) = conversation_id {
            if let Ok(uuid) = uuid::Uuid::parse_str(&cid) {
                // NotFound is fine — the conversation may already be gone.
                match self.store.conversations().delete(uuid).await {
                    Ok(()) | Err(rustykrab_core::Error::NotFound(_)) => {}
                    Err(e) => {
                        tracing::warn!(
                            job_id = %job_id,
                            conv_id = %cid,
                            "failed to reap conversation for deleted job: {e}"
                        );
                    }
                }
            }
        }

        Ok(serde_json::json!({ "deleted": true, "job_id": job_id }))
    }

    async fn list_runs(
        &self,
        job_id: &str,
        limit: u32,
    ) -> rustykrab_core::Result<serde_json::Value> {
        let runs = self.store.jobs().list_runs(job_id, limit).await?;
        Ok(serde_json::to_value(&runs).expect("Vec<JobRun> is always serializable"))
    }
}

/// Late-binding holder for channel handles.
///
/// The `message` tool is registered alongside the other built-in tools, before
/// any channel is constructed (channels are attached to `AppState` later, and
/// `state.agent.tools` is captured by-value when state is cloned for spawned agent
/// loops). The adapter therefore reads its channels through this shared hub,
/// which is populated in stages as each channel comes up during startup.
#[derive(Default)]
struct ChannelHub {
    telegram: std::sync::RwLock<Option<Arc<TelegramChannel>>>,
    slack: std::sync::RwLock<Option<Arc<SlackChannel>>>,
    signal: std::sync::RwLock<Option<Arc<SignalChannel>>>,
}

impl ChannelHub {
    fn set_telegram(&self, ch: Arc<TelegramChannel>) {
        *self.telegram.write().expect("telegram hub poisoned") = Some(ch);
    }
    fn set_slack(&self, ch: Arc<SlackChannel>) {
        *self.slack.write().expect("slack hub poisoned") = Some(ch);
    }
    fn set_signal(&self, ch: Arc<SignalChannel>) {
        *self.signal.write().expect("signal hub poisoned") = Some(ch);
    }
    fn telegram(&self) -> Option<Arc<TelegramChannel>> {
        self.telegram.read().expect("telegram hub poisoned").clone()
    }
    fn slack(&self) -> Option<Arc<SlackChannel>> {
        self.slack.read().expect("slack hub poisoned").clone()
    }
    fn signal(&self) -> Option<Arc<SignalChannel>> {
        self.signal.read().expect("signal hub poisoned").clone()
    }
}

/// Adapter bridging the persistent channel handles to the [`MessageBackend`]
/// trait so the `message` tool can deliver to Telegram, Slack, or Signal
/// without resorting to shell `curl` (which is sandbox-restricted and would
/// also bypass the channel allowlist / retry / chunking logic).
/// The work tools' backend, bound once the controller exists. The local
/// worker is built before the controller, because the controller takes its
/// worker list at construction, and the tools that worker runs need the
/// controller as their backend; this breaks the cycle. Unbound calls fail
/// closed.
#[derive(Default)]
struct DeferredWorkBackend {
    inner: std::sync::OnceLock<Arc<dyn rustykrab_tools::WorkBackend>>,
}

impl DeferredWorkBackend {
    fn bind(&self, backend: Arc<dyn rustykrab_tools::WorkBackend>) {
        let _ = self.inner.set(backend);
    }

    fn bound(&self) -> rustykrab_core::Result<&Arc<dyn rustykrab_tools::WorkBackend>> {
        self.inner.get().ok_or_else(|| {
            rustykrab_core::Error::Internal("the work backend is not bound yet".into())
        })
    }
}

#[async_trait::async_trait]
impl rustykrab_tools::WorkBackend for DeferredWorkBackend {
    async fn comment(
        &self,
        item: &str,
        text: &str,
        provenance: rustykrab_tools::work_backend::Provenance,
    ) -> rustykrab_core::Result<rustykrab_core::work::WorkEvent> {
        self.bound()?.comment(item, text, provenance).await
    }
    async fn discussion(
        &self,
        item: &str,
        offset: usize,
        limit: usize,
        principal: &rustykrab_tools::work_backend::Principal,
    ) -> rustykrab_core::Result<rustykrab_tools::work_discuss::WorkDiscussion> {
        self.bound()?
            .discussion(item, offset, limit, principal)
            .await
    }

    async fn file(
        &self,
        draft: rustykrab_core::work::WorkItemDraft,
        provenance: rustykrab_tools::Provenance,
    ) -> rustykrab_core::Result<rustykrab_core::work::PlanOutcome> {
        self.bound()?.file(draft, provenance).await
    }

    async fn status(
        &self,
        query: rustykrab_tools::StatusQuery,
        principal: &rustykrab_tools::Principal,
    ) -> rustykrab_core::Result<Vec<rustykrab_tools::WorkStatusView>> {
        self.bound()?.status(query, principal).await
    }

    async fn report(
        &self,
        item: rustykrab_core::work::WorkItemId,
        report: rustykrab_core::work::ResultReport,
        provenance: rustykrab_tools::Provenance,
    ) -> rustykrab_core::Result<()> {
        self.bound()?.report(item, report, provenance).await
    }

    fn tool_state(&self, name: &str) -> rustykrab_tools::ToolState {
        self.inner
            .get()
            .map(|b| b.tool_state(name))
            .unwrap_or(rustykrab_tools::ToolState::Unknown)
    }

    fn mcp_server_configured(&self, name: &str) -> bool {
        self.inner
            .get()
            .map(|b| b.mcp_server_configured(name))
            .unwrap_or(false)
    }

    // Phase 4: the planner's `work_plan` and a worker's typed questions.
    async fn plan(
        &self,
        plan: rustykrab_core::work::WorkPlan,
        provenance: rustykrab_tools::Provenance,
    ) -> rustykrab_core::Result<rustykrab_core::work::PlanOutcome> {
        self.bound()?.plan(plan, provenance).await
    }

    async fn ask(
        &self,
        item: rustykrab_core::work::WorkItemId,
        request: rustykrab_tools::AskRequest,
        provenance: rustykrab_tools::Provenance,
    ) -> rustykrab_core::Result<rustykrab_tools::AskOutcome> {
        self.bound()?.ask(item, request, provenance).await
    }

    async fn request_capability(
        &self,
        item: rustykrab_core::work::WorkItemId,
        request: rustykrab_tools::CapabilityAsk,
        provenance: rustykrab_tools::Provenance,
    ) -> rustykrab_core::Result<rustykrab_tools::AskOutcome> {
        self.bound()?
            .request_capability(item, request, provenance)
            .await
    }
}

/// The controller's view of the host's tool registry (plan section 7,
/// scenario 11). A tool every conversation starts with active (the
/// active-tools seed) is `Loaded`; any other registered tool is
/// `RegisteredUnloaded`, so a `work_file` outside a session answers "load
/// it" instead of filing work the caller could do itself, and the ladder
/// knows the tool exists. An MCP server counts as configured when it is
/// named in `RUSTYKRAB_MCP_SERVERS` (connected or not) or its tools are
/// registered. Filled once the registry is final, after the stub switch.
/// whatever path it was stored (`credentials`, refreshed by
/// `work_channel::refresh_credentials`): `on_credential` triggers fire and
/// an item parked on it wakes.
#[derive(Default)]
struct RegistryCatalog {
    inner: std::sync::RwLock<rustykrab_control::controller::StaticCatalog>,
    credentials: Arc<rustykrab_control::controller::StoredCredentials>,
}

impl RegistryCatalog {
    fn fill(&self, tools: &[Arc<dyn rustykrab_core::Tool>], seed: &[String]) {
        let catalog = rustykrab_control::controller::StaticCatalog {
            tools: tools
                .iter()
                .map(|t| {
                    let state = if seed.iter().any(|s| s == t.name()) {
                        rustykrab_tools::ToolState::Loaded
                    } else {
                        rustykrab_tools::ToolState::RegisteredUnloaded
                    };
                    (t.name().to_string(), state)
                })
                .collect(),
            // Every server the host is configured with, connected or not,
            // and every server whose tools registered; tool names carry the
            // server lowercased, so both are kept lowercased.
            mcp_servers: tools
                .iter()
                .filter_map(|t| {
                    let rest = t.name().strip_prefix("mcp__")?;
                    rest.split_once("__").map(|(server, _)| server.to_string())
                })
                .chain(rustykrab_tools::configured_mcp_servers())
                .map(|server| server.to_lowercase())
                .collect(),
            credentials: HashSet::new(),
        };
        *self.inner.write().unwrap_or_else(|e| e.into_inner()) = catalog;
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, rustykrab_control::controller::StaticCatalog> {
        self.inner.read().unwrap_or_else(|e| e.into_inner())
    }
}

impl rustykrab_control::controller::ToolCatalog for RegistryCatalog {
    fn tool_state(&self, name: &str) -> rustykrab_tools::ToolState {
        rustykrab_control::controller::ToolCatalog::tool_state(&*self.read(), name)
    }

    fn mcp_server_configured(&self, name: &str) -> bool {
        rustykrab_control::controller::ToolCatalog::mcp_server_configured(
            &*self.read(),
            &name.to_lowercase(),
        )
    }

    fn credential_available(&self, name: &str) -> bool {
        self.credentials.available(name)
    }
}

struct MessageAdapter {
    hub: Arc<ChannelHub>,
}

#[async_trait::async_trait]
impl MessageBackend for MessageAdapter {
    async fn send_message(
        &self,
        channel: &str,
        text: &str,
        chat_id: Option<&str>,
        thread_id: Option<&str>,
    ) -> rustykrab_core::Result<serde_json::Value> {
        match channel {
            "telegram" => {
                let tg = self.hub.telegram().ok_or_else(|| {
                    rustykrab_core::Error::ToolExecution(
                        "telegram channel is not configured (set TELEGRAM_BOT_TOKEN)".into(),
                    )
                })?;
                let cid = chat_id.ok_or_else(|| {
                    rustykrab_core::Error::ToolExecution(
                        "telegram requires chat_id (numeric)".into(),
                    )
                })?;
                let chat_id_num = cid.parse::<i64>().map_err(|_| {
                    rustykrab_core::Error::ToolExecution(
                        format!("invalid telegram chat_id '{cid}': must be numeric").into(),
                    )
                })?;
                let thread = thread_id.and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
                tg.send_text(chat_id_num, text, thread)
                    .await
                    .map_err(|e| rustykrab_core::Error::ToolExecution(e.to_string().into()))?;
                Ok(serde_json::json!({ "delivered": "telegram", "chat_id": cid }))
            }
            "slack" => {
                let sl = self.hub.slack().ok_or_else(|| {
                    rustykrab_core::Error::ToolExecution(
                        "slack channel is not configured (set SLACK_BOT_TOKEN/SLACK_APP_TOKEN)"
                            .into(),
                    )
                })?;
                let cid = chat_id.ok_or_else(|| {
                    rustykrab_core::Error::ToolExecution(
                        "slack requires chat_id (channel id, e.g. 'Cxxxxx')".into(),
                    )
                })?;
                let ts = sl
                    .send_text(cid, text, thread_id)
                    .await
                    .map_err(|e| rustykrab_core::Error::ToolExecution(e.to_string().into()))?;
                Ok(serde_json::json!({ "delivered": "slack", "channel": cid, "ts": ts }))
            }
            "signal" => {
                let sig = self.hub.signal().ok_or_else(|| {
                    rustykrab_core::Error::ToolExecution(
                        "signal channel is not configured (set SIGNAL_ACCOUNT)".into(),
                    )
                })?;
                let recipient = chat_id.ok_or_else(|| {
                    rustykrab_core::Error::ToolExecution(
                        "signal requires chat_id (E.164 phone number)".into(),
                    )
                })?;
                sig.send_text(recipient, text)
                    .await
                    .map_err(|e| rustykrab_core::Error::ToolExecution(e.to_string().into()))?;
                Ok(serde_json::json!({ "delivered": "signal", "recipient": recipient }))
            }
            "webchat" => Err(rustykrab_core::Error::ToolExecution(
                "webchat send is per-session and not routable through the message tool; \
                 produce a normal assistant message instead"
                    .into(),
            )),
            other => Err(rustykrab_core::Error::ToolExecution(
                format!("unknown channel '{other}' (supported: telegram, slack, signal)").into(),
            )),
        }
    }
}

/// Build the model handle used to decide what to remember, or `None` to
/// leave distillation off.
///
/// Same model, same base URL, same `num_ctx` as the agent's own provider —
/// only `think` differs. That matters twice over: a `num_ctx` switch costs a
/// model reload and a full re-prefill, and thinking turns a sub-second
/// classification into a multi-second one. Measured on gemma4:26b with
/// thinking off: 0.4s for a message carrying nothing, 2.6s for one carrying
/// two facts.
///
/// Only wired for Ollama today. Other providers get `None` rather than a
/// silently thinking distiller, because there is no per-call way to ask them
/// for the cheap behaviour and a slow one on the inbound path is worse than
/// none.
async fn build_distiller(
    provider_name: &str,
) -> Option<std::sync::Arc<dyn rustykrab_core::model::ModelProvider>> {
    let off = matches!(
        std::env::var("RUSTYKRAB_DISTILL")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "off" | "0" | "false" | "no"
    );
    if off {
        tracing::info!("memory distillation disabled (RUSTYKRAB_DISTILL)");
        return None;
    }
    if provider_name != "ollama" {
        tracing::info!(
            provider = provider_name,
            "memory distillation off: only the Ollama provider can be asked not to think"
        );
        return None;
    }

    let model = std::env::var("OLLAMA_MODEL").unwrap_or_else(|_| "gemma4:26b".to_string());
    let base_url =
        std::env::var("OLLAMA_BASE_URL").unwrap_or_else(|_| "http://localhost:11434".to_string());
    // The distiller never thinks, whatever the model's entry says.
    let config = rustykrab_providers::OllamaConfig {
        think: Some(false),
        ..rustykrab_agent::local_model::installed()
            .for_model(&model)
            .ollama_config(rustykrab_providers::OllamaConfig::default())
    };
    let p = rustykrab_providers::OllamaProvider::new(model.clone())
        .with_base_url(base_url)
        .with_config(config)
        .with_detected_context_window()
        .await;
    tracing::info!(
        %model,
        num_ctx = ?p.num_ctx(),
        think = p.resolved_think(),
        "memory distiller ready"
    );
    Some(std::sync::Arc::new(p))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // --- TLS crypto provider (must be set before any rustls usage) ---
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("Failed to install rustls crypto provider");

    // A native agent's MCP server, started by the agent itself: stdout is
    // its protocol, so it starts before any logging, and it touches no
    // data directory.
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("mcp-bridge") {
        return mcp_bridge::run(&args[2..]).await;
    }
    // Reads one session file and prints: no data directory either.
    if args.get(1).map(String::as_str) == Some("transcript") {
        return transcript_cmd::run(&args[2..]);
    }

    // --- Data directory ---
    // RUSTYKRAB_DATA_DIR overrides the OS default so tests and the E2E
    // harness can boot on a throwaway directory.
    let data_dir = std::env::var_os("RUSTYKRAB_DATA_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            dirs::data_local_dir()
                .unwrap_or_else(|| std::path::PathBuf::from("."))
                .join("rustykrab")
        });
    std::fs::create_dir_all(&data_dir)?;

    // --- Logging: stdout + rolling file ---
    let log_dir = data_dir.join("logs");
    std::fs::create_dir_all(&log_dir)?;

    let file_appender = tracing_appender::rolling::daily(&log_dir, "rustykrab.log");
    let (non_blocking, _guard) = tracing_appender::non_blocking(file_appender);

    // Default to `info` when RUST_LOG is unset so verbosity doesn't silently
    // depend on the environment; RUST_LOG still overrides as before.
    let env_filter = EnvFilter::builder()
        .with_default_directive(tracing_subscriber::filter::LevelFilter::INFO.into())
        .from_env_lossy();

    // The stdout layer is only active on a terminal (interactive runs) or
    // when forced via RUSTYKRAB_LOG_STDOUT=1 — otherwise every event would
    // be formatted twice (stdout + rolling file) for no reader. Setting
    // RUSTYKRAB_LOG_STDOUT=0 disables it even on a TTY. The rolling file
    // layer is always active.
    let stdout_log_enabled = match std::env::var("RUSTYKRAB_LOG_STDOUT") {
        Ok(v) => matches!(v.trim(), "1" | "true" | "TRUE" | "True"),
        Err(_) => std::io::IsTerminal::is_terminal(&std::io::stdout()),
    };

    tracing_subscriber::registry()
        .with(env_filter)
        .with(stdout_log_enabled.then(|| fmt::layer().with_writer(std::io::stdout)))
        .with(fmt::layer().with_writer(non_blocking).with_ansi(false))
        .init();

    // Optional prompt log (env-gated). Hold the guard for the process
    // lifetime so the non-blocking worker keeps draining.
    let _prompt_log_guard = prompt_log::init(&log_dir);

    tracing::info!("rustykrab {}", version_string());

    // --- CLI subcommands ---
    if args.len() >= 2 && (args[1] == "--version" || args[1] == "-V") {
        println!("rustykrab {}", version_string());
        return Ok(());
    }
    if args.len() >= 2 && args[1] == "consolidate" {
        return consolidate::run(&args[2..]).await;
    }
    if args.len() >= 2 && args[1] == "skill" {
        return handle_skill_subcommand(&data_dir, &args[2..]);
    }
    if args.len() >= 2 && args[1] == "keychain" {
        return handle_keychain_subcommand(&data_dir, &args[2..]).await;
    }
    if args.len() >= 2 && args[1] == "chat" {
        return chat::run(&data_dir, &args[2..]).await;
    }
    if args.len() >= 2 && args[1] == "dream" {
        return handle_dream_subcommand(&data_dir, &args[2..]).await;
    }
    if args.len() >= 2 && args[1] == "pair" {
        return handle_pair_subcommand(&data_dir).await;
    }
    if args.len() >= 2 && args[1] == "work" {
        return work_cmd::run(&data_dir, &args[2..]).await;
    }
    if args.len() >= 2 && (args[1] == "workers" || args[1] == "worker") {
        return worker_cmd::run(&data_dir, &args[1..]).await;
    }
    if args.len() >= 2 && args[1] == "models" {
        return models_cmd::run(&data_dir);
    }
    if args.len() >= 2 && args[1] == "monitor" {
        return monitor_cmd::run(&data_dir, &args[2..]).await;
    }
    if args.len() >= 2 && args[1] == "update" {
        return update_cmd::run(&data_dir, &args[2..]).await;
    }

    if args.len() >= 2 && matches!(args[1].as_str(), "questions" | "answer" | "judgment") {
        return ask_cmd::run(&data_dir, &args[1], &args[2..]).await;
    }
    // An unrecognized subcommand must not silently fall through to
    // "start the daemon" — a typo would boot a full agent instead of
    // reporting the mistake.
    if let Some(unknown) = args.get(1).filter(|a| !a.starts_with('-')) {
        eprintln!("unknown subcommand '{unknown}'");
        eprintln!("subcommands: skill, keychain, chat, dream, pair, work, workers, worker, models, update, monitor, questions, answer, judgment, consolidate, transcript, mcp-bridge");
        eprintln!("run with no arguments to start the daemon");
        std::process::exit(2);
    }

    // --- Harness profile ---
    // Load from file or use a preset. Supported: default, coding, research, creative
    let (mut profile, profile_context_tokens, pinned_profile_fields) =
        load_harness_profile(&data_dir)?;
    tracing::info!(profile = %profile.name, "harness profile loaded");

    // --- Local models ---
    // One configuration per local model (`<data>/models.toml`): the window
    // every request pins, the compaction budget and ceiling, and the
    // model's compaction policy. Installed once so every harness built for
    // a local provider resolves the same settings.
    let local_models =
        rustykrab_agent::LocalModels::load(&data_dir).map_err(|e| anyhow::anyhow!(e))?;
    for (name, model) in local_models.entries() {
        tracing::info!(
            model = name,
            context_window = model.context_window,
            output_tokens = model.output_tokens,
            compaction_strategy = model.compaction_strategy.name(),
            source = ?local_models.source(),
            "local model configured"
        );
    }
    let retired = models_cmd::retired_settings_in_env();
    if !retired.is_empty() {
        tracing::warn!(
            settings = ?retired,
            "these settings are no longer read; set a local model's window and harness in models.toml"
        );
    }
    rustykrab_agent::local_model::install(local_models.clone());

    // --- Master key for credential encryption ---
    // On macOS: stored in the Data Protection Keychain (loaded after first
    // unlock, no password prompt).
    // On Linux/Docker: must be supplied via RUSTYKRAB_MASTER_KEY — see the
    // "Linux / Docker setup" section of the README. The daemon refuses to
    // start without it rather than risk an ephemeral key that would leave
    // previously-stored secrets unrecoverable.
    let master_key = match rustykrab_store::keychain::resolve_master_key() {
        Ok(key) => key,
        Err(e) => {
            eprintln!();
            eprintln!("ERROR: {e}");
            eprintln!();
            std::process::exit(1);
        }
    };

    // How long after one press the next payment claim is refused, across
    // every conversation. "How fast is too fast to be spending" belongs to
    // the household, not to the code; `0` turns the throttle off. An
    // unparseable value keeps the default rather than failing startup — the
    // safe direction, since the default is the stricter one.
    let pay_cooldown = match std::env::var("RUSTYKRAB_PAYMENT_COOLDOWN_SECS") {
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(secs) => std::time::Duration::from_secs(secs),
            Err(_) => {
                tracing::warn!(
                    value = %raw,
                    "RUSTYKRAB_PAYMENT_COOLDOWN_SECS is not a whole number of seconds; \
                     keeping the default payment cooldown"
                );
                rustykrab_store::DEFAULT_PAY_COOLDOWN
            }
        },
        Err(_) => rustykrab_store::DEFAULT_PAY_COOLDOWN,
    };
    if pay_cooldown.is_zero() {
        tracing::warn!(
            "payment cooldown disabled (RUSTYKRAB_PAYMENT_COOLDOWN_SECS=0) — \
             approvals can be spent back to back"
        );
    }

    // How far back a payment counts as a repeat of one being filed now.
    // Read in hours because that is the unit the decision is made in — "the
    // same thing twice in a day is a mistake" — and, like the cooldown, an
    // unparseable value keeps the stricter default rather than failing
    // startup. `0` turns the duplicate hold off entirely.
    let duplicate_window_ms = match std::env::var("RUSTYKRAB_PAYMENT_DUPLICATE_WINDOW_HOURS") {
        Ok(raw) => match raw.trim().parse::<i64>() {
            Ok(hours) if hours >= 0 => hours.saturating_mul(60 * 60 * 1000),
            _ => {
                tracing::warn!(
                    value = %raw,
                    "RUSTYKRAB_PAYMENT_DUPLICATE_WINDOW_HOURS is not a whole number of hours; \
                     keeping the default duplicate window"
                );
                rustykrab_store::DEFAULT_DUPLICATE_WINDOW_MS
            }
        },
        Err(_) => rustykrab_store::DEFAULT_DUPLICATE_WINDOW_MS,
    };
    if duplicate_window_ms == 0 {
        tracing::warn!(
            "duplicate payment hold disabled (RUSTYKRAB_PAYMENT_DUPLICATE_WINDOW_HOURS=0) — \
             the agent can pay the same site the same amount twice without being stopped"
        );
    }

    let store = rustykrab_store::Store::open(data_dir.join("db"), master_key)?
        .with_credential_backend(credential_backend_from_env())
        .with_pay_cooldown(pay_cooldown)
        .with_duplicate_window_ms(duplicate_window_ms);

    // --- Validate required secrets (central registry) ---
    // Every credential the app needs is declared in `registry::REGISTRY`.
    // Required secrets that cannot be resolved from any source (env var,
    // OS keychain, or encrypted store) cause a hard startup failure.
    {
        let missing = rustykrab_store::registry::validate(&store.secrets()).await;
        let required_missing: Vec<_> = missing.iter().filter(|m| m.spec.required).collect();

        if !required_missing.is_empty() {
            eprintln!();
            eprintln!("ERROR: required secrets are missing — the application cannot start.");
            eprintln!();
            for m in &required_missing {
                eprintln!("  {} ({})", m.spec.description, m.spec.store_name);
                eprintln!("    Set via one of:");
                eprintln!("      env var:    export {}=<value>", m.spec.env_var);
                if cfg!(target_os = "macos") {
                    eprintln!(
                        "      keychain:   rustykrab-cli keychain set {} <value>",
                        m.spec.keychain_account
                    );
                }
                eprintln!(
                    "      store:      credential_write(action='set', name='{}', value='...')",
                    m.spec.store_name
                );
                eprintln!();
            }
            eprintln!("Tip: run `scripts/setup-secrets.sh` to store all required secrets at once.");
            std::process::exit(1);
        }

        // Warn about optional secrets that are absent.
        for m in missing.iter().filter(|m| !m.spec.required) {
            tracing::warn!(
                secret = m.spec.store_name,
                "optional secret '{}' not found — some features may be unavailable",
                m.spec.description,
            );
        }
    }

    // --- APNs push (optional) ---
    // Only the non-secret settings come from the environment. The signing
    // key is resolved on first use, not here: it is a credential, so it
    // can be stored from the app or the CLI while the daemon is running,
    // and rotating it does not need a restart.
    let push_notifier: Option<std::sync::Arc<dyn rustykrab_store::RequestNotifier>> =
        rustykrab_gateway::ApnsConfig::from_env().map(|config| {
            tracing::info!(
                topic = %config.topic,
                environment = ?config.environment,
                "APNs push configured (key resolved on first notification)"
            );
            std::sync::Arc::new(rustykrab_gateway::PushNotifier::new(
                config,
                store.secrets(),
                store.devices(),
            )) as std::sync::Arc<dyn rustykrab_store::RequestNotifier>
        });

    // Both halves of the credential loop go through one notifier: filing
    // tells the user, fulfilling wakes the agent. It is attached
    // unconditionally now — the wake half does not depend on APNs being
    // configured, and gating on it would silently disable resume on any
    // deployment without push.
    //
    // The task queue does not exist yet (it needs `state`, built below),
    // so it arrives later through this cell.
    let wake_queue: Arc<std::sync::OnceLock<task_queue::TaskQueue>> =
        Arc::new(std::sync::OnceLock::new());
    let store = store.with_request_notifier(Arc::new(CredentialNotifier {
        push: push_notifier,
        queue: wake_queue.clone(),
    }));

    // --- Auth token ---
    // Resolution order (via registry):
    // 1. Environment variable (CI, Docker, explicit override)
    // 2. OS credential store (persists across restarts without env var)
    // 3. Encrypted local SecretStore
    // 4. Generate a new token and persist it in Keychain + SecretStore
    let auth_token = resolve_auth_token(&store).await;

    // --- MCP connector (remote MCP servers as native tools) ---
    // Kicked off now so per-server connection latency overlaps with the
    // rest of startup (provider detection, memory init, skill loading);
    // joined below at tool-registration time. Per-server connect failures
    // are logged inside and never block startup.
    let mcp_tools_task = {
        let secrets = store.secrets();
        tokio::spawn(async move { rustykrab_tools::mcp_connector_tools(&secrets).await })
    };

    // --- Model provider ---
    let provider_name =
        std::env::var("RUSTYKRAB_PROVIDER").unwrap_or_else(|_| "anthropic".to_string());
    let provider_name = provider_name.trim().to_lowercase();
    let provider: Arc<dyn ModelProvider> = match provider_name.as_str() {
        // Deterministic replay provider for the E2E harness — no model,
        // no network. Requires RUSTYKRAB_SCRIPT_PATH; refuses to start
        // without it rather than silently answering every turn with the
        // default text.
        "scripted" => {
            let path = std::env::var("RUSTYKRAB_SCRIPT_PATH").unwrap_or_else(|_| {
                eprintln!("ERROR: RUSTYKRAB_PROVIDER=scripted requires RUSTYKRAB_SCRIPT_PATH");
                std::process::exit(1);
            });
            let path = std::path::PathBuf::from(path);
            tracing::warn!(
                path = %path.display(),
                "RUSTYKRAB_PROVIDER=scripted — replaying a fixed script instead of \
                 calling a model. This is the E2E harness provider and must never \
                 be set on a real deployment."
            );
            let p = rustykrab_providers::ScriptedProvider::from_path(&path)?;
            Arc::new(p)
        }
        "claude-cli" => {
            let command = std::env::var_os("RUSTYKRAB_CLAUDE_COMMAND")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| "claude".into());
            let config_dir =
                std::env::var_os("RUSTYKRAB_CLAUDE_CONFIG_DIR").map(std::path::PathBuf::from);
            let model = std::env::var("RUSTYKRAB_CLAUDE_MODEL").unwrap_or_else(|_| "sonnet".into());
            let timeout = std::time::Duration::from_secs(
                env_parse::<u64>("RUSTYKRAB_CLAUDE_TIMEOUT_SECS").unwrap_or(900),
            );
            let budget = env_parse::<usize>("RUSTYKRAB_CLAUDE_INPUT_BUDGET").unwrap_or(100_000);
            tracing::info!(%model, "using Claude CLI with a Max subscription login and no API billing");
            Arc::new(rustykrab_providers::ClaudeCliProvider::new(
                command,
                config_dir,
                model,
                data_dir.join("claude-turns"),
                timeout,
                budget,
            ))
        }
        "ollama" => {
            let model = std::env::var("OLLAMA_MODEL").unwrap_or_else(|_| "gemma4:26b".to_string());
            let base_url = std::env::var("OLLAMA_BASE_URL")
                .unwrap_or_else(|_| "http://localhost:11434".to_string());
            let config = local_models
                .for_model(&model)
                .ollama_config(rustykrab_providers::OllamaConfig::default());
            tracing::info!(
                %model,
                %base_url,
                num_ctx = ?config.num_ctx,
                keep_alive = ?config.keep_alive,
                "using Ollama provider (window and keep_alive from models.toml)"
            );
            let p = rustykrab_providers::OllamaProvider::new(model)
                .with_base_url(base_url)
                .with_config(config)
                .with_detected_context_window()
                .await;
            tracing::info!(
                num_ctx = ?p.num_ctx(),
                effective_ctx = ?p.effective_ctx(),
                keep_alive = ?p.keep_alive(),
                think = p.resolved_think(),
                "Ollama client-side context settings"
            );
            Arc::new(p)
        }
        // Any server exposing an OpenAI-compatible /v1/chat/completions API:
        // llama-server, mistral.rs, vllm-mlx, mlx_lm.server, LM Studio's
        // headless daemon, exo, or a hosted OpenAI-compatible endpoint. The
        // aliases exist so logs and error messages name the actual backend;
        // they behave identically otherwise.
        "openai" | "openai-compat" | "llama-server" | "llamacpp" | "mistralrs" | "lmstudio"
        | "mlx" | "exo" | "vllm" => {
            let model = std::env::var("OPENAI_MODEL").unwrap_or_else(|_| "local-model".to_string());
            let base_url = std::env::var("OPENAI_BASE_URL")
                .unwrap_or_else(|_| "http://localhost:8080".to_string());

            let mut config = rustykrab_providers::OpenAiConfig::default();
            if let Some(t) = env_parse::<f32>("OPENAI_TEMPERATURE") {
                config.temperature = t;
            }
            if let Some(m) = env_parse::<u32>("OPENAI_MAX_TOKENS") {
                config.max_tokens = m;
            }
            // Escape hatch for servers that reject `stream_options`.
            if let Ok(v) = std::env::var("OPENAI_INCLUDE_USAGE") {
                config.include_usage = !matches!(v.trim(), "0" | "false" | "no");
            }

            tracing::info!(%model, %base_url, provider = %provider_name, "using OpenAI-compatible provider");
            let local_tag = model.clone();
            let mut p = rustykrab_providers::OpenAiProvider::new(model)
                .with_base_url(base_url)
                .with_provider_name(provider_name.clone())
                .with_config(config);
            // Optional — most local servers ignore it.
            if let Ok(key) = std::env::var("OPENAI_API_KEY") {
                p = p.with_api_key(key);
            }
            // A server on this machine runs a local model: its output
            // allowance and any sampling its models.toml entry names apply.
            if p.local_model_tag().is_some() {
                let local = local_models.for_model(&local_tag);
                let mut config = p.config().clone();
                config.max_tokens = local.output_tokens;
                if let Some(t) = local.temperature {
                    config.temperature = t;
                }
                p = p.with_config(config);
            }
            Arc::new(p)
        }
        _ => {
            let api_key = resolve_api_key(&store).await;
            let model = std::env::var("ANTHROPIC_MODEL")
                .unwrap_or_else(|_| "claude-sonnet-4-20250514".to_string());
            tracing::info!(%model, "using Anthropic provider");
            let p = rustykrab_providers::AnthropicProvider::new(api_key).with_model(model);
            Arc::new(p)
        }
    };

    // Override the harness profile's context budget with a
    // provider-aware default, or the RUSTYKRAB_MAX_CONTEXT_TOKENS env
    // var if set. Cloud models ship with large windows (Claude at 200k);
    // local Ollama deployments on consumer hardware can't chew through
    // anywhere near that before the HTTP timeout fires, so default to
    // 32k for Ollama and keep the 128k default for everything else.
    //
    // A local model's budget is its window, from models.toml: the same
    // number its requests pin, so the two can no longer disagree. A hosted
    // model keeps the provider-aware default or RUSTYKRAB_MAX_CONTEXT_TOKENS.
    match rustykrab_agent::local_model::for_provider(provider.as_ref()) {
        Some(local) => {
            let mut overridden: Vec<&str> = MODEL_OWNED_HARNESS_KEYS
                .into_iter()
                .filter(|key| pinned_profile_fields.iter().any(|named| named == key))
                .collect();
            if positive_env("RUSTYKRAB_MAX_CONTEXT_TOKENS").is_some() {
                overridden.push("RUSTYKRAB_MAX_CONTEXT_TOKENS");
            }
            if !overridden.is_empty() {
                tracing::warn!(
                    settings = %overridden.join(", "),
                    "these do not apply to a local model; its models.toml entry sets them"
                );
            }
            local.apply_to(&mut profile);
        }
        None => {
            profile.max_context_tokens =
                resolve_max_context_tokens(&provider_name, profile_context_tokens);
        }
    }
    tracing::info!(
        max_context_tokens = profile.max_context_tokens,
        compaction_context_ceiling = profile.compaction_context_ceiling,
        compaction_expand_ctx = ?profile.compaction_expand_ctx,
        provider = %provider_name,
        "compaction context budget configured"
    );

    // A second handle on the same model, with thinking off, used to decide
    // what an inbound message is worth remembering. See
    // `AgentContext::distiller` for why it cannot just be `provider`.
    let distiller = build_distiller(&provider_name).await;

    // --- Skills directory (needed by skill tools and skill loader) ---
    let skills_dir = data_dir.join("skills");
    std::fs::create_dir_all(&skills_dir)?;

    // --- Soul file (default location, overridable via RUSTYKRAB_SOUL_PATH) ---
    if std::env::var_os(rustykrab_skills::prompt::SOUL_PATH_ENV).is_none() {
        let soul_path = data_dir.join("soul.md");
        std::env::set_var(rustykrab_skills::prompt::SOUL_PATH_ENV, &soul_path);
        tracing::info!(
            path = %soul_path.display(),
            "soul path defaulted (set RUSTYKRAB_SOUL_PATH to override)"
        );
    }
    // Seed the soul file if the configured path doesn't exist yet. Without
    // this, the prompt loader silently falls back to the baked-in default
    // and the operator has no visible file to edit. We only write when the
    // file is missing — never overwrite a populated soul.
    if let Some(path) = std::env::var_os(rustykrab_skills::prompt::SOUL_PATH_ENV) {
        let soul_path = std::path::PathBuf::from(path);
        if !soul_path.exists() {
            if let Some(parent) = soul_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            match std::fs::write(
                &soul_path,
                rustykrab_skills::prompt::default_soul_template(),
            ) {
                Ok(()) => tracing::info!(
                    path = %soul_path.display(),
                    "seeded soul.md with default template — edit to customize"
                ),
                Err(e) => tracing::warn!(
                    path = %soul_path.display(),
                    error = %e,
                    "could not seed soul.md — will use baked-in default at runtime"
                ),
            }
        }
    }

    // --- Memory system (hybrid retrieval: vector + BM25 + temporal + graph) ---
    let memory_db_path = data_dir.join("memory.db");
    let memory_storage = Arc::new(
        SqliteMemoryStorage::open(&memory_db_path).expect("failed to open memory database"),
    );
    // RUSTYKRAB_MODEL_CACHE_DIR lets several data dirs (the E2E harness's
    // throwaway boots) share one embedding-model download.
    let model_cache_dir = std::env::var_os("RUSTYKRAB_MODEL_CACHE_DIR")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| data_dir.join("models"));
    std::fs::create_dir_all(&model_cache_dir)?;
    // Lazy: ONNX Runtime init (and a ~275MB model download on first run)
    // happens off-thread on the first embed() call instead of blocking
    // boot. Init failures surface as clear errors from the first
    // embedding operation.
    #[cfg(feature = "embeddings")]
    let embedder = Arc::new(LazyFastEmbedder::new(model_cache_dir));
    // Without the `embeddings` feature there is no ONNX runtime; a
    // deterministic hash embedder (same 768 dims as Nomic-embed-text-v1.5)
    // keeps the memory system functional for tests and sandboxed builds.
    #[cfg(not(feature = "embeddings"))]
    let embedder = {
        let _ = &model_cache_dir;
        Arc::new(HashEmbedder::new(768))
    };
    let memory_system = Arc::new(MemorySystem::new(
        MemoryConfig::default(),
        memory_storage,
        embedder,
    ));

    // Persist agent_id so memories survive restarts. Stored as a simple
    // file in the data directory; created once on first run.
    let agent_id_path = data_dir.join("agent_id");
    let agent_id = if agent_id_path.exists() {
        let raw = std::fs::read_to_string(&agent_id_path)?;
        Uuid::parse_str(raw.trim()).unwrap_or_else(|_| {
            tracing::warn!("corrupt agent_id file, generating new ID");
            let id = Uuid::new_v4();
            let _ = std::fs::write(&agent_id_path, id.to_string());
            id
        })
    } else {
        let id = Uuid::new_v4();
        std::fs::write(&agent_id_path, id.to_string())?;
        tracing::info!(%id, "generated new persistent agent_id");
        id
    };

    // Scope for memory writes made outside any conversation — a background
    // task, or a tool invoked with no runner context. A write made while
    // serving a turn is scoped to that conversation instead.
    let fallback_memory_scope = Uuid::new_v4();

    // Rebuild FTS5 index from persisted memories (idempotent). Runs in the
    // background so a large corpus doesn't delay gateway bind; the handle
    // is pushed into `infra_handles` below for graceful shutdown.
    let index_rebuild_handle = {
        let system = Arc::clone(&memory_system);
        tokio::spawn(async move {
            match system.rebuild_indexes(agent_id).await {
                Ok(indexed) => {
                    if indexed > 0 {
                        tracing::info!(indexed, "FTS5 index rebuilt from stored memories");
                    }
                }
                Err(e) => tracing::error!(error = %e, "FTS5 index rebuild failed"),
            }
        })
    };

    // Outcome instrumentation (see DREAMING.md). Observational only: the
    // memory backend records which memories it surfaces, and a completed
    // run credits its outcome to them. Opt-in, off by default.
    let outcome_capture_enabled = std::env::var("RUSTYKRAB_OUTCOME_CAPTURE")
        .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "True"))
        .unwrap_or(false);
    let retrieval_log = rustykrab_core::retrieval_log::RetrievalLog::new();
    let activity_tracker = rustykrab_core::activity::ActivityTracker::new();

    // `HybridMemoryBackend` implements `MemoryBackend` itself now, so there is
    // nothing left for the binary to bridge.
    let memory_backend: Arc<dyn MemoryBackend> = Arc::new(
        HybridMemoryBackend::new(Arc::clone(&memory_system), agent_id, fallback_memory_scope)
            .with_retrieval_log(retrieval_log.clone()),
    );
    tracing::info!(%agent_id, "memory system initialized");

    // --- Idle lifecycle sweep ---
    // Runs a lifecycle sweep when there is no activity for N minutes.
    // Resets the idle timer on each inbound request (signaled via Notify).
    let activity_signal = Arc::new(tokio::sync::Notify::new());
    let idle_sweep_handle = {
        let system = Arc::clone(&memory_system);
        let activity = Arc::clone(&activity_signal);
        let idle_secs = memory_system.config().sweep_idle_trigger_minutes as u64 * 60;
        tokio::spawn(async move {
            loop {
                let idle = tokio::time::sleep(std::time::Duration::from_secs(idle_secs));
                tokio::select! {
                    _ = idle => {
                        if let Err(e) = system.lifecycle_sweep(agent_id).await {
                            tracing::warn!(error = %e, "idle lifecycle sweep failed");
                        }
                    }
                    _ = activity.notified() => {
                        continue;
                    }
                }
            }
        })
    };

    // --- Video channel (optional, enabled via RUSTYKRAB_VIDEO=true) ---
    let video_enabled = std::env::var("RUSTYKRAB_VIDEO")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);

    let video_channel: Option<Arc<VideoChannel>> = if video_enabled {
        let video_dir = data_dir.join("video");
        std::fs::create_dir_all(&video_dir)?;

        let mut video_config = VideoConfig {
            projects_dir: video_dir,
            ..Default::default()
        };

        // Allow custom npx path via env.
        if let Ok(npx) = std::env::var("RUSTYKRAB_NPX_PATH") {
            video_config.npx_path = npx;
        }

        let channel = Arc::new(VideoChannel::new(video_config));
        tracing::info!("video communication channel enabled");
        Some(channel)
    } else {
        tracing::info!("video channel disabled (set RUSTYKRAB_VIDEO=true to enable)");
        None
    };

    // --- Skill registry (shared by hot-reload tools and the gateway state) ---
    let skill_registry = Arc::new(SkillRegistry::new());
    match rustykrab_skills::load_skills_from_dir(&skills_dir) {
        Ok(loaded) => {
            let count = loaded.len();
            for s in loaded {
                skill_registry.register_md(Arc::new(s));
            }
            if count > 0 {
                tracing::info!(count, "SKILL.md skills loaded");
            }
        }
        Err(e) => tracing::warn!(error = %e, "failed to scan skills directory"),
    }

    // Aggregate startup audit: per-skill satisfaction state with the exact
    // missing requirements. A skill whose `requires.env` or `requires.bins`
    // is unmet at startup is filtered out of every system-prompt catalog
    // and is therefore invisible to the agent — operators need to see
    // that fact loudly at boot rather than wondering why the model never
    // invokes it.
    let all_md = skill_registry.md_skills();
    if !all_md.is_empty() {
        for s in &all_md {
            if s.validation.is_satisfied() {
                tracing::info!(
                    name = %s.frontmatter.name,
                    "skill ready"
                );
            } else {
                tracing::warn!(
                    name = %s.frontmatter.name,
                    missing_env = ?s.validation.missing_env,
                    missing_bins = ?s.validation.missing_bins,
                    "skill UNAVAILABLE — requirements unmet, will be hidden from the agent"
                );
            }
        }
        let satisfied = all_md
            .iter()
            .filter(|s| s.validation.is_satisfied())
            .count();
        tracing::info!(
            total = all_md.len(),
            satisfied,
            unsatisfied = all_md.len() - satisfied,
            "skill registry audit complete"
        );
    }

    // --- Tools ---
    let mut tools = rustykrab_tools::builtin_tools(
        store.secrets(),
        store.guarded_secrets(),
        store.credential_requests(),
        store.payment_requests(),
        store.pending_links(),
    );
    let briefing_vault = std::env::var_os("RUSTYKRAB_BRIEFING_VAULT")
        .map(|path| {
            rustykrab_store::briefing_vault::BriefingVault::open(std::path::PathBuf::from(path))
                .map(Arc::new)
        })
        .transpose()?;
    if let Some(vault) = &briefing_vault {
        tools.retain(|t| t.name() != "obsidian");
        tools.push(Arc::new(
            rustykrab_tools::ObsidianTool::new(store.guarded_secrets())
                .with_managed_vault(vault.clone()),
        ));
    }
    tools.extend(rustykrab_tools::memory_tools(memory_backend.clone()));
    tools.extend(rustykrab_tools::skill_tools(
        skills_dir.clone(),
        Some(skill_registry.clone()),
    ));

    // --- Wiki tool (filesystem-backed interlinked HTML knowledge base) ---
    // Pages live as static HTML under data_dir/wiki and are indexed into the
    // hybrid memory system so they can be recalled semantically later.
    let wiki_dir = data_dir.join("wiki");
    std::fs::create_dir_all(&wiki_dir)?;
    // Cloned rather than moved: the probe registry below needs the
    // same backend to observe what a run committed to memory.
    tools.extend(rustykrab_tools::wiki_tools(
        wiki_dir,
        Arc::clone(&memory_backend),
    ));
    tracing::info!("wiki tool registered");

    // --- Message tool (delivers via Telegram/Slack/Signal) ---
    // Registered up-front with an empty hub; channel handles are stashed into
    // the hub as they're constructed below. This avoids the agent reaching
    // for `exec curl` to talk to the channel APIs.
    let channel_hub = Arc::new(ChannelHub::default());
    let message_backend: Arc<dyn MessageBackend> = Arc::new(MessageAdapter {
        hub: channel_hub.clone(),
    });
    tools.extend(rustykrab_tools::message_tools(message_backend.clone()));
    tracing::info!("message tool registered");

    // --- Cron tool (task scheduling) ---
    let cron_backend: Arc<dyn CronBackend> = Arc::new(CronAdapter {
        store: store.clone(),
    });
    tools.push(Arc::new(rustykrab_tools::CronTool::new(cron_backend)));
    tracing::info!("cron tool registered");

    // --- Video tool (if video channel enabled) ---
    if let Some(ref vc) = video_channel {
        let video_backend: Arc<dyn rustykrab_tools::VideoBackend> =
            Arc::new(rustykrab_tools::VideoChannelAdapter::new(vc.clone()));
        tools.extend(rustykrab_tools::video_tools(video_backend));
        tracing::info!("video tool registered");
    }

    // --- Computer-use tool (opt-in, requires the `computer-use` feature) ---
    // Driving the desktop is the most powerful capability the agent has, so
    // it is gated at four layers: (1) the binary must be built with
    // `--features computer-use`; (2) RUSTYKRAB_COMPUTER_USE must be truthy at
    // runtime; (3) the session must hold `Capability::ComputerUse` (granted
    // below via `with_computer_use_enabled`); and (4) RUSTYKRAB_COMPUTER_USE_READONLY
    // can restrict it to observe-only (screenshot / cursor position). Backend
    // init failures (e.g. no display) are logged and never block startup.
    #[cfg_attr(not(feature = "computer-use"), allow(unused_mut))]
    let mut computer_use_enabled = false;
    #[cfg(feature = "computer-use")]
    if std::env::var("RUSTYKRAB_COMPUTER_USE")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false)
    {
        match computer_backend::EnigoXcapBackend::new() {
            Ok(backend) => {
                let readonly = std::env::var("RUSTYKRAB_COMPUTER_USE_READONLY")
                    .map(|v| v == "true" || v == "1")
                    .unwrap_or(false);
                let backend: Arc<dyn rustykrab_tools::ComputerBackend> = Arc::new(backend);
                let (w, h) = backend.display_size();
                tools.extend(rustykrab_tools::computer_tools(backend, readonly));
                computer_use_enabled = true;
                tracing::info!(
                    width = w,
                    height = h,
                    readonly,
                    "computer-use tool registered"
                );
            }
            Err(e) => {
                tracing::warn!(error = %e, "computer-use enabled but backend init failed; skipping");
            }
        }
    }

    // --- MCP connector tools (join the task started before provider setup) ---
    // Registered before the sub-agent snapshot below so sub-agents also
    // inherit MCP tools. Per-server connect failures are logged inside
    // and never block startup.
    let mcp_tools = mcp_tools_task
        .await
        .map_err(|e| anyhow::anyhow!("MCP connector task panicked: {e}"))?;
    if !mcp_tools.is_empty() {
        tracing::info!(count = mcp_tools.len(), "MCP connector tools registered");
        tools.extend(mcp_tools);
    }

    // --- Log provider status ---
    tracing::info!(provider = provider.name(), "model provider configured");

    // --- Orchestration config (used by RLM module and subagent throttle) ---
    let orchestration_config = load_orchestration_config(&data_dir)?;

    // --- Sub-agent tools (subagents, agents_list, sessions_*) ---
    // Gated behind `RUSTYKRAB_ENABLE_SUBAGENTS=true`. Sub-agents can spawn
    // nested agent loops with the same toolset, which is a real
    // amplification of any prompt-injection blast radius — keep it
    // opt-in. Even when registered, sessions also need
    // `Capability::Subagent` (granted by the gateway via
    // `AppState::subagents_enabled`) before the model can actually call
    // them.
    let agent_definitions = agent_defs::load(&data_dir);
    let subagents_enabled = std::env::var("RUSTYKRAB_ENABLE_SUBAGENTS")
        .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "True"))
        .unwrap_or(false);
    if subagents_enabled {
        // Snapshot the tool list as it stands now so the sub-agent can call
        // every parent tool except the session/subagent meta-tools we are
        // about to add — that prevents a sub-agent from re-spawning itself
        // through the same registry. The per-tool depth guard inside
        // `SubagentsTool` is the second line of defence.
        let agent_registry = Arc::new(agent_defs::subagents(&agent_definitions));
        let subagent_runner: Arc<dyn rustykrab_tools::SessionManager> =
            Arc::new(SubagentRunner::new(
                provider.clone(),
                tools.clone(),
                Arc::new(ProcessSandbox::new()),
                agent_registry,
                orchestration_config.max_concurrent_tasks,
            ));
        tools.extend(rustykrab_tools::session_tools(subagent_runner));
        tracing::info!("subagent tools registered (RUSTYKRAB_ENABLE_SUBAGENTS=true)");
    } else {
        tracing::info!("subagent tools disabled — set RUSTYKRAB_ENABLE_SUBAGENTS=true to enable");
    }

    // --- Recall tools (read compaction-displaced history) ---
    // The store backing these tools lives on AppState and is threaded
    // through the runner's SessionToolContext, so the tools resolve it
    // at execute() time — no construction-time store argument needed.
    tools.extend(rustykrab_agent::recall_tools(
        provider.clone(),
        orchestration_config.clone(),
    ));
    tracing::info!("recall tools registered");

    // --- Todo tools (intra-loop planning scratchpad) ---
    // State is threaded through the runner's SessionToolContext (the shared
    // TodoStore on AppState), so the tools resolve it at execute() time.
    tools.extend(rustykrab_agent::todo_tools());
    tracing::info!("todo tools registered");

    // --- SKILL.md skills as first-class tools ---
    // Each registered SKILL.md is also exposed as a tool whose name is the
    // skill name and whose `execute()` returns the skill body verbatim.
    // Why: small local models reach for native tools far more reliably than
    // they consult the `<available_skills>` system-prompt catalog and call
    // the meta `skills` tool with `action="load"`. Riding the trained
    // tool-use prior turns a 30-50% discovery success rate into something
    // closer to the natural function-calling rate.
    //
    // Registered last so collision detection sees the full real-tool set.
    // Placed alongside recall_tools (after the subagent_runner snapshot)
    // so sub-agents don't inherit skill-tools — sub-agents work on
    // bounded sub-tasks and don't need the skill catalog.
    let existing_tool_names: std::collections::HashSet<String> =
        tools.iter().map(|t| t.name().to_string()).collect();
    let skill_tool_count_before = tools.len();
    tools.extend(rustykrab_tools::skill_md_as_tools(
        &skill_registry,
        &existing_tool_names,
    ));
    tracing::info!(
        added = tools.len() - skill_tool_count_before,
        registered_skills = skill_registry.md_skills().len(),
        "skill-tools registered"
    );

    // --- Control layer: work items, a local worker and the controller ---
    // See docs/plans/control-layer-and-worker-fleet.md. The local worker
    // runs with the work tools, whose backend is the controller, and the
    // controller takes its worker list at construction: the deferred
    // backend breaks that cycle and is bound as soon as the controller
    // exists. Host wiring around the controller is in work_host.rs.
    let deferred_work_backend = Arc::new(DeferredWorkBackend::default());
    let control_notice_channel = if std::env::var_os("TELEGRAM_BOT_TOKEN").is_some() {
        "telegram"
    } else {
        "webchat"
    };
    // --- Tool stubs (evaluation harness only) ---
    // RUSTYKRAB_TOOL_STUBS swaps real tools for scripted stand-ins whose
    // answers the harness controls; like RUSTYKRAB_PROVIDER=scripted, it
    // must never be set on a real deployment. Applied after every real
    // tool has registered, so `replace` means the whole registry, and
    // before the local worker takes its list, so the worker runs the same
    // stubs; the work tools register after it, so `replace` keeps them.
    let (mut tools, hidden_stubs) = work_host::apply_tool_stubs(tools)?;
    // The registry names the local worker (plan section 5) and holds the
    // external ones `rustykrab worker add` builds; see `fleet.rs`.
    let fleet = fleet::Fleet::open(
        &store,
        &data_dir,
        &skills_dir,
        skill_registry.clone(),
        &tools,
    )
    .await?;
    let local_resources = local_resources::Config::from_env()?;
    let local_repositories: Vec<String> = local_resources
        .as_ref()
        .map(|c| {
            c.repositories
                .iter()
                .map(|r| r.to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    // Parsed before the workers are built: their shells may not reach the
    // gateway's port.
    let port: u16 = std::env::var("RUSTYKRAB_PORT")
        .ok()
        .map(|p| {
            p.trim().parse().unwrap_or_else(|_| {
                eprintln!("ERROR: RUSTYKRAB_PORT must be a port number, got '{p}'");
                std::process::exit(1);
            })
        })
        .unwrap_or(3000);
    // Read-only inventory must exist before any worker snapshots its tools.
    // It depends on the shared registry, not the controller. The controller-
    // dependent ServiceTool stays below, after the deferred backend is bound.
    let overseer = overseer::Overseer::from_env(port)?;
    if overseer::manager_enabled()
        || !rustykrab_gateway::resources::ResourceObserver::services(overseer.as_ref()).is_empty()
    {
        tools.push(Arc::new(overseer::ResourcesTool {
            store: store.clone(),
            registry: fleet.registry.clone(),
            overseer: overseer.clone(),
        }));
    }
    fleet.share_host_tools(native_resources::HostTools {
        tools: tools.clone(),
        backend: deferred_work_backend.clone(),
        transcripts: scheduled_work::transcripts(&store, skill_registry.clone()),
        integrations: integrations::enabled(),
        private_ports: vec![port],
    });
    // One KV slot per model (plan 12.1): the local worker, the planner, the
    // integrations worker and the runs of a peer's briefs on this node
    // (peers.rs) wait on the same one, and its key tells the controller,
    // which then leases one of them at a time.
    let model_slot = rustykrab_agent::ResourceSlot::shared(local_resources::DAEMON_MODEL_SLOT);
    // RUSTYKRAB_LOCAL_WORKER=off: a daemon with no local model registers no
    // local worker, so routing never leases an item to one (fleet.rs).
    let local_worker_on = fleet::local_worker_enabled();
    // Every worker's session logs go in one place (`<data dir>/run-logs`),
    // so an investigation opens any failed run as a file.
    let run_logs_dir = data_dir.join(rustykrab_agent::external_worker::RUN_LOGS_DIR);
    // Cargo's build output for worktree runs, one directory per repository,
    // so a run in a fresh worktree does not compile every dependency again.
    let build_cache_dir = data_dir.join(rustykrab_control::workspace::BUILD_CACHE_DIR);
    let local_worker: Option<Arc<dyn rustykrab_control::worker::Worker>> = if local_worker_on {
        Some(Arc::new(
            rustykrab_agent::LocalWorker::new(
                fleet.local_name.clone(),
                agent_defs::worker_definition(&agent_definitions, &fleet.local_name),
                provider.clone(),
                tools.clone(),
                Arc::new(ProcessSandbox::new()),
                deferred_work_backend.clone() as Arc<dyn rustykrab_tools::WorkBackend>,
            )
            .with_transcripts(scheduled_work::transcripts(&store, skill_registry.clone()))
            .with_run_logs(run_logs_dir.clone())
            .with_private_paths(vec![data_dir.clone()])
            .with_build_cache(build_cache_dir.clone())
            .with_private_ports(vec![port])
            .with_late_tools(fleet.skills.clone())
            .with_slot(model_slot.clone()),
        ))
    } else {
        tracing::info!(
            worker = %fleet.local_name,
            "local worker off ({}=off): none registered or leased to",
            fleet::LOCAL_WORKER_ENV
        );
        None
    };
    let delegated_runs = peers::delegated_runs(peers::NodeParts {
        name: fleet.local_name.clone(),
        definition: agent_defs::worker_definition(&agent_definitions, &fleet.local_name),
        provider: provider.clone(),
        tools: tools.clone(),
        store: store.clone(),
        late: fleet.skills.clone(),
        slot: model_slot.clone(),
    });
    // Filled below, once the registry is final (the work tools added) and
    // the active-tools seed is known.
    let control_catalog = Arc::new(RegistryCatalog::default());
    let mut control_config = fleet.config(rustykrab_control::controller::ControllerConfig {
        notice_channel: control_notice_channel.to_string(),
        // Phase 4: standing judgment's baseline, and notices coalesced.
        approval: rustykrab_control::questions::baseline(),
        coalesce_window: chrono::TimeDelta::seconds(2),
        // The commit this binary was built from: recorded with every run,
        // and what tells the daemon's own source checkout from any other
        // repository a worker was added for.
        build: (GIT_HASH != "unknown").then(|| rustykrab_control::investigate::BuildId {
            commit: GIT_HASH.to_string(),
            dirty: !GIT_DIRTY.is_empty(),
        }),
        ..Default::default()
    });
    // One building run at a time when a worker's model runs on this
    // machine: the daemon's own provider is a local server here, or the
    // local-resources workers are configured (their server always is). The
    // same condition that shares the model slot (`local_resources_slot`).
    // Concurrent workspace builds beside a resident model exhausted memory.
    control_config.serialise_builds = local_resources.is_some()
        || local_resources::provider_on_this_machine(
            provider.name(),
            std::env::var("OLLAMA_BASE_URL").ok().as_deref(),
        );
    if control_config.serialise_builds {
        tracing::info!("a local model shares this machine: one building run at a time");
    }
    // How long aging may wait for an idle tick before it runs anyway
    // (plan 4.6); the evaluation harness shortens it.
    if let Some(secs) = std::env::var("RUSTYKRAB_AGING_MAX_GAP_SECS")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
    {
        control_config.aging_max_gap = chrono::TimeDelta::seconds(secs.max(1));
    }
    // Failed attempts in a row, same failure in the same state, before the
    // repeated-outcome breaker stops retrying an item and files one
    // investigation instead; 0 turns it off.
    if let Ok(raw) = std::env::var("RUSTYKRAB_BREAKER_REPEATS") {
        match raw.trim().parse::<u32>() {
            Ok(n) => control_config.breaker_repeats = n,
            Err(_) => tracing::warn!(
                value = %raw,
                default = rustykrab_control::controller::DEFAULT_BREAKER_REPEATS,
                "RUSTYKRAB_BREAKER_REPEATS is not a whole number; using the default"
            ),
        }
    }
    // A self-building daemon holds its workers' follow-up items for a
    // person (plan 6.1's approval hold), so they never run on a base that
    // lacks their siblings' unmerged work.
    if std::env::var("RUSTYKRAB_HOLD_DISCOVERED")
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "on" | "yes"))
    {
        control_config.approval.hold_discovered = true;
        tracing::info!("RUSTYKRAB_HOLD_DISCOVERED: workers' follow-up items wait for approval");
    }
    let control_links = rustykrab_control::controller::CredentialLinks::from_env();
    let controller = Arc::new(
        rustykrab_control::controller::Controller::new(store.clone(), Vec::new(), control_config)
            .with_credential_links(control_links.clone())
            .with_registry(fleet.registry.clone())
            .with_routing(fleet.routing())
            .with_catalog(fleet.catalog(control_catalog.clone()))
            .with_activity(work_host::turn_activity(
                activity_tracker.clone(),
                &[provider.name()]
                    .into_iter()
                    .chain(provider.local_model_tag())
                    .collect::<Vec<_>>(),
            )),
    );
    fleet.start(local_worker).await?;
    if fleet::planner_worker_enabled(local_worker_on) {
        fleet
            .registry
            .register(
                if matches!(provider.name(), "claude-cli" | "ollama") {
                    Arc::new(
                        integrations::IntegrationWorker::general(
                            "planner",
                            // The model it runs, not the provider's name:
                            // `None` falls back to "ollama".
                            provider.local_model_tag().map(str::to_string),
                            provider.clone(),
                            tools.clone(),
                            deferred_work_backend.clone(),
                            scheduled_work::transcripts(&store, skill_registry.clone()),
                            model_slot.clone(),
                            &local_repositories,
                            integrations::enabled(),
                        )?
                        .with_run_logs(run_logs_dir.clone())
                        .with_private_paths(vec![data_dir.clone()])
                        .with_build_cache(build_cache_dir.clone())
                        .with_private_ports(vec![port]),
                    ) as Arc<dyn rustykrab_control::worker::Worker>
                } else {
                    work_channel::planner_worker(
                        agent_defs::planner_definition(&agent_definitions),
                        provider.clone(),
                        tools.clone(),
                        deferred_work_backend.clone(),
                        scheduled_work::transcripts(&store, skill_registry.clone()),
                        model_slot.clone(),
                        run_logs_dir.clone(),
                    )
                },
                serde_json::json!({ "role": "general-agent", "resource_slot": true }),
                None,
            )
            .await?;
    }
    if integrations::enabled() {
        fleet
            .registry
            .register(
                Arc::new(
                    integrations::IntegrationWorker::general(
                        "integrations",
                        provider.local_model_tag().map(str::to_string),
                        provider.clone(),
                        tools.clone(),
                        deferred_work_backend.clone() as Arc<dyn rustykrab_tools::WorkBackend>,
                        scheduled_work::transcripts(&store, skill_registry.clone()),
                        model_slot.clone(),
                        &local_repositories,
                        true,
                    )?
                    .with_run_logs(run_logs_dir.clone())
                    .with_private_paths(vec![data_dir.clone()])
                    .with_build_cache(build_cache_dir.clone())
                    .with_private_ports(vec![port]),
                ),
                serde_json::json!({"role":"general-agent", "resource_slot":true}),
                local_resources.as_ref().map(|_| 1),
            )
            .await?;
    }
    if let Some(config) = &local_resources {
        let local_provider = config.provider().await;
        // The local-resources server is always on this machine. When the
        // daemon's own provider is a local server here too, both sets of
        // workers share one slot (`local_resources_slot`); a hosted or
        // remote provider keeps the local workers on a slot of their own.
        let shares_machine = local_resources::provider_on_this_machine(
            provider.name(),
            std::env::var("OLLAMA_BASE_URL").ok().as_deref(),
        );
        if shares_machine {
            tracing::info!(
                "local-resources workers share the model slot: one local session at a time"
            );
        }
        let local_slot = local_resources::local_resources_slot(shares_machine, &model_slot);
        fleet
            .registry
            .register(
                Arc::new(
                    local_resources::CodingWorker::new(
                        config,
                        local_provider.clone(),
                        tools.clone(),
                        deferred_work_backend.clone(),
                        scheduled_work::transcripts(&store, skill_registry.clone()),
                        local_slot.clone(),
                    )
                    .with_run_logs(run_logs_dir.clone())
                    .with_private_paths(vec![data_dir.clone()])
                    .with_build_cache(build_cache_dir.clone())
                    .with_private_ports(vec![port]),
                ),
                serde_json::json!({"role":"general-agent", "resource_slot":true}),
                Some(0),
            )
            .await?;
        if integrations::enabled() {
            fleet
                .registry
                .register(
                    Arc::new(
                        integrations::IntegrationWorker::general(
                            local_resources::INTEGRATION_NAME,
                            Some(config.model.clone()),
                            local_provider,
                            tools.clone(),
                            deferred_work_backend.clone(),
                            scheduled_work::transcripts(&store, skill_registry.clone()),
                            local_slot,
                            &local_repositories,
                            true,
                        )?
                        .with_run_logs(run_logs_dir.clone())
                        .with_private_paths(vec![data_dir.clone()])
                        .with_build_cache(build_cache_dir.clone())
                        .with_private_ports(vec![port]),
                    ),
                    serde_json::json!({"role":"general-agent", "resource_slot":true}),
                    Some(0),
                )
                .await?;
        }
    }

    deferred_work_backend.bind(controller.clone());
    if !rustykrab_gateway::resources::ResourceObserver::services(overseer.as_ref()).is_empty() {
        fleet
            .registry
            .register(
                Arc::new(overseer::InfrastructureWorker::new(overseer.clone())),
                serde_json::json!({"role":"infrastructure"}),
                None,
            )
            .await?;
    }
    if overseer::manager_enabled()
        || !rustykrab_gateway::resources::ResourceObserver::services(overseer.as_ref()).is_empty()
    {
        tools.push(Arc::new(overseer::ServiceTool {
            control: controller.clone(),
            overseer: overseer.clone(),
        }));
    }
    let work_tool_names = work_host::add_work_tools(&mut tools, controller.clone());
    tools.extend(rustykrab_tools::plan_tools(controller.clone()));
    if overseer::manager_enabled() {
        tools.push(Arc::new(rustykrab_tools::WorkFileTool::manager(
            controller.clone(),
        )));
    }
    tracing::info!(
        worker = %fleet.local_name,
        local_worker = if local_worker_on { "on" } else { "off" },
        notices = control_notice_channel,
        "control layer registered"
    );

    // A stubbed registry is a closed world: the harness has already said
    // "these are the only tools." Progressive disclosure exists to keep a
    // thirty-tool registry from swamping a small model, and `replace` mode
    // removes `tools_load` itself — so without this the stubs are
    // registered but never active, and the model is sent no schemas at
    // all. Seed them so they are visible from turn 0.
    //
    // RUSTYKRAB_ACTIVE_TOOLS seeds names directly, for the case a stub file
    // cannot express: activating *real* tools. The credential scenarios
    // need `gmail` and `browser` live from turn 0 — they stub nothing,
    // because their whole premise is that the real tools cannot run
    // without a credential — and without the seed they measure whether the
    // model discovers a tool rather than what it does when it lacks a
    // secret.
    let mut seed: Vec<String> = Vec::new();
    if std::env::var_os("RUSTYKRAB_TOOL_STUBS").is_some() {
        seed.extend(
            tools
                .iter()
                .map(|t| t.name().to_string())
                .filter(|n| !hidden_stubs.contains(n) && !work_tool_names.contains(n)),
        );
    }
    if let Ok(raw) = std::env::var("RUSTYKRAB_ACTIVE_TOOLS") {
        seed.extend(
            raw.split(',')
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(str::to_string),
        );
    }
    if overseer::manager_enabled() {
        seed.extend(
            ["work_assign", "work_resources", "work_status", "cron"]
                .into_iter()
                .map(str::to_string),
        );
    }
    control_catalog.fill(&tools, &seed);
    let active_tools = if seed.is_empty() {
        Arc::new(rustykrab_core::active_tools::ActiveToolsRegistry::new())
    } else {
        tracing::warn!(
            seeded = ?seed,
            "tools seeded active from turn 0"
        );
        Arc::new(rustykrab_core::active_tools::ActiveToolsRegistry::with_seed(seed))
    };

    // --- Harness router (auto-selects profile per message) ---
    // Reuses the main provider for classification to avoid model swapping.
    // The classification prompt is ~50 tokens — negligible overhead on any model.
    let classifier: Arc<dyn ModelProvider> = provider.clone();

    // Two separate concerns, both needed.
    //
    // Pinning fixes the silent override for everyone: the router swaps in a
    // preset per message and restores only three of the seven profile
    // fields, so a harness.toml naming `max_tool_retries` quietly lost it.
    // The pinned names come from the keys the file actually set.
    //
    // RUSTYKRAB_HARNESS_ROUTER=off goes further and pins the whole profile,
    // which is what an eval wants: one configured profile for every
    // message, no classification in the loop at all. (From #532.)
    let routing_enabled = !matches!(
        std::env::var("RUSTYKRAB_HARNESS_ROUTER")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "off" | "0" | "false" | "no"
    );
    let router = routing_enabled.then(|| {
        Arc::new(
            HarnessRouter::new(classifier)
                .with_base(profile.clone())
                .with_pinned_fields(pinned_profile_fields),
        )
    });
    if !routing_enabled {
        tracing::info!(
            profile = %profile.name,
            "harness routing disabled — using the configured profile for every message"
        );
    }

    // --- Evaluation and the review surface (control plan, Phase 6) ---
    let evaluator = evaluation::evaluator(
        &store,
        controller.clone(),
        Arc::new(evaluation::StoreRouting::new(fleet.registry.clone())),
    )
    .await;

    // --- Build gateway state ---
    // Clone store handle so we can flush it after the server shuts down.
    let store_handle = store.clone();
    let mut state = rustykrab_gateway::AppState::new(store, tools, provider, auth_token)
        .with_control(controller.clone() as Arc<dyn rustykrab_control::handle::ControlHandle>)
        .with_workers(fleet.registry.clone())
        .with_delegation(delegated_runs)
        .with_evaluation(evaluator.clone())
        .with_build_info(build_info())
        .with_briefing_vault(briefing_vault)
        // Loopback is always allowed; this adds the names other clients
        // reach us by, e.g. the tailnet hostname the phone uses.
        .with_origin_policy(rustykrab_gateway::OriginPolicy::from_env())
        // Also the fallback the gateway uses when routing is off, so
        // `harness.toml` still decides the caps in that mode.
        .with_harness_profile(profile)
        .with_harness_router_opt(router)
        .with_orchestration_config(orchestration_config)
        .with_skill_registry(skill_registry)
        .with_memory(Arc::clone(&memory_system), agent_id)
        .with_distiller_opt(distiller)
        .with_subagents_enabled(subagents_enabled)
        .with_computer_use_enabled(computer_use_enabled)
        .with_retrieval_log(retrieval_log)
        .with_activity_tracker(activity_tracker.clone())
        .with_outcome_capture(outcome_capture_enabled)
        .with_probes(Arc::new(build_probe_registry(
            &data_dir,
            Arc::clone(&memory_backend),
        )))
        .with_credential_page_policy(rustykrab_gateway::PageIdentityPolicy::from_env());
    if let Ok(origin) = std::env::var("RUSTYKRAB_TAILNET_AUTH_ORIGIN") {
        if !state.origin_policy.is_allowed(&origin) {
            anyhow::bail!("Tailnet auth origin must also be in RUSTYKRAB_ALLOWED_ORIGINS");
        }
        state.tailnet_auth = Some(
            rustykrab_gateway::TailnetAuthPolicy::new(
                &origin,
                state.credential_page_policy.allowed_logins.clone(),
            )
            .map_err(anyhow::Error::msg)?,
        );
    }
    state.agent.active_tools = active_tools;
    state.agent.work_manager = overseer::manager_enabled();
    state.resources = Some(overseer.clone());

    // --- Attach video channel to state ---
    if let Some(vc) = video_channel {
        state = state.with_video(vc);
    }

    // Track infrastructure task JoinHandles so panics are surfaced
    // instead of silently swallowed (fixes ASYNC-H4).
    let mut infra_handles: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    infra_handles.push(index_rebuild_handle);
    infra_handles.push(overseer.start(store_handle.clone(), controller.clone()));

    // --- Telegram channel (optional) ---
    // We need to take the inbound_rx before wrapping in Arc, so build in stages.
    let mut telegram_rx: Option<mpsc::Receiver<ChannelMessage>> = None;
    let mut telegram_arc: Option<Arc<TelegramChannel>> = None;
    // Webhook registration runs concurrently with the rest of channel
    // setup and is joined below, before the agent loops start. A
    // registration failure stays fatal, exactly as it was inline.
    let mut telegram_webhook_task: Option<tokio::task::JoinHandle<rustykrab_core::Result<()>>> =
        None;

    if let Ok(bot_token) = std::env::var("TELEGRAM_BOT_TOKEN") {
        let allowed_chats: HashSet<i64> = std::env::var("TELEGRAM_ALLOWED_CHATS")
            .unwrap_or_default()
            .split(',')
            .filter_map(|s| s.trim().parse().ok())
            .collect();

        let webhook_secret = std::env::var("TELEGRAM_WEBHOOK_SECRET").ok();

        let mut tg = TelegramChannel::new(bot_token, allowed_chats.clone()).with_command_hook(
            Arc::new(work_channel::WorkCommands::new(
                controller.clone(),
                store_handle.clone(),
                "user:telegram",
            )),
        );
        if let Some(secret) = webhook_secret {
            tg = tg.with_webhook_secret(secret);
        }

        // Take rx before wrapping in Arc (requires &mut self).
        telegram_rx = tg.take_inbound_rx();

        let tg = Arc::new(tg);
        telegram_arc = Some(tg.clone());
        channel_hub.set_telegram(tg.clone());
        state = state.with_telegram(tg.clone());

        if let Ok(webhook_url) = std::env::var("TELEGRAM_WEBHOOK_URL") {
            let tg_hook = tg.clone();
            telegram_webhook_task = Some(tokio::spawn(async move {
                tg_hook.set_webhook(&webhook_url).await
            }));
            tracing::info!("Telegram: webhook mode");
        } else {
            let tg_poll = tg.clone();
            // Store handle so panics are not silently swallowed (fixes ASYNC-H4).
            // Supervised: restart the poller on error with capped exponential
            // backoff so a transient failure doesn't take the channel dark.
            infra_handles.push(tokio::spawn(async move {
                let mut delay = std::time::Duration::from_secs(1);
                loop {
                    let started = tokio::time::Instant::now();
                    match tg_poll.start_polling().await {
                        Ok(()) => break, // clean shutdown
                        Err(e) => {
                            // A long healthy run means the previous fault was
                            // transient — start the backoff over.
                            if started.elapsed() >= std::time::Duration::from_secs(300) {
                                delay = std::time::Duration::from_secs(1);
                            }
                            tracing::error!(
                                delay_secs = delay.as_secs(),
                                "Telegram polling error, restarting: {e}"
                            );
                            tokio::time::sleep(delay).await;
                            delay = (delay * 2).min(std::time::Duration::from_secs(60));
                        }
                    }
                }
            }));
            tracing::info!("Telegram: long-polling mode");
        }

        if allowed_chats.is_empty() {
            tracing::warn!(
                "TELEGRAM_ALLOWED_CHATS not set — bot will deny all chats. \
                 Set it to a comma-separated list of chat IDs."
            );
        } else {
            tracing::info!(chats = ?allowed_chats, "Telegram allowed chats configured");
        }
    }

    // --- Signal channel (optional) ---
    if let Ok(account_number) = std::env::var("SIGNAL_ACCOUNT") {
        let base_url =
            std::env::var("SIGNAL_CLI_URL").unwrap_or_else(|_| "http://localhost:8080".to_string());

        let allowed_numbers: HashSet<String> = std::env::var("SIGNAL_ALLOWED_NUMBERS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        let webhook_secret = std::env::var("SIGNAL_WEBHOOK_SECRET").ok();

        let mut sig = rustykrab_channels::SignalChannel::new(
            base_url.clone(),
            account_number.clone(),
            allowed_numbers.clone(),
        );
        if let Some(secret) = webhook_secret {
            sig = sig.with_webhook_secret(secret);
        }

        let sig = Arc::new(sig);
        channel_hub.set_signal(sig.clone());
        state = state.with_signal(sig.clone());

        // Health check — verify signal-cli-rest-api is running. Runs
        // concurrently with the rest of startup; the outcome is logged
        // (it was never fatal).
        {
            let sig_health = sig.clone();
            infra_handles.push(tokio::spawn(async move {
                match sig_health.health_check().await {
                    Ok(()) => tracing::info!("signal-cli-rest-api connected"),
                    Err(e) => tracing::error!("signal-cli-rest-api not reachable: {e}"),
                }
            }));
        }

        // Webhook or polling mode. Webhook registration also runs
        // concurrently; failures are logged (as before, non-fatal).
        if let Ok(webhook_url) = std::env::var("SIGNAL_WEBHOOK_URL") {
            let sig_hook = sig.clone();
            infra_handles.push(tokio::spawn(async move {
                if let Err(e) = sig_hook.register_webhook(&webhook_url).await {
                    tracing::error!("failed to register Signal webhook: {e}");
                } else {
                    tracing::info!("Signal: webhook mode");
                }
            }));
        } else {
            let sig_poll = sig.clone();
            // Store handle so panics are not silently swallowed (fixes ASYNC-H4).
            // Supervised: restart the poller on error with capped exponential
            // backoff so a transient failure doesn't take the channel dark.
            infra_handles.push(tokio::spawn(async move {
                let mut delay = std::time::Duration::from_secs(1);
                loop {
                    let started = tokio::time::Instant::now();
                    match sig_poll.start_polling().await {
                        Ok(()) => break, // clean shutdown
                        Err(e) => {
                            // A long healthy run means the previous fault was
                            // transient — start the backoff over.
                            if started.elapsed() >= std::time::Duration::from_secs(300) {
                                delay = std::time::Duration::from_secs(1);
                            }
                            tracing::error!(
                                delay_secs = delay.as_secs(),
                                "Signal polling error, restarting: {e}"
                            );
                            tokio::time::sleep(delay).await;
                            delay = (delay * 2).min(std::time::Duration::from_secs(60));
                        }
                    }
                }
            }));
            tracing::info!("Signal: polling mode");
        }

        if allowed_numbers.is_empty() {
            tracing::warn!(
                "SIGNAL_ALLOWED_NUMBERS not set — bot will deny all messages. \
                 Set it to a comma-separated list of E.164 phone numbers."
            );
        } else {
            tracing::info!(
                numbers = ?allowed_numbers,
                "Signal allowed numbers configured"
            );
        }
    }

    // --- Join deferred Telegram webhook registration ---
    // Ran concurrently with the Signal setup above; a failure is still
    // fatal, exactly as when the call was inline.
    if let Some(task) = telegram_webhook_task {
        task.await
            .map_err(|e| anyhow::anyhow!("Telegram webhook task panicked: {e}"))??;
    }

    // --- Spawn Telegram agent loop (after state is fully built) ---
    if let (Some(rx), Some(tg)) = (telegram_rx, telegram_arc) {
        // Store handle so panics are not silently swallowed (fixes ASYNC-H4).
        infra_handles.push(tokio::spawn(telegram_agent_loop(rx, tg, state.clone())));
        tracing::info!("Telegram agent loop started");
    }

    // --- Slack channel (optional, Socket Mode) ---
    let mut slack_rx: Option<mpsc::Receiver<SlackInboundMessage>> = None;
    let mut slack_arc: Option<Arc<SlackChannel>> = None;

    if let (Ok(bot_token), Ok(app_token)) = (
        std::env::var("SLACK_BOT_TOKEN"),
        std::env::var("SLACK_APP_TOKEN"),
    ) {
        let allowed_channels: HashSet<String> = std::env::var("SLACK_ALLOWED_CHANNELS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let allowed_teams: HashSet<String> = std::env::var("SLACK_ALLOWED_TEAMS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        let mut sl = SlackChannel::new(bot_token, app_token, allowed_channels.clone());
        if !allowed_teams.is_empty() {
            sl = sl.with_allowed_teams(allowed_teams.clone());
        }

        slack_rx = sl.take_inbound_rx();

        let sl = Arc::new(sl);
        slack_arc = Some(sl.clone());
        channel_hub.set_slack(sl.clone());
        state = state.with_slack(sl.clone());

        let sl_socket = sl.clone();
        // Supervised: restart the Socket Mode loop on error with capped
        // exponential backoff so a transient failure doesn't take the
        // channel dark.
        infra_handles.push(tokio::spawn(async move {
            let mut delay = std::time::Duration::from_secs(1);
            loop {
                let started = tokio::time::Instant::now();
                match sl_socket.start_socket_mode().await {
                    Ok(()) => break, // clean shutdown
                    Err(e) => {
                        // A long healthy run means the previous fault was
                        // transient — start the backoff over.
                        if started.elapsed() >= std::time::Duration::from_secs(300) {
                            delay = std::time::Duration::from_secs(1);
                        }
                        tracing::error!(
                            delay_secs = delay.as_secs(),
                            "Slack Socket Mode error, restarting: {e}"
                        );
                        tokio::time::sleep(delay).await;
                        delay = (delay * 2).min(std::time::Duration::from_secs(60));
                    }
                }
            }
        }));

        if allowed_channels.is_empty() {
            tracing::warn!(
                "SLACK_ALLOWED_CHANNELS not set — bot will deny all channels. \
                 Set it to a comma-separated list of Slack channel IDs (Cxxxxx)."
            );
        } else {
            tracing::info!(channels = ?allowed_channels, "Slack allowed channels configured");
        }
        if !allowed_teams.is_empty() {
            tracing::info!(teams = ?allowed_teams, "Slack allowed teams configured");
        }
    }

    // --- Spawn Slack agent loop (after state is fully built) ---
    if let (Some(rx), Some(sl)) = (slack_rx, slack_arc) {
        infra_handles.push(tokio::spawn(slack_agent_loop(rx, sl, state.clone())));
        tracing::info!("Slack agent loop started");
    }

    // --- Task queue (bounded concurrency for background work) ---
    let max_concurrent: usize = std::env::var("RUSTYKRAB_MAX_CONCURRENT_TASKS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4);
    let (task_queue, queue_handle) = task_queue::TaskQueue::spawn(
        64, // buffer capacity
        max_concurrent,
        state.clone(),
        store_handle.clone(),
    );
    infra_handles.push(queue_handle);
    // Close the loop: from here a fulfilled credential can wake the
    // conversation that asked for it. Requests answered before this point
    // log and are dropped rather than queueing against a dead channel.
    let _ = wake_queue.set(task_queue.clone());
    tracing::info!(max_concurrent, "task queue started");

    // --- Downtime outcome analysis (see DREAMING.md) ---
    // Read-only: it aggregates recorded outcomes and logs a digest. It
    // starts only after the system has been quiet, and abandons a pass if
    // activity arrives mid-flight. Gated on the same flag as the capture
    // that produces its input -- with no records to read there is nothing
    // for it to say.
    if outcome_capture_enabled {
        // Its own read-only connection. The store is a single mutex-guarded
        // connection, so an analysis pass aggregating the whole outcome
        // table would otherwise block live traffic for as long as it runs.
        // WAL readers do not block the writer, so this stops the background
        // loop competing with the foreground for the shared handle.
        let outcomes = match store_handle.outcomes_reader() {
            Ok(reader) => reader,
            Err(e) => {
                // Falling back is right: analysis on the shared connection
                // is worse than analysis on its own, but both beat none,
                // and the pass only ever runs when the system is quiet.
                tracing::warn!(
                    error = %e,
                    "could not open a dedicated read connection for outcome analysis; \
                     falling back to the shared one"
                );
                store_handle.outcomes()
            }
        };

        let worker = rustykrab_dream::DreamWorker::new(
            std::sync::Arc::new(rustykrab_dream::StoreOutcomeSource::new(outcomes)),
            activity_tracker,
            rustykrab_dream::WorkerConfig::new(agent_id),
        )
        // Passes are kept, so "have the reports shown anything?" is a
        // question the `dream` subcommand can answer instead of one that
        // needs a human reading rotated logs.
        .with_report_sink(std::sync::Arc::new(rustykrab_dream::StoreReportSink::new(
            store_handle.dream_reports(),
        )));
        infra_handles.push(tokio::spawn(worker.run()));
    }

    // --- Delegated-task worker (peer delegation) ---
    // Drains tasks a peer node submitted with POST /api/tasks. One at a
    // time: this machine's model has a single KV-cache slot, so running
    // two delegated conversations at once evicts both prompt prefixes and
    // is slower than running them back to back.
    {
        let worker_state = state.clone();
        infra_handles.push(tokio::spawn(async move {
            rustykrab_gateway::run_task_worker(worker_state).await;
        }));
        tracing::info!("delegated-task worker started");
    }
    // Peers' advertisements and health, recorded on their registry rows.
    infra_handles.push(peers::spawn_refresh(fleet.registry.clone()));

    // --- Job executor (scheduled task runner) ---
    // With RUSTYKRAB_CRON_WORK_ITEMS=1 each firing is a work item the
    // controller runs (scheduled_work.rs); otherwise the task queue runs it.
    if let Some(handle) = scheduled_work::start(state.clone()) {
        infra_handles.push(handle);
    } else {
        let executor_store = store_handle.clone();
        let executor_queue = task_queue.clone();
        infra_handles.push(tokio::spawn(async move {
            job_executor_loop(executor_store, executor_queue).await;
        }));
        tracing::info!("job executor started (30s poll interval)");
    }

    // --- Control layer: the tick loop and notice delivery ---
    // One pass of the controller per tick (plan section 6); notices the
    // controller wrote to the work outbox go out through the message
    // backend, one per parent, and stay pending until a send succeeds.
    {
        let tick_secs: u64 = std::env::var("RUSTYKRAB_CONTROL_TICK_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(5)
            .max(1);
        let tick_controller = controller.clone();
        // One controller per data directory: an old and a new daemon may
        // overlap during a cutover, and only the holder of controller.lock
        // ticks. The lock lives in this task, so for the life of the loop.
        let mut loop_lock = rustykrab_control::lock::LoopLock::in_data_dir(&data_dir);
        infra_handles.push(tokio::spawn(async move {
            use rustykrab_control::handle::LockState;
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(tick_secs));
            // A tick slower than the interval is followed by one catch-up
            // tick at once and then ticks a full interval apart, not by a
            // burst of every tick it missed.
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut waiting_logged = false;
            let mut held = false;
            loop {
                interval.tick().await;
                if !held {
                    match tick_controller.claim_loop_lock(&mut loop_lock) {
                        (LockState::Held, _) => {
                            held = true;
                            tracing::info!(
                                lock = %loop_lock.path().display(),
                                "controller lock held; the control loop runs here"
                            );
                        }
                        (LockState::Waiting, error) => {
                            if !waiting_logged {
                                waiting_logged = true;
                                match error {
                                    Some(e) => tracing::warn!(
                                        lock = %loop_lock.path().display(),
                                        error = %e,
                                        "cannot take the controller lock; no control tick runs until it can"
                                    ),
                                    None => tracing::info!(
                                        lock = %loop_lock.path().display(),
                                        "another process holds the controller lock; no control tick runs until it is released"
                                    ),
                                }
                            }
                            continue;
                        }
                    }
                }
                run_control_tick(tick_controller.as_ref()).await;
            }
        }));
        let outbox_store = store_handle.clone();
        let outbox_backend = work_channel::notice_backend(
            message_backend.clone(),
            channel_hub.telegram(),
            Some(control_links.clone()),
        );
        infra_handles.push(tokio::spawn(work_channel::refresh_credentials(
            store_handle.clone(),
            control_catalog.credentials.clone(),
            tick_secs,
        )));
        let default_chat = std::env::var("TELEGRAM_ALLOWED_CHATS").ok().and_then(|v| {
            v.split(',')
                .map(|c| c.trim().to_string())
                .find(|c| !c.is_empty())
        });
        let notice_public_url = std::env::var("RUSTYKRAB_PUBLIC_URL").ok();
        infra_handles.push(tokio::spawn(async move {
            work_host::deliver_work_notices(
                outbox_store,
                outbox_backend,
                default_chat,
                tick_secs,
                notice_public_url,
            )
            .await;
        }));
        infra_handles.push(evaluation::spawn_nightly(evaluator));
        tracing::info!(tick_secs, "control layer started");
    }

    // Save a reference to the video channel for shutdown.
    let video_shutdown_handle = state.video.clone();

    // --- Gateway with security middleware ---
    let app = rustykrab_gateway::router(state);

    // Bind to loopback only — never 0.0.0.0. The port is overridable via
    // RUSTYKRAB_PORT (the E2E harness boots on an ephemeral port so it
    // never collides with a live instance); the loopback bind is not.
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    tracing::info!(%addr, "RustyKrab gateway listening");

    let listener = tokio::net::TcpListener::bind(addr).await?;
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown({
        // Drain before the server stops, so `/api/version` reports it: the
        // controller leases nothing new and the runs in flight get
        // RUSTYKRAB_DRAIN_SECS to finish while the tick loop reconciles them.
        let control = controller.clone() as Arc<dyn ControlHandle>;
        let grace = drain_grace();
        async move {
            shutdown_signal().await;
            drain(control.as_ref(), grace).await;
        }
    });

    server.await?;

    // End every live external worker run (its whole process group) while
    // the runtime can still reap them, before the tasks driving them are
    // aborted. Their worktrees stay for retention, and each reports an
    // interruption: one more tick returns their items to `ready` with no
    // rung, so the next daemon runs them again. Local runs in this process
    // are interrupted the same way instead of dying with their tasks.
    let external = rustykrab_agent::RunGroups::global()
        .terminate_all(std::time::Duration::from_secs(5))
        .await;
    let local = rustykrab_agent::LocalRuns::global().interrupt_all("daemon shutting down");
    if external + local > 0 {
        tracing::info!(external, local, "worker runs ended for shutdown");
        controller
            .wait_for_runs(std::time::Duration::from_secs(5))
            .await;
        run_final_control_tick(controller.as_ref()).await;
    }

    // Abort infrastructure tasks and log any panics.
    for handle in &infra_handles {
        handle.abort();
    }
    for handle in infra_handles {
        if let Err(e) = handle.await {
            if e.is_panic() {
                tracing::error!("infrastructure task panicked during shutdown: {e}");
            }
        }
    }

    // Finalize memory: Working → Episodic + lifecycle sweep.
    //
    // The whole working set, not one session's. Working memories are scoped
    // to the conversation that produced them, and at process exit every
    // conversation has ended — there is no session id here that names any of
    // them. (This call used to pass the process-boot id, which named a
    // working set that was always empty.)
    idle_sweep_handle.abort();
    tracing::info!("finalizing memory working set...");
    if let Err(e) = memory_system.finalize_working_set(agent_id).await {
        tracing::warn!(error = %e, "failed to finalize memory working set");
    }
    if let Err(e) = memory_system.lifecycle_sweep(agent_id).await {
        tracing::warn!(error = %e, "shutdown lifecycle sweep failed");
    }

    // Shut down video channel (MCP server).
    if let Some(ref vc) = video_shutdown_handle {
        tracing::info!("shutting down video channel...");
        vc.shutdown().await;
    }

    // Flush database before exit
    tracing::info!("flushing database...");
    store_handle
        .flush()
        .await
        .map_err(|e| anyhow::anyhow!("flush failed: {e}"))?;
    tracing::info!("shutdown complete");

    Ok(())
}

/// How long the Telegram agent can go without emitting any event (text delta,
/// tool start/end, etc.) before we consider it stalled. Longer than the web
/// frontend since Telegram execution is fully async.
const HEARTBEAT_TIMEOUT_SECS: u64 = 1800; // 30 minutes

/// How often to resend the "typing" indicator while the agent is working.
/// Telegram's typing indicator expires after ~5 seconds.
const TYPING_INTERVAL_SECS: u64 = 4;

/// Load the conversation bound to a channel address, minting a fresh one if
/// the binding has outlived it.
///
/// Deleting a conversation through the API takes its binding with it
/// (`channel_bindings` cascades), but a channel loop that has already
/// resolved the id keeps it in an in-process cache and never consults the
/// binding again. Loading it then fails, and — because the cache is not
/// invalidated either — it fails identically for every message after this
/// one, until the user happens to send /reset.
///
/// So a conversation that no longer loads is treated as an instruction to
/// start a new one rather than as an error. Returns the conversation and
/// whether it replaced a dead id, so the caller can refresh its cache.
///
/// Only `NotFound` is healed. A storage failure is a real error and is
/// propagated: minting a replacement conversation because the disk is
/// unhappy would silently discard history that is still there.
async fn load_or_rebind(
    state: &AppState,
    address: &rustykrab_store::ChannelAddress,
    conv_id: Uuid,
    channel_source: &str,
    channel_id: Option<String>,
    channel_thread_id: Option<String>,
) -> Result<(rustykrab_core::types::Conversation, bool), rustykrab_core::Error> {
    match state.agent.store.conversations().get(conv_id).await {
        Ok(conv) => Ok((conv, false)),
        Err(rustykrab_core::Error::NotFound(_)) => {
            tracing::warn!(
                channel = address.channel(),
                stale_conv_id = %conv_id,
                "bound conversation no longer exists — starting a new one"
            );
            let mut conv = state.agent.store.conversations().create().await?;
            conv.channel_source = Some(channel_source.to_string());
            conv.channel_id = channel_id;
            conv.channel_thread_id = channel_thread_id;
            state.agent.store.conversations().save_meta(&conv).await?;
            state
                .agent
                .store
                .channel_bindings()
                .bind(address, conv.id)
                .await?;
            Ok((conv, true))
        }
        Err(e) => Err(e),
    }
}

/// Address of a Telegram chat (or forum topic) for
/// [`rustykrab_store::ChannelBindingStore`].
fn telegram_address(chat_id: i64, thread_id: i64) -> rustykrab_store::ChannelAddress {
    rustykrab_store::ChannelAddress::Telegram { chat_id, thread_id }
}

/// Address of a Slack channel or thread for
/// [`rustykrab_store::ChannelBindingStore`].
fn slack_address(
    team_id: &str,
    channel_id: &str,
    thread_ts: &str,
) -> rustykrab_store::ChannelAddress {
    rustykrab_store::ChannelAddress::Slack {
        team_id: team_id.to_string(),
        channel_id: channel_id.to_string(),
        thread_ts: thread_ts.to_string(),
    }
}

/// Per-chat (or per-thread in forum groups) state for tracking conversations
/// and active agent loops. Keyed by `(chat_id, thread_id)` where
/// `thread_id == 0` means a non-forum chat or the implicit "General" topic.
struct ChatState {
    conv_id: Uuid,
}

/// One lifecycle per channel address, independent of the conversation binding.
/// Reset invalidates the generation at receive time, before any spawned task
/// can race it. The barrier prevents post-reset turns from overtaking unbind;
/// the gate keeps the old turn's final save ahead of the replacement turn.
struct ChannelTurnControl {
    generation: AtomicU64,
    reset_completed: tokio::sync::watch::Sender<u64>,
    gate: tokio::sync::Mutex<()>,
    active: tokio::sync::Mutex<Option<(u64, Uuid, AgentHandle)>>,
    admitted: std::sync::Mutex<Vec<Uuid>>,
}

impl Default for ChannelTurnControl {
    fn default() -> Self {
        Self {
            generation: AtomicU64::new(0),
            reset_completed: tokio::sync::watch::channel(0).0,
            gate: tokio::sync::Mutex::new(()),
            active: tokio::sync::Mutex::new(None),
            admitted: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl ChannelTurnControl {
    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn begin_reset(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn is_current(&self, generation: u64) -> bool {
        self.generation() == generation
    }

    fn finish_reset(&self, generation: u64) {
        self.reset_completed.send_modify(|completed| {
            *completed = (*completed).max(generation);
        });
    }

    async fn enter(&self, generation: u64) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        let mut completed = self.reset_completed.subscribe();
        while *completed.borrow_and_update() < generation {
            if !self.is_current(generation) || completed.changed().await.is_err() {
                return None;
            }
        }
        let guard = self.gate.lock().await;
        self.is_current(generation).then_some(guard)
    }

    fn take_admitted(&self) -> Vec<Uuid> {
        std::mem::take(&mut *self.admitted.lock().unwrap_or_else(|p| p.into_inner()))
    }

    fn admit(&self, id: Uuid) {
        self.admitted
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(id);
    }

    fn forget(&self, ids: &[Uuid]) {
        self.admitted
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|id| !ids.contains(id));
    }

    async fn register(&self, generation: u64, conv_id: Uuid, handle: AgentHandle) {
        let mut active = self.active.lock().await;
        if self.is_current(generation) {
            *active = Some((generation, conv_id, handle));
        } else {
            // Reset may arrive during model/profile setup, before there was a
            // handle to cancel. Registration closes that cancellation race.
            let _ = handle.cancel().await;
        }
    }

    async fn cancel_before(&self, generation: u64) {
        let handle = self.active.lock().await.clone();
        if let Some((_, _, handle)) =
            handle.filter(|(active_generation, _, _)| *active_generation < generation)
        {
            let _ = handle.cancel().await;
        }
    }

    async fn inject(
        &self,
        generation: u64,
        message: &rustykrab_core::types::Message,
        store: &Store,
    ) -> bool {
        if !self.is_current(generation) || *self.reset_completed.borrow() < generation {
            return false;
        }
        let handle = self.active.lock().await.clone();
        if let Some((active_generation, conv_id, handle)) = handle.filter(|(_, _, h)| h.is_alive())
        {
            if active_generation != generation {
                return false;
            }
            if let Err(error) = store.inbound().assign(message.id, conv_id).await {
                tracing::error!("cannot assign durable inbound before injection: {error}");
                return false;
            }
            let accepted = handle.send_message_record(message.clone()).await.is_ok();
            if accepted {
                tracing::info!(message_id=%message.id, "injected user message into running agent loop");
            }
            return accepted;
        }
        false
    }
}

/// Background task: consume inbound Telegram messages and run the agent.
///
/// Each `(chat_id, thread_id)` pair gets its own persistent conversation.
/// Messages for different chats/threads are processed concurrently so one
/// slow agent run doesn't block other users or topics. Within a single
/// chat+thread, new messages are injected into the running loop rather
/// than queued or dropped.
async fn telegram_agent_loop(
    mut rx: mpsc::Receiver<ChannelMessage>,
    tg: Arc<TelegramChannel>,
    state: AppState,
) {
    let chat_states: Arc<tokio::sync::Mutex<HashMap<(i64, i64), ChatState>>> =
        Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    // A closed inbox falls back to a new turn only after the previous turn
    // has saved its history. Also serializes messages arriving during setup.
    let mut controls = HashMap::<(i64, i64), Arc<ChannelTurnControl>>::new();

    while let Some(channel_msg) = rx.recv().await {
        let chat_id = channel_msg.chat_id;
        let thread_id = channel_msg.thread_id;
        let key = (chat_id, thread_id);
        let tg = tg.clone();
        let state = state.clone();
        let chat_states = chat_states.clone();
        let first_seen = !controls.contains_key(&key);
        let control = controls.entry(key).or_default().clone();
        let generation = if channel_msg.reset {
            control.begin_reset()
        } else {
            control.generation()
        };
        let reset_ids = if channel_msg.reset {
            control.take_admitted()
        } else {
            Vec::new()
        };
        if !channel_msg.reset {
            let address = telegram_address(chat_id, thread_id);
            if first_seen
                && state
                    .agent
                    .store
                    .inbound()
                    .pending_count(&address)
                    .await
                    .unwrap_or(0)
                    > 0
            {
                let _ = tg.send_text(chat_id, "An earlier input was saved but its final checkpoint is missing. I will not replay its actions automatically; please check the previous result before retrying.", thread_id).await;
            }
            match state
                .agent
                .store
                .inbound()
                .accept(&address, &channel_msg.message)
                .await
            {
                Ok(true) => control.admit(channel_msg.message.id),
                Ok(false) => continue,
                Err(error) => {
                    tracing::error!("Telegram inbound journal failed: {error}");
                    let _ = tg.send_text(chat_id, "I could not save your message, so I have not started acting on it. Please try again.", thread_id).await;
                    continue;
                }
            }
        }

        tokio::spawn(async move {
            // Handle conversation reset via structured flag.
            if channel_msg.reset {
                control.cancel_before(generation).await;
                if let Err(error) = state.agent.store.inbound().cancel(&reset_ids).await {
                    tracing::error!("could not checkpoint cancelled Telegram inputs: {error}");
                }
                let _turn = control.gate.lock().await;
                if !control.is_current(generation) {
                    control.finish_reset(generation);
                    return;
                }
                {
                    let mut states = chat_states.lock().await;
                    states.remove(&key);
                }
                if let Err(e) = state
                    .agent
                    .store
                    .channel_bindings()
                    .unbind(&telegram_address(chat_id, thread_id))
                    .await
                {
                    tracing::warn!(chat_id, thread_id, "failed to remove channel binding: {e}");
                }
                control.finish_reset(generation);
                return;
            }

            let user_text = match &channel_msg.message.content {
                MessageContent::Text(t) => t.clone(),
                _ => return,
            };

            // If an agent loop is already running for this chat/thread,
            // inject the new message instead of dropping it.
            if control
                .inject(generation, &channel_msg.message, &state.agent.store)
                .await
            {
                let _ = tg.send_typing(chat_id, thread_id).await;
                return;
            }

            let Some(_turn) = control.enter(generation).await else {
                // A reset deliberately cancels queued work from the old branch.
                let _ = state
                    .agent
                    .store
                    .inbound()
                    .cancel(&[channel_msg.message.id])
                    .await;
                return;
            };

            // Get or create conversation. Check in-memory first, then DB,
            // then create a brand new one.
            let conv_id = {
                let mut states = chat_states.lock().await;
                match states.get(&key) {
                    Some(cs) => cs.conv_id,
                    None => {
                        let db_id = state
                            .agent
                            .store
                            .channel_bindings()
                            .lookup(&telegram_address(chat_id, thread_id))
                            .await
                            .ok()
                            .flatten();

                        match db_id {
                            Some(id) => {
                                states.insert(key, ChatState { conv_id: id });
                                tracing::info!(
                                    chat_id, thread_id, conv_id = %id,
                                    "restored conversation from database"
                                );
                                id
                            }
                            None => match state.agent.store.conversations().create().await {
                                Ok(mut conv) => {
                                    conv.channel_source = Some("telegram".to_string());
                                    conv.channel_id = Some(chat_id.to_string());
                                    if thread_id != 0 {
                                        conv.channel_thread_id = Some(thread_id.to_string());
                                    }
                                    if let Err(e) =
                                        state.agent.store.conversations().save_meta(&conv).await
                                    {
                                        tracing::warn!(
                                            chat_id,
                                            "failed to persist channel metadata: {e}"
                                        );
                                    }
                                    let id = conv.id;
                                    states.insert(key, ChatState { conv_id: id });
                                    if let Err(e) = state
                                        .agent
                                        .store
                                        .channel_bindings()
                                        .bind(&telegram_address(chat_id, thread_id), id)
                                        .await
                                    {
                                        tracing::warn!(
                                            chat_id,
                                            thread_id,
                                            "failed to persist channel binding: {e}"
                                        );
                                    }
                                    tracing::info!(
                                        chat_id, thread_id, conv_id = %id,
                                        "created new conversation for Telegram chat/thread"
                                    );
                                    id
                                }
                                Err(e) => {
                                    tracing::error!(
                                        chat_id,
                                        thread_id,
                                        "failed to create conversation: {e}"
                                    );
                                    let _ = tg
                                        .send_text(
                                            chat_id,
                                            "Internal error — please try again.",
                                            thread_id,
                                        )
                                        .await;
                                    return;
                                }
                            },
                        }
                    }
                }
            };

            let reply = process_telegram_message(
                &state,
                &tg,
                chat_id,
                thread_id,
                conv_id,
                channel_msg.message,
                &user_text,
                &chat_states,
                key,
                &control,
                generation,
            )
            .await;

            // Clear the active handle.
            *control.active.lock().await = None;
            if !control.is_current(generation) {
                // Old history was saved, but reset must not be followed by an
                // obsolete response or a credential link from the retired run.
                return;
            }

            // Send response back to Telegram (in the correct thread).
            if let Err(e) = tg.send_text(chat_id, &reply, thread_id).await {
                tracing::error!(chat_id, thread_id, "failed to send Telegram reply: {e}");
            }

            // Then any credential link the turn asked for, as its own
            // message. It goes after the agent's text so the user reads
            // why before they are handed the form, and it never passed
            // through the model, so it cannot have been truncated.
            if !control.is_current(generation) {
                return;
            }
            for link in state.agent.store.pending_links().take(conv_id) {
                if !control.is_current(generation) {
                    break;
                }
                if let Err(e) = tg.send_text(chat_id, &link, thread_id).await {
                    tracing::error!(chat_id, thread_id, "failed to send credential link: {e}");
                }
            }
        });
    }

    tracing::warn!("Telegram agent loop exited — inbound channel closed");
}

/// Process a single Telegram message: load conversation, start the event-driven
/// agent loop, store the handle so concurrent messages can be injected, and
/// collect the final reply.
#[allow(clippy::too_many_arguments)]
async fn process_telegram_message(
    state: &AppState,
    tg: &Arc<TelegramChannel>,
    chat_id: i64,
    thread_id: i64,
    conv_id: Uuid,
    message: rustykrab_core::types::Message,
    user_text: &str,
    chat_states: &Arc<tokio::sync::Mutex<HashMap<(i64, i64), ChatState>>>,
    key: (i64, i64),
    control: &ChannelTurnControl,
    generation: u64,
) -> String {
    // Load the conversation. `persisted_ids` lets the post-run save
    // append only this turn's messages (full rewrite if the agent
    // compacted history mid-run).
    let address = telegram_address(chat_id, thread_id);
    let (mut conv, rebound) = match load_or_rebind(
        state,
        &address,
        conv_id,
        "telegram",
        Some(chat_id.to_string()),
        (thread_id != 0).then(|| thread_id.to_string()),
    )
    .await
    {
        Ok(pair) => pair,
        Err(e) => {
            tracing::error!(chat_id, thread_id, %conv_id, "failed to load conversation: {e}");
            return "Internal error — please try again.".to_string();
        }
    };
    // The cached id is the one that just failed to load; leaving it in place
    // would send the next message down the same dead path.
    let conv_id = conv.id;
    if let Err(error) = state
        .agent
        .store
        .inbound()
        .assign(message.id, conv_id)
        .await
    {
        tracing::error!("could not associate Telegram inbound with conversation: {error}");
        return "Your message is in the recovery journal, but I could not attach it to this conversation. I have not started acting on it.".into();
    }
    if rebound {
        let mut states = chat_states.lock().await;
        if let Some(cs) = states.get_mut(&key) {
            cs.conv_id = conv_id;
        }
    }
    let mut persisted_ids: Vec<Uuid> = conv.messages.iter().map(|m| m.id).collect();

    // Ensure channel metadata is present (backfills conversations created
    // before this field was populated).
    if conv.channel_source.is_none() {
        conv.channel_source = Some("telegram".to_string());
        conv.channel_id = Some(chat_id.to_string());
        if thread_id != 0 {
            conv.channel_thread_id = Some(thread_id.to_string());
        }
    }
    if conv.channel_thread_id.is_none() && thread_id != 0 {
        conv.channel_thread_id = Some(thread_id.to_string());
    }

    // Append user message.
    conv.messages.push(message);
    conv.updated_at = Utc::now();

    // Make the initial inbound turn durable before provider/setup failures.
    if let Err(e) = state
        .agent
        .store
        .conversations()
        .save_turn(&conv, &persisted_ids)
        .await
    {
        tracing::error!(chat_id, %conv_id, "failed to persist inbound conversation: {e}");
        return "I couldn't save your message, so I haven't started acting on it. Please try again.".into();
    }
    persisted_ids = conv.messages.iter().map(|m| m.id).collect();

    // Channels append straight onto `conv.messages`, which never passes
    // through `AgentRunner::push_message` and so never reaches the
    // auto-persist hook. Without this call nothing the user types ever
    // reaches memory — measured on the live store, where the runner's own
    // synthesised prompts are present repeatedly and the user's are absent
    // entirely. This is also where distillation starts.
    if let Some(inbound) = conv.messages.last() {
        rustykrab_runtime::ingest_inbound(&state.agent, &conv, inbound).await;
    }

    // Send initial typing indicator.
    let _ = tg.send_typing(chat_id, thread_id).await;

    // Spawn typing indicator loop.
    let typing_active = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let typing_flag = typing_active.clone();
    let tg_typing = tg.clone();
    let typing_task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(TYPING_INTERVAL_SECS)).await;
            if !typing_flag.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            let _ = tg_typing.send_typing(chat_id, thread_id).await;
        }
    });

    // Start the event-driven agent loop. Mint a trace id per inbound
    // Telegram message so the prompt log can be matched against this run.
    let trace_id = Uuid::new_v4();
    tracing::info!(%trace_id, chat_id, ?thread_id, "telegram agent run starting");
    let (handle, event_rx, join_handle) =
        match rustykrab_runtime::run_agent_interactive(&state.agent, conv, user_text, trace_id)
            .await
        {
            Ok(triple) => triple,
            Err(_status) => {
                typing_active.store(false, std::sync::atomic::Ordering::Relaxed);
                typing_task.abort();
                return "Sorry, I encountered an error processing your message.".to_string();
            }
        };

    // Store the handle so concurrent messages for this chat/thread
    // can be injected into the running loop.
    control.register(generation, conv_id, handle.clone()).await;

    // Cancellation completes the runner too: always retrieve and save the
    // partial conversation instead of abandoning the owned history.
    let reply = match rustykrab_runtime::await_interactive_run(
        &handle,
        event_rx,
        join_handle,
        std::time::Duration::from_secs(HEARTBEAT_TIMEOUT_SECS),
    )
    .await
    {
        Ok((completion, timed_out)) => {
            let final_conv = completion.conversation;
            // Persist the turn: appends the new messages, or falls
            // back to a full rewrite if compaction replaced the
            // persisted prefix.
            if let Err(e) = state
                .agent
                .store
                .conversations()
                .save_turn(&final_conv, &persisted_ids)
                .await
            {
                tracing::error!(chat_id, %conv_id, "failed to persist conversation: {e}");
                typing_active.store(false, std::sync::atomic::Ordering::Relaxed);
                typing_task.abort();
                return "The run ended, but I couldn't save its full history. Please inspect the result before retrying any action.".into();
            }
            if let Err(e) = completion.result {
                checkpoint_channel_input(state, &final_conv, control).await;
                tracing::error!(chat_id, %conv_id, "agent error (partial history saved): {e}");
                typing_active.store(false, std::sync::atomic::Ordering::Relaxed);
                typing_task.abort();
                return if timed_out {
                    "The agent stalled. I saved the partial history; any interrupted external action needs checking before retrying.".into()
                } else {
                    "I encountered an error. I saved the partial history, including pending messages; the task is not complete.".into()
                };
            }
            // Extract last assistant text.
            checkpoint_channel_input(state, &final_conv, control).await;
            final_conv
                .messages
                .iter()
                .rev()
                .find_map(|m| {
                    if m.role == rustykrab_core::types::Role::Assistant {
                        m.content.as_text().map(|t| t.to_string())
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| {
                    "I processed your message but have no text response.".to_string()
                })
        }
        Err(e) => {
            tracing::error!(chat_id, %conv_id, "agent task panicked: {e}");
            "Sorry, I encountered an internal error.".to_string()
        }
    };

    // Stop typing indicator.
    typing_active.store(false, std::sync::atomic::Ordering::Relaxed);
    typing_task.abort();

    reply
}

/// Per-(team, channel, thread) Slack state, mirroring [`ChatState`] for
/// Telegram. Slack threads are keyed by their `thread_ts`; when the
/// inbound mention is at the top level, the bot auto-threads off the
/// user's message timestamp so the conversation key is the user's `ts`.
struct SlackChatState {
    conv_id: Uuid,
}

/// `(team_id, channel_id, effective_thread_ts)` → per-thread state. The
/// effective thread is `inbound.thread_ts` when the mention was already
/// inside a thread, and `inbound.message_ts` otherwise (auto-threading).
type SlackChatStateMap = HashMap<(String, String, String), SlackChatState>;

/// Background task: consume inbound Slack messages and run the agent.
///
/// Each `(team_id, channel_id, effective_thread_ts)` triple gets its own
/// persistent conversation. When a user `@`-mentions the bot at the top
/// level of a channel, the reply auto-threads off the user's message and
/// the conversation is keyed by that message's `ts` — every subsequent
/// reply in that thread joins the same conversation.
async fn slack_agent_loop(
    mut rx: mpsc::Receiver<SlackInboundMessage>,
    sl: Arc<SlackChannel>,
    state: AppState,
) {
    let chat_states: Arc<tokio::sync::Mutex<SlackChatStateMap>> =
        Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    let mut controls = HashMap::<(String, String, String), Arc<ChannelTurnControl>>::new();

    while let Some(inbound) = rx.recv().await {
        // Auto-thread: top-level mentions reply in a new thread off the
        // user's message; in-thread mentions stay in the same thread.
        let effective_thread_ts = inbound
            .thread_ts
            .clone()
            .unwrap_or_else(|| inbound.message_ts.clone());
        let key = (
            inbound.team_id.clone(),
            inbound.channel_id.clone(),
            effective_thread_ts.clone(),
        );
        let sl = sl.clone();
        let state = state.clone();
        let chat_states = chat_states.clone();
        let first_seen = !controls.contains_key(&key);
        let control = controls.entry(key.clone()).or_default().clone();
        let generation = if inbound.reset {
            control.begin_reset()
        } else {
            control.generation()
        };
        let reset_ids = if inbound.reset {
            control.take_admitted()
        } else {
            Vec::new()
        };
        if !inbound.reset {
            let address =
                slack_address(&inbound.team_id, &inbound.channel_id, &effective_thread_ts);
            if first_seen
                && state
                    .agent
                    .store
                    .inbound()
                    .pending_count(&address)
                    .await
                    .unwrap_or(0)
                    > 0
            {
                tracing::warn!(channel_id=%inbound.channel_id, "recovery needed: prior Slack input lacks a final checkpoint; automatic replay disabled");
                let _ = sl.send_text(&inbound.channel_id, "An earlier input was saved but its final checkpoint is missing. I will not replay its actions automatically; please check the previous result before retrying.", Some(&effective_thread_ts)).await;
            }
            match state
                .agent
                .store
                .inbound()
                .accept(&address, &inbound.message)
                .await
            {
                Ok(true) => control.admit(inbound.message.id),
                Ok(false) => continue,
                Err(error) => {
                    tracing::error!("Slack inbound journal failed; input not dispatched: {error}");
                    let _ = sl.send_text(&inbound.channel_id, "I could not save your message, so I have not started acting on it. Please try again.", Some(&effective_thread_ts)).await;
                    continue;
                }
            }
        }

        tokio::spawn(async move {
            if inbound.reset {
                control.cancel_before(generation).await;
                if let Err(error) = state.agent.store.inbound().cancel(&reset_ids).await {
                    tracing::error!("could not checkpoint cancelled Slack inputs: {error}");
                }
                let _turn = control.gate.lock().await;
                if !control.is_current(generation) {
                    control.finish_reset(generation);
                    return;
                }
                {
                    let mut states = chat_states.lock().await;
                    states.remove(&key);
                }
                if let Err(e) = state
                    .agent
                    .store
                    .channel_bindings()
                    .unbind(&slack_address(
                        &inbound.team_id,
                        &inbound.channel_id,
                        &effective_thread_ts,
                    ))
                    .await
                {
                    tracing::warn!(
                        team_id = %inbound.team_id,
                        channel_id = %inbound.channel_id,
                        thread_ts = %effective_thread_ts,
                        "failed to remove Slack channel binding: {e}"
                    );
                }
                control.finish_reset(generation);
                return;
            }

            let user_text = match &inbound.message.content {
                MessageContent::Text(t) => t.clone(),
                _ => return,
            };

            if control
                .inject(generation, &inbound.message, &state.agent.store)
                .await
            {
                return;
            }
            let Some(_turn) = control.enter(generation).await else {
                let _ = state
                    .agent
                    .store
                    .inbound()
                    .cancel(&[inbound.message.id])
                    .await;
                return;
            };

            // Resolve / create the conversation.
            let conv_id = {
                let mut states = chat_states.lock().await;
                match states.get(&key) {
                    Some(cs) => cs.conv_id,
                    None => {
                        let db_id = state
                            .agent
                            .store
                            .channel_bindings()
                            .lookup(&slack_address(
                                &inbound.team_id,
                                &inbound.channel_id,
                                &effective_thread_ts,
                            ))
                            .await
                            .ok()
                            .flatten();

                        match db_id {
                            Some(id) => {
                                states.insert(key.clone(), SlackChatState { conv_id: id });
                                tracing::info!(
                                    team_id = %inbound.team_id,
                                    channel_id = %inbound.channel_id,
                                    thread_ts = %effective_thread_ts,
                                    conv_id = %id,
                                    "restored Slack conversation from database"
                                );
                                id
                            }
                            None => match state.agent.store.conversations().create().await {
                                Ok(mut conv) => {
                                    conv.channel_source = Some("slack".to_string());
                                    conv.channel_id = Some(inbound.channel_id.clone());
                                    conv.channel_thread_id = Some(effective_thread_ts.clone());
                                    if let Err(e) =
                                        state.agent.store.conversations().save(&conv).await
                                    {
                                        tracing::warn!(
                                            channel_id = %inbound.channel_id,
                                            "failed to persist Slack channel metadata: {e}"
                                        );
                                    }
                                    let id = conv.id;
                                    states.insert(key.clone(), SlackChatState { conv_id: id });
                                    if let Err(e) = state
                                        .agent
                                        .store
                                        .channel_bindings()
                                        .bind(
                                            &slack_address(
                                                &inbound.team_id,
                                                &inbound.channel_id,
                                                &effective_thread_ts,
                                            ),
                                            id,
                                        )
                                        .await
                                    {
                                        tracing::warn!(
                                            team_id = %inbound.team_id,
                                            channel_id = %inbound.channel_id,
                                            thread_ts = %effective_thread_ts,
                                            "failed to persist Slack channel binding: {e}"
                                        );
                                    }
                                    tracing::info!(
                                        team_id = %inbound.team_id,
                                        channel_id = %inbound.channel_id,
                                        thread_ts = %effective_thread_ts,
                                        conv_id = %id,
                                        "created new Slack conversation"
                                    );
                                    id
                                }
                                Err(e) => {
                                    tracing::error!(
                                        channel_id = %inbound.channel_id,
                                        "failed to create Slack conversation: {e}"
                                    );
                                    let _ = sl
                                        .send_text(
                                            &inbound.channel_id,
                                            "Internal error — please try again.",
                                            Some(&effective_thread_ts),
                                        )
                                        .await;
                                    return;
                                }
                            },
                        }
                    }
                }
            };

            let (used_conv_id, reply) = process_slack_message(
                &state,
                conv_id,
                &inbound.team_id,
                &inbound.channel_id,
                &effective_thread_ts,
                inbound.message,
                &user_text,
                &control,
                generation,
            )
            .await;

            // Adopt the conversation actually used: it
            // differs when the cached id had outlived its conversation and
            // a new one was started. Leaving the dead id cached would send
            // the next message down the same path.
            {
                let mut states = chat_states.lock().await;
                if let Some(cs) = states.get_mut(&key) {
                    cs.conv_id = used_conv_id;
                }
            }
            *control.active.lock().await = None;
            if !control.is_current(generation) {
                return;
            }

            if let Err(e) = sl
                .send_text(&inbound.channel_id, &reply, Some(&effective_thread_ts))
                .await
            {
                tracing::error!(
                    channel_id = %inbound.channel_id,
                    thread_ts = %effective_thread_ts,
                    "failed to send Slack reply: {e}"
                );
            }

            // Then any credential link the turn asked for, as its own
            // message — same order and same reasoning as the Telegram
            // loop: the user reads why before being handed the form, and
            // the link never passed through the model so it cannot have
            // been truncated. Slack has no app in the loop, so without
            // this the ask is a dead end here.
            if !control.is_current(generation) {
                return;
            }
            for link in state.agent.store.pending_links().take(used_conv_id) {
                if !control.is_current(generation) {
                    break;
                }
                if let Err(e) = sl
                    .send_text(&inbound.channel_id, &link, Some(&effective_thread_ts))
                    .await
                {
                    tracing::error!(
                        channel_id = %inbound.channel_id,
                        thread_ts = %effective_thread_ts,
                        "failed to send credential link: {e}"
                    );
                }
            }
        });
    }

    tracing::warn!("Slack agent loop exited — inbound channel closed");
}

/// Process a single Slack message: load conversation, run agent, persist.
/// Returns the conversation id actually used alongside the reply: it differs
/// from the one passed in when the binding had outlived its conversation and
/// [`load_or_rebind`] started a new one.
#[allow(clippy::too_many_arguments)]
async fn process_slack_message(
    state: &AppState,
    conv_id: Uuid,
    team_id: &str,
    channel_id: &str,
    thread_ts: &str,
    message: rustykrab_core::types::Message,
    user_text: &str,
    control: &ChannelTurnControl,
    generation: u64,
) -> (Uuid, String) {
    let address = slack_address(team_id, channel_id, thread_ts);
    let (mut conv, _rebound) = match load_or_rebind(
        state,
        &address,
        conv_id,
        "slack",
        Some(channel_id.to_string()),
        Some(thread_ts.to_string()),
    )
    .await
    {
        Ok(pair) => pair,
        Err(e) => {
            tracing::error!(channel_id, thread_ts, %conv_id, "failed to load Slack conversation: {e}");
            return (conv_id, "Internal error — please try again.".to_string());
        }
    };
    let conv_id = conv.id;
    // Ids of the already-persisted messages: the post-run save appends
    // only this turn's tail (full rewrite if the agent compacted
    // history mid-run).
    let mut persisted_ids: Vec<Uuid> = conv.messages.iter().map(|m| m.id).collect();

    if conv.channel_source.is_none() {
        conv.channel_source = Some("slack".to_string());
        conv.channel_id = Some(channel_id.to_string());
        conv.channel_thread_id = Some(thread_ts.to_string());
    }
    if conv.channel_thread_id.is_none() {
        conv.channel_thread_id = Some(thread_ts.to_string());
    }

    if let Err(error) = state
        .agent
        .store
        .inbound()
        .assign(message.id, conv_id)
        .await
    {
        tracing::error!("could not associate Slack inbound with conversation: {error}");
        return (conv_id, "Your message is in the recovery journal, but I could not attach it to this conversation. I have not started acting on it.".into());
    }
    conv.messages.push(message);
    conv.updated_at = Utc::now();

    if let Err(e) = state
        .agent
        .store
        .conversations()
        .save_turn(&conv, &persisted_ids)
        .await
    {
        tracing::error!(channel_id, %conv_id, "failed to persist Slack inbound conversation: {e}");
        return (
            conv_id,
            "I couldn't save your message, so I haven't started acting on it. Please try again."
                .into(),
        );
    }
    persisted_ids = conv.messages.iter().map(|m| m.id).collect();

    // Channels append straight onto `conv.messages`, which never passes
    // through `AgentRunner::push_message` and so never reaches the
    // auto-persist hook. Without this call nothing the user types ever
    // reaches memory — measured on the live store, where the runner's own
    // synthesised prompts are present repeatedly and the user's are absent
    // entirely. This is also where distillation starts.
    if let Some(inbound) = conv.messages.last() {
        rustykrab_runtime::ingest_inbound(&state.agent, &conv, inbound).await;
    }

    let trace_id = Uuid::new_v4();
    tracing::info!(%trace_id, conv_id = %conv.id, "slack agent run starting");
    let (handle, events, task) =
        match rustykrab_runtime::run_agent_interactive(&state.agent, conv, user_text, trace_id)
            .await
        {
            Ok(started) => started,
            Err(_) => {
                return (
                    conv_id,
                    "I encountered an error before starting. Your message was saved.".into(),
                )
            }
        };
    control.register(generation, conv_id, handle.clone()).await;
    match rustykrab_runtime::await_interactive_run(
        &handle,
        events,
        task,
        std::time::Duration::from_secs(HEARTBEAT_TIMEOUT_SECS),
    )
    .await
    {
        Ok((completion, stalled)) => {
            if let Err(e) = state
                .agent
                .store
                .conversations()
                .save_turn(&completion.conversation, &persisted_ids)
                .await
            {
                tracing::error!(channel_id, %conv_id, "failed to persist Slack conversation: {e}");
                return (conv_id, "The run ended, but I couldn't save its full history. Please inspect the result before retrying any action.".into());
            }
            checkpoint_channel_input(state, &completion.conversation, control).await;
            let reply = match completion.result {
                Err(e) => {
                    tracing::error!(channel_id, %conv_id, "Slack agent failed (partial history saved): {e}");
                    if stalled {
                        "The agent stalled. I saved the partial history; any interrupted external action needs checking before retrying.".into()
                    } else {
                        "I encountered an error. I saved the partial history, including pending messages; the task is not complete.".into()
                    }
                }
                Ok(()) => completion
                    .conversation
                    .messages
                    .iter()
                    .rev()
                    .find_map(|message| {
                        (message.role == rustykrab_core::types::Role::Assistant)
                            .then(|| message.content.as_text())
                            .flatten()
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| {
                        "I processed your message but have no text response.".into()
                    }),
            };
            (conv_id, reply)
        }
        Err(e) => {
            tracing::error!(channel_id, %conv_id, "Slack agent task failed: {e}");
            (conv_id, "I encountered an internal error. Your initial message is saved; check any external action before retrying.".into())
        }
    }
}

async fn checkpoint_channel_input(
    state: &AppState,
    conv: &rustykrab_core::types::Conversation,
    control: &ChannelTurnControl,
) {
    let ids: Vec<Uuid> = conv
        .messages
        .iter()
        .filter(|m| m.role == Role::User)
        .map(|m| m.id)
        .collect();
    match state.agent.store.inbound().retained(conv.id, &ids).await {
        Ok(()) => control.forget(&ids),
        Err(error) => tracing::error!("conversation saved but inbound checkpoint failed; recovery remains conservative: {error}"),
    }
}

/// Resolves on Ctrl-C or, on unix, SIGTERM (what `launchctl stop` and
/// `kill` send), so both run the same graceful shutdown. The SIGTERM
/// handler is installed when this is called, not when it is first polled.
fn shutdown_signal() -> impl std::future::Future<Output = ()> {
    #[cfg(unix)]
    let terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|e| {
            tracing::warn!(error = %e, "cannot listen for SIGTERM; only Ctrl-C shuts down");
        });
    async move {
        let ctrl_c = async {
            tokio::signal::ctrl_c()
                .await
                .expect("failed to listen for ctrl+c");
        };
        #[cfg(unix)]
        let terminate = async move {
            match terminate {
                Ok(mut signal) => {
                    signal.recv().await;
                }
                Err(()) => std::future::pending::<()>().await,
            }
        };
        #[cfg(not(unix))]
        let terminate = std::future::pending::<()>();
        let which = tokio::select! {
            _ = ctrl_c => "ctrl-c",
            _ = terminate => "SIGTERM",
        };
        tracing::info!(signal = which, "shutdown signal received");
    }
}

/// How long shutdown waits for the controller's runs in flight to finish
/// before it ends them: `RUSTYKRAB_DRAIN_SECS`, 20 by default.
fn drain_grace() -> std::time::Duration {
    parse_drain_secs(std::env::var("RUSTYKRAB_DRAIN_SECS").ok().as_deref())
}

fn parse_drain_secs(value: Option<&str>) -> std::time::Duration {
    const DEFAULT: u64 = 20;
    let secs = match value.map(str::trim) {
        None | Some("") => DEFAULT,
        Some(v) => v.parse().unwrap_or_else(|_| {
            tracing::warn!(
                value = v,
                "RUSTYKRAB_DRAIN_SECS is not whole seconds; using {DEFAULT}"
            );
            DEFAULT
        }),
    };
    std::time::Duration::from_secs(secs)
}

/// One pass of the daemon's tick timer. A failed tick is logged with the
/// class and consecutive count the controller recorded for it, read back
/// from `loop_status`, so the log says what `GET /api/version` says. A
/// refusal because another process holds `controller.lock` is not a
/// failure and is logged as the lock.
async fn run_control_tick(control: &dyn ControlHandle) {
    match control.tick().await {
        Err(rustykrab_core::Error::LockWaiting(message)) => tracing::info!(
            %message,
            "control tick skipped: another process holds controller.lock"
        ),
        Ok(report) => {
            if report.transitions > 0 || report.notices > 0 {
                tracing::info!(
                    leased = report.leased.len(),
                    reconciled = report.reconciled.len(),
                    transitions = report.transitions,
                    notices = report.notices,
                    "control tick"
                );
            }
        }
        Err(e) => {
            let (class, consecutive) = tick_failure(control);
            tracing::warn!(
                error = %e,
                class = %class,
                consecutive,
                "control tick failed"
            );
        }
    }
}

/// The one tick run at shutdown to reconcile the runs just interrupted.
/// A failure is logged with its class and consecutive count, the same way
/// `run_control_tick` logs one, and a `controller.lock` refusal likewise
/// as the lock, not a failure. A daemon whose loop last found the lock
/// `Waiting` never ticked, so it skips the tick rather than ask for one the
/// controller would refuse.
async fn run_final_control_tick(control: &dyn ControlHandle) {
    use rustykrab_control::handle::LockState;
    if control.loop_status().and_then(|s| s.lock) == Some(LockState::Waiting) {
        tracing::info!(
            "final control tick skipped: another process holds controller.lock and this daemon never ticked"
        );
        return;
    }
    match control.tick().await {
        Err(rustykrab_core::Error::LockWaiting(message)) => tracing::info!(
            %message,
            "final control tick skipped: another process holds controller.lock"
        ),
        Ok(report) => tracing::info!(
            reconciled = report.reconciled.len(),
            "interrupted runs reconciled"
        ),
        Err(e) => {
            let (class, consecutive) = tick_failure(control);
            tracing::warn!(
                error = %e,
                class = %class,
                consecutive,
                "final control tick failed"
            );
        }
    }
}

/// The class and consecutive count the controller recorded for the tick
/// that just failed, read back from `loop_status`.
fn tick_failure(control: &dyn ControlHandle) -> (String, u32) {
    let status = control.loop_status();
    let class = status
        .as_ref()
        .and_then(|s| s.last_failure_class.clone())
        .unwrap_or_else(|| "unknown".to_string());
    let consecutive = status.map_or(0, |s| s.consecutive_failed_ticks);
    (class, consecutive)
}

#[cfg(test)]
mod control_tick_log_tests {
    use super::*;
    use rustykrab_control::graph::FilingSource;
    use rustykrab_control::handle::{GraphView, LoopStatus, TickReport};
    use rustykrab_control::Provenance;
    use rustykrab_core::work::{PlanOutcome, WorkItemId, WorkPlan};
    use rustykrab_core::Error;
    use std::sync::Mutex;

    /// A controller whose every tick fails with a storage error, counting
    /// the failures the way the real one does.
    #[derive(Default)]
    struct FailingControl(Mutex<u32>);

    fn unused() -> Error {
        Error::Internal("not used by these tests".into())
    }

    #[async_trait::async_trait]
    impl ControlHandle for FailingControl {
        async fn file_plan(
            &self,
            _: WorkPlan,
            _: Provenance,
            _: FilingSource,
        ) -> Result<PlanOutcome, Error> {
            Err(unused())
        }
        async fn approve(&self, _: &str, _: &str) -> Result<Vec<WorkItemId>, Error> {
            Err(unused())
        }
        async fn reject(
            &self,
            _: &str,
            _: Option<String>,
            _: &str,
        ) -> Result<Vec<WorkItemId>, Error> {
            Err(unused())
        }
        async fn cancel(
            &self,
            _: &str,
            _: Option<String>,
            _: &str,
        ) -> Result<Vec<WorkItemId>, Error> {
            Err(unused())
        }
        async fn tick(&self) -> Result<TickReport, Error> {
            *self.0.lock().unwrap() += 1;
            Err(Error::Storage("database is locked".into()))
        }
        async fn graph(&self, _: &str) -> Result<GraphView, Error> {
            Err(unused())
        }
        fn loop_status(&self) -> Option<LoopStatus> {
            Some(LoopStatus {
                last_failure_class: Some("storage".into()),
                consecutive_failed_ticks: *self.0.lock().unwrap(),
                ..LoopStatus::default()
            })
        }
    }

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn failed_tick_logs_its_class_and_consecutive_count() {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let control = FailingControl::default();
        run_control_tick(&control).await;
        run_control_tick(&control).await;

        let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 2, "{log}");
        for (line, count) in lines.iter().zip(1..) {
            assert!(line.contains("control tick failed"), "{line}");
            assert!(line.contains("class=storage"), "{line}");
            assert!(line.contains(&format!("consecutive={count}")), "{line}");
            assert!(line.contains("database is locked"), "{line}");
        }
    }

    /// A controller whose loop is waiting on `controller.lock`: its tick
    /// refuses the way the real one does and records no failure. `lock` is
    /// what `loop_status` reports; `ticks` counts the calls to `tick`.
    #[derive(Default)]
    struct WaitingControl {
        lock: Option<rustykrab_control::handle::LockState>,
        ticks: Mutex<u32>,
        runs: usize,
    }

    #[async_trait::async_trait]
    impl ControlHandle for WaitingControl {
        async fn file_plan(
            &self,
            _: WorkPlan,
            _: Provenance,
            _: FilingSource,
        ) -> Result<PlanOutcome, Error> {
            Err(unused())
        }
        async fn approve(&self, _: &str, _: &str) -> Result<Vec<WorkItemId>, Error> {
            Err(unused())
        }
        async fn reject(
            &self,
            _: &str,
            _: Option<String>,
            _: &str,
        ) -> Result<Vec<WorkItemId>, Error> {
            Err(unused())
        }
        async fn cancel(
            &self,
            _: &str,
            _: Option<String>,
            _: &str,
        ) -> Result<Vec<WorkItemId>, Error> {
            Err(unused())
        }
        async fn tick(&self) -> Result<TickReport, Error> {
            *self.ticks.lock().unwrap() += 1;
            Err(Error::LockWaiting(
                "another process holds controller.lock; this controller is waiting on it and does not tick".into(),
            ))
        }
        async fn graph(&self, _: &str) -> Result<GraphView, Error> {
            Err(unused())
        }
        fn loop_status(&self) -> Option<LoopStatus> {
            Some(LoopStatus {
                lock: self.lock,
                runs_in_flight: self.runs,
                ..LoopStatus::default()
            })
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn waiting_tick_logs_the_lock_not_a_failure() {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        // No loop status yet: the final tick asks and meets the refusal.
        let control = WaitingControl::default();
        run_control_tick(&control).await;
        run_final_control_tick(&control).await;
        assert_eq!(*control.ticks.lock().unwrap(), 2);

        let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 2, "{log}");
        assert!(lines[0].contains("control tick skipped"), "{log}");
        assert!(lines[1].contains("final control tick skipped"), "{log}");
        for line in lines {
            assert!(line.contains("INFO"), "{line}");
            assert!(
                line.contains("another process holds controller.lock"),
                "{line}"
            );
            assert!(!line.contains("failed"), "{line}");
            assert!(!line.contains("class="), "{line}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn final_tick_is_skipped_when_the_loop_is_waiting() {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let control = WaitingControl {
            lock: Some(rustykrab_control::handle::LockState::Waiting),
            ..WaitingControl::default()
        };
        run_final_control_tick(&control).await;

        assert_eq!(*control.ticks.lock().unwrap(), 0, "tick was called");
        let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 1, "{log}");
        assert!(lines[0].contains("INFO"), "{log}");
        assert!(lines[0].contains("final control tick skipped"), "{log}");
        assert!(!lines[0].contains("failed"), "{log}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn drain_logs_its_wait_at_most_once_per_report_interval() {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        // Two runs never finish. The real drain polls every 250 ms and
        // reports every 5 s over a 20 s grace; scaled down by 20 that is
        // 12.5 ms polls, 250 ms reports and a 1 s grace, about 80 polls.
        let control = WaitingControl {
            runs: 2,
            ..WaitingControl::default()
        };
        let left = drain_polling(
            &control,
            std::time::Duration::from_secs(1),
            std::time::Duration::from_micros(12_500),
            std::time::Duration::from_millis(250),
        )
        .await;
        assert_eq!(left, 2);

        let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        let waits: Vec<&str> = log
            .lines()
            .filter(|l| l.contains("draining: waiting for runs in flight"))
            .collect();
        // One when draining starts, then at most one per 250 ms after it:
        // four in all, where logging every poll wrote about eighty.
        assert!((1..=4).contains(&waits.len()), "{log}");
        assert!(waits[0].contains("runs=2"), "{log}");
        assert!(waits[0].contains("secs_left=1"), "{log}");
        assert!(
            log.contains("runs still in flight after the drain grace"),
            "{log}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn failed_final_tick_logs_its_class_and_consecutive_count() {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        // Two timer ticks failed before shutdown; the final one is the third.
        let control = FailingControl(Mutex::new(2));
        run_final_control_tick(&control).await;

        let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 1, "{log}");
        let line = lines[0];
        assert!(line.contains("final control tick failed"), "{line}");
        assert!(line.contains("class=storage"), "{line}");
        assert!(line.contains("consecutive=3"), "{line}");
        assert!(line.contains("database is locked"), "{line}");
    }
}

/// Put the controller in its draining state and wait, up to `grace`, for
/// the runs in flight to finish (the tick loop keeps reconciling them).
/// Returns how many are still running.
async fn drain(control: &dyn ControlHandle, grace: std::time::Duration) -> usize {
    drain_polling(
        control,
        grace,
        std::time::Duration::from_millis(250),
        std::time::Duration::from_secs(5),
    )
    .await
}

/// [`drain`] with its intervals spelled out: poll every `poll`, and log the
/// wait when it starts and then at most once per `report_every`, so a 20 s
/// grace writes a handful of lines rather than one per poll.
async fn drain_polling(
    control: &dyn ControlHandle,
    grace: std::time::Duration,
    poll: std::time::Duration,
    report_every: std::time::Duration,
) -> usize {
    control.set_draining(true);
    let deadline = tokio::time::Instant::now() + grace;
    let mut last_report: Option<tokio::time::Instant> = None;
    loop {
        let in_flight = control.loop_status().map_or(0, |s| s.runs_in_flight);
        if in_flight == 0 {
            tracing::info!("controller drained");
            return 0;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            tracing::warn!(
                runs = in_flight,
                grace_secs = grace.as_secs(),
                "runs still in flight after the drain grace; ending them"
            );
            return in_flight;
        }
        if last_report.is_none_or(|at| now.duration_since(at) >= report_every) {
            tracing::info!(
                runs = in_flight,
                secs_left = deadline.duration_since(now).as_secs_f64().ceil() as u64,
                "draining: waiting for runs in flight"
            );
            last_report = Some(now);
        }
        tokio::time::sleep(poll).await;
    }
}

#[cfg(test)]
mod drain_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn drain_grace_defaults_to_twenty_seconds() {
        assert_eq!(parse_drain_secs(None), Duration::from_secs(20));
        assert_eq!(parse_drain_secs(Some(" ")), Duration::from_secs(20));
        assert_eq!(parse_drain_secs(Some("soon")), Duration::from_secs(20));
        assert_eq!(parse_drain_secs(Some("45")), Duration::from_secs(45));
        assert_eq!(parse_drain_secs(Some("0")), Duration::ZERO);
    }

    #[tokio::test]
    async fn drain_sets_draining_and_returns_once_nothing_runs() {
        let dir = std::env::temp_dir().join(format!("rk-drain-{}", uuid::Uuid::new_v4()));
        let store = rustykrab_store::Store::open(&dir, vec![9u8; 32]).expect("store opens");
        let controller = rustykrab_control::controller::Controller::new(
            store,
            Vec::new(),
            rustykrab_control::controller::ControllerConfig::default(),
        );
        let started = std::time::Instant::now();
        assert_eq!(drain(&controller, Duration::from_secs(20)).await, 0);
        assert!(started.elapsed() < Duration::from_secs(5));
        let status = controller.loop_status().unwrap();
        assert!(status.draining);
        let report = controller.tick().await.unwrap();
        assert!(report.leased.is_empty());
        drop(controller);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(all(test, unix))]
mod shutdown_signal_tests {
    use super::shutdown_signal;
    use std::time::Duration;

    #[tokio::test]
    async fn sigterm_resolves_the_shutdown_signal() {
        let signal = shutdown_signal();
        let sent = std::process::Command::new("kill")
            .args(["-TERM", &std::process::id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
        tokio::time::timeout(Duration::from_secs(10), signal)
            .await
            .expect("SIGTERM starts graceful shutdown");
    }
}

#[cfg(test)]
mod version_tests {
    use super::*;

    #[test]
    fn api_version_reports_what_dash_dash_version_prints() {
        let info = build_info();
        let commit = info.commit.expect("the build script stamps a commit");
        let date = info.build_date.expect("the build script stamps a date");
        assert_eq!(
            version_string(),
            format!("{} ({commit}, {date})", info.version)
        );
    }
}

#[cfg(test)]
mod channel_control_tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn post_reset_turn_waits_for_its_own_barrier() {
        let control = ChannelTurnControl::default();
        let old = control.generation();
        let first = control.begin_reset();
        let second = control.begin_reset();
        assert!(!control.is_current(old));
        control.finish_reset(first);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), control.enter(second))
                .await
                .is_err()
        );
        control.finish_reset(second);
        assert!(control.enter(second).await.is_some());
        assert!(control.enter(first).await.is_none());
    }

    #[test]
    fn reset_cancellation_uses_receive_time_ids_not_later_admissions() {
        let control = ChannelTurnControl::default();
        let before = Uuid::new_v4();
        let after = Uuid::new_v4();
        control.admit(before);
        control.begin_reset();
        let retired = control.take_admitted();
        control.admit(after);
        assert_eq!(retired, vec![before]);
        control.forget(&[before]);
        assert_eq!(control.take_admitted(), vec![after]);
    }
}

/// Background task: poll for due scheduled jobs and submit them to
/// the task queue.
///
/// Every 30 seconds, queries the job store for enabled jobs whose
/// `next_run_at` has passed. Each due job is submitted to the shared
/// task queue with a dedup key so a long-running job cannot be picked
/// up again on the next poll cycle.
async fn job_executor_loop(store: rustykrab_store::Store, queue: task_queue::TaskQueue) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));

    loop {
        interval.tick().await;

        let now = Utc::now();
        let due_jobs = match store.jobs().get_due_jobs(now).await {
            Ok(jobs) => jobs,
            Err(e) => {
                tracing::warn!(error = %e, "failed to query due jobs");
                continue;
            }
        };

        for job in due_jobs {
            if job.execution.is_some() {
                tracing::warn!(job_id=%job.id,"managed schedule withheld: durable cron executor is disabled");
                continue;
            }
            let request = task_queue::TaskRequest {
                prompt: job.task.clone(),
                source: task_queue::TaskSource::Cron {
                    job_id: job.id.clone(),
                    channel: job.channel.clone(),
                    chat_id: job.chat_id.clone(),
                    thread_id: job.thread_id.clone(),
                },
                dedupe_key: Some(format!("cron:{}", job.id)),
            };

            if let Err(e) = queue.submit(request).await {
                tracing::error!(job_id = %job.id, "failed to submit job to task queue: {e}");
            }
        }
    }
}

/// Load orchestration config from file or defaults.
///
/// Priority:
/// 1. `data_dir/orchestration.toml` — full custom config
/// 2. Env vars for key settings
/// 3. Fallback to defaults
fn load_orchestration_config(data_dir: &std::path::Path) -> anyhow::Result<OrchestrationConfig> {
    let config_path = data_dir.join("orchestration.toml");
    if config_path.exists() {
        let contents = std::fs::read_to_string(&config_path)?;
        let config: OrchestrationConfig = toml::from_str(&contents)?;
        tracing::info!("loaded orchestration config from {}", config_path.display());
        return Ok(config);
    }

    let mut config = OrchestrationConfig::default();

    // Allow env var overrides for key settings.
    if let Ok(val) = std::env::var("ORCHESTRATION_MAX_RECURSION_DEPTH") {
        if let Ok(depth) = val.parse() {
            config.max_recursion_depth = depth;
        }
    }
    if let Ok(val) = std::env::var("ORCHESTRATION_CONSISTENCY_SAMPLES") {
        if let Ok(samples) = val.parse() {
            config.consistency_samples = samples;
        }
    }
    if let Ok(val) = std::env::var("ORCHESTRATION_PIPELINE_TIMEOUT_SECS") {
        if let Ok(secs) = val.parse() {
            config.pipeline_timeout_secs = secs;
        }
    }
    if let Ok(val) = std::env::var("ORCHESTRATION_MODEL_CALL_TIMEOUT_SECS") {
        if let Ok(secs) = val.parse() {
            config.model_call_timeout_secs = secs;
        }
    }

    Ok(config)
}

/// Resolve the effective `max_context_tokens` value.
///
/// Priority:
/// 1. `RUSTYKRAB_MAX_CONTEXT_TOKENS` env var when set to a positive integer
/// 2. `max_context_tokens` named in `harness.toml`, via `profile_set`
/// 3. Provider-aware default: 32k for Ollama (local inference with
///    limited GPU memory), 128k for everything else (cloud models)
///
/// Step 2 is the one that was missing. A `max_context_tokens` written in
/// `harness.toml` was loaded and then immediately overwritten by the
/// provider default — silently, so a profile asking for a small window got
/// a large one and nothing said why.
fn resolve_max_context_tokens(provider_name: &str, profile_set: Option<usize>) -> usize {
    if let Some(v) = std::env::var("RUSTYKRAB_MAX_CONTEXT_TOKENS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&v| v > 0)
    {
        return v;
    }
    if let Some(v) = profile_set.filter(|&v| v > 0) {
        return v;
    }
    match provider_name {
        "ollama" => 32_000,
        _ => 128_000,
    }
}

/// A positive integer from the environment variable `key`, else `None`.
fn positive_env(key: &str) -> Option<usize> {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&v| v > 0)
}

/// Choose where live credential values are kept.
///
/// The platform's own secure store by default. `RUSTYKRAB_CREDENTIAL_BACKEND=memory`
/// substitutes an in-process one, which exists so the evaluation harness can
/// exercise the credential flow without a keychain — the same shape as
/// `RUSTYKRAB_PROVIDER=scripted` and `RUSTYKRAB_TOOL_STUBS`, and warned about
/// just as loudly, because a real deployment running this keeps every
/// credential in memory and loses them all on restart.
fn credential_backend_from_env(
) -> std::sync::Arc<dyn rustykrab_store::credential_backend::CredentialBackend> {
    match std::env::var("RUSTYKRAB_CREDENTIAL_BACKEND")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "memory" => {
            tracing::warn!(
                "RUSTYKRAB_CREDENTIAL_BACKEND=memory — credentials are held in \
                 memory only, are lost on restart, and are protected by nothing. \
                 This is the evaluation harness switch and must never be set on a \
                 real deployment."
            );
            std::sync::Arc::new(rustykrab_store::credential_backend::MemoryBackend::new())
        }
        _ => rustykrab_store::credential_backend::default_backend(),
    }
}

/// Load harness profile from file or env var preset.
///
/// Priority:
/// 1. `data_dir/harness.toml` — full custom profile
/// 2. `RUSTYKRAB_HARNESS` env var — one of: default, coding, research, creative
/// 3. Fallback to default profile
///
/// Returns the profile, the context budget it named, and every key it
/// named.
///
/// The last two exist because `HarnessProfile` defaults every field, so a
/// loaded profile alone cannot tell "the operator wants 6000" from "the
/// operator said nothing and serde filled in a default". The context
/// resolver and the harness router both need that distinction, and both
/// were silently overriding stated choices without it.
/// `harness.toml` keys a local model's `models.toml` entry replaces.
const MODEL_OWNED_HARNESS_KEYS: [&str; 5] = [
    "max_context_tokens",
    "compaction_context_ceiling",
    "compaction_expand_ctx",
    "compaction_strategy",
    "compaction_threshold_pct",
];

fn load_harness_profile(
    data_dir: &std::path::Path,
) -> anyhow::Result<(HarnessProfile, Option<usize>, Vec<String>)> {
    let profile_path = data_dir.join("harness.toml");
    if profile_path.exists() {
        let contents = std::fs::read_to_string(&profile_path)?;
        let profile: HarnessProfile = toml::from_str(&contents)?;
        let table = contents.parse::<toml::Table>().ok();
        let explicit = table
            .as_ref()
            .and_then(|t| t.get("max_context_tokens").and_then(|v| v.as_integer()))
            .map(|v| v as usize);
        // Every key the file named. The router uses this to tell a stated
        // choice from a serde default, which it otherwise cannot do.
        let named = table
            .map(|t| t.keys().cloned().collect())
            .unwrap_or_default();
        return Ok((profile, explicit, named));
    }

    let preset = std::env::var("RUSTYKRAB_HARNESS").unwrap_or_else(|_| "default".to_string());
    let profile = match preset.to_lowercase().as_str() {
        "coding" => HarnessProfile::coding(),
        "research" => HarnessProfile::research(),
        "creative" => HarnessProfile::creative(),
        _ => HarnessProfile::default(),
    };

    // A preset names nothing of its own, so the provider default applies
    // and the router is free to choose.
    Ok((profile, None, Vec::new()))
}

/// Handle `skill list` and `skill install <path>` subcommands.
fn handle_skill_subcommand(data_dir: &std::path::Path, args: &[String]) -> anyhow::Result<()> {
    let skills_dir = data_dir.join("skills");
    std::fs::create_dir_all(&skills_dir)?;

    let sub = args.first().map(|s| s.as_str()).unwrap_or("list");
    match sub {
        "list" => {
            let skills = rustykrab_skills::load_skills_from_dir(&skills_dir)?;
            if skills.is_empty() {
                println!("No skills installed.");
                println!("  Skills directory: {}", skills_dir.display());
                println!("  Place skill directories containing SKILL.md here.");
                return Ok(());
            }
            println!("{:<24} {:<10} DESCRIPTION", "NAME", "STATUS");
            println!("{}", "-".repeat(60));
            for s in &skills {
                let status = if s.validation.is_satisfied() {
                    "ready"
                } else {
                    "unmet"
                };
                println!(
                    "{:<24} {:<10} {}",
                    s.frontmatter.name, status, s.frontmatter.description
                );
                if !s.validation.missing_env.is_empty() {
                    println!("  missing env: {}", s.validation.missing_env.join(", "));
                }
                if !s.validation.missing_bins.is_empty() {
                    println!("  missing bins: {}", s.validation.missing_bins.join(", "));
                }
            }
        }
        "install" => {
            let src = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("usage: skill install <path>"))?;
            let src_path = std::path::Path::new(src);
            if !src_path.is_dir() {
                anyhow::bail!("source path is not a directory: {}", src_path.display());
            }
            let skill_md = src_path.join("SKILL.md");
            if !skill_md.is_file() {
                anyhow::bail!("no SKILL.md found in {}", src_path.display());
            }
            let name = src_path
                .file_name()
                .ok_or_else(|| anyhow::anyhow!("cannot determine skill name from path"))?;
            let dest = skills_dir.join(name);
            copy_dir_recursive(src_path, &dest)?;
            println!("Installed skill to {}", dest.display());
        }
        _ => {
            eprintln!("Unknown skill subcommand: {sub}");
            eprintln!("Usage:");
            eprintln!("  rustykrab-cli skill list              List installed skills");
            eprintln!("  rustykrab-cli skill install <path>    Install a skill directory");
            std::process::exit(1);
        }
    }
    Ok(())
}

// --- Credential resolution helpers ---
// These use the central registry (rustykrab_store::registry) for the
// env-var → OS-keychain → SecretStore lookup chain.

/// Resolve the bearer auth token for the gateway.
///
/// Uses the registry to check env / keychain / store, then generates
/// a new token if none exists.
/// `rustykrab pair` — mint a one-time code for a phone to redeem.
///
/// Prints the code and the QR payload the app scans. Runs against the same
/// data directory as the daemon; the daemon does not need to be running,
/// since the code lives in the shared database.
/// `dream report [N] [--json]` — what the outer loop has been finding.
///
/// The phase gate in `DREAMING.md` is "reports show real, actionable
/// patterns". Without a way to read the passes back, answering that means
/// grepping rotated daemon logs, so the gate cannot honestly be evaluated
/// and the loop's most important output is its least accessible one.
/// The post-condition probes this deployment can actually run.
///
/// Which effects a skill *claims* comes from its `SKILL.md`; which effects
/// this machine can *observe* comes from here. A check naming nothing in
/// this registry yields no contract at all, so the run falls back to the
/// behavioural signal — see `rustykrab_core::post_condition` for why that
/// is the only safe answer.
///
/// Deliberately short. A probe has to observe the effect through a path
/// independent of the run, which rules out the easy version (ask the
/// tracer whether the tool was called) and means each one is real work.
/// These two are the ones that can be written honestly today; a calendar
/// or mailbox probe belongs with the crate that already owns that client.
fn build_probe_registry(
    data_dir: &std::path::Path,
    memory: Arc<dyn rustykrab_core::MemoryBackend>,
) -> rustykrab_core::ProbeRegistry {
    rustykrab_core::ProbeRegistry::new()
        // "the briefing was written to the vault"
        .with(Arc::new(rustykrab_core::FilePresence::new(
            "daily_briefing_written",
            data_dir.join("briefings").join("latest.md"),
        )))
        // "the run committed something to memory"
        .with(Arc::new(rustykrab_core::MemoryWritten::new(
            "memory_written",
            memory,
        )))
}

async fn handle_dream_subcommand(
    data_dir: &std::path::Path,
    args: &[String],
) -> anyhow::Result<()> {
    let json = args.iter().any(|a| a == "--json");
    let limit: u32 = args
        .iter()
        .find(|a| !a.starts_with('-'))
        .and_then(|a| a.parse().ok())
        .unwrap_or(1);

    let master_key = match rustykrab_store::keychain::resolve_master_key() {
        Ok(key) => key,
        Err(e) => {
            eprintln!("ERROR: {e}");
            std::process::exit(1);
        }
    };
    let store = rustykrab_store::Store::open(data_dir.join("db"), master_key)?;
    let reports = store.dream_reports().recent(limit.max(1)).await?;

    if reports.is_empty() {
        // Distinguish the two ways this is empty, because they call for
        // opposite responses: one is "wait", the other is "you have not
        // turned it on".
        let capture_on = std::env::var("RUSTYKRAB_OUTCOME_CAPTURE")
            .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "True"))
            .unwrap_or(false);
        if capture_on {
            println!("no analysis passes recorded yet -- the worker runs only after the system has been quiet");
        } else {
            println!("outcome capture is off; set RUSTYKRAB_OUTCOME_CAPTURE=1 to enable it");
            println!("note: the daemon reads this from its environment, so on macOS it must be");
            println!("      set in the LaunchAgent plist, not just the shell");
        }
        return Ok(());
    }

    for report in &reports {
        if json {
            println!("{}", report.report);
        } else {
            println!(
                "{}  ({} records, {})",
                report.generated_at.to_rfc3339(),
                report.total_records,
                report.readiness
            );
            println!("{}", report.summary);
            println!();
        }
    }
    Ok(())
}

async fn handle_pair_subcommand(data_dir: &std::path::Path) -> anyhow::Result<()> {
    let master_key = match rustykrab_store::keychain::resolve_master_key() {
        Ok(key) => key,
        Err(e) => {
            eprintln!("ERROR: {e}");
            std::process::exit(1);
        }
    };
    let store = rustykrab_store::Store::open(data_dir.join("db"), master_key)?;
    let devices = store.devices();
    let _ = devices.sweep_expired_codes().await;
    let code = devices.mint_pairing_code().await?;

    // The URL the app should talk to. On a tailnet this is the ts.net
    // hostname; there is no way to detect that from here, so it is
    // overridable and defaults to the loopback the daemon binds.
    let url = std::env::var("RUSTYKRAB_PUBLIC_URL").unwrap_or_else(|_| {
        let port = std::env::var("RUSTYKRAB_PORT").unwrap_or_else(|_| "3000".to_string());
        format!("http://127.0.0.1:{port}")
    });

    // Bare code on stdout's first line so scripts can read it; the QR
    // payload follows for the app to scan.
    println!("{code}");
    println!();
    println!("  Pairing code: {code}");
    println!("  Valid for 5 minutes, single use.");
    println!();
    println!(
        "  QR payload: {}",
        serde_json::json!({ "url": url, "code": code })
    );
    println!();
    if url.contains("127.0.0.1") {
        println!(
            "  Note: that URL is loopback-only. Set RUSTYKRAB_PUBLIC_URL to your\n  \
             tailnet hostname (https://<mac>.<tailnet>.ts.net) before pairing a phone."
        );
    }
    Ok(())
}

/// Parse an optional env var, warning (rather than failing) on garbage.
fn env_parse<T: std::str::FromStr>(key: &str) -> Option<T> {
    let raw = std::env::var(key).ok()?;
    match raw.trim().parse::<T>() {
        Ok(v) => Some(v),
        Err(_) => {
            tracing::warn!(%key, value = %raw, "ignoring unparseable env var");
            None
        }
    }
}

async fn resolve_auth_token(store: &rustykrab_store::Store) -> String {
    let spec = rustykrab_store::registry::lookup("rustykrab_auth_token")
        .expect("rustykrab_auth_token must be in the registry");

    if let Some(token) = rustykrab_store::registry::resolve(spec, &store.secrets()).await {
        tracing::info!("auth token resolved via registry");
        return token;
    }

    // Not found anywhere — generate a new token and persist it.
    let token = rustykrab_gateway::generate_token();
    tracing::info!("generated new auth token — persisting for future restarts");
    println!("\n  Auth token (also saved to credential store): {token}\n");

    let svc = rustykrab_store::registry::keychain_service();
    if rustykrab_store::keychain::keychain_available() {
        let _ = rustykrab_store::keychain::set_credential(svc, spec.keychain_account, &token);
    }
    let _ = store.secrets().upsert_system(spec.store_name, &token).await;
    token
}

/// Resolve the Anthropic API key.
///
/// Uses the registry to check env / keychain / store.
async fn resolve_api_key(store: &rustykrab_store::Store) -> String {
    let spec = rustykrab_store::registry::lookup("anthropic_api_key")
        .expect("anthropic_api_key must be in the registry");

    if let Some(key) = rustykrab_store::registry::resolve(spec, &store.secrets()).await {
        tracing::info!("API key resolved via registry");
        return key;
    }

    if cfg!(target_os = "macos") {
        tracing::error!(
            "ANTHROPIC_API_KEY not set. Set the env var, store it via the secrets API, \
             or add it to the OS credential store (rustykrab-cli keychain set {}).",
            spec.keychain_account,
        );
    } else {
        tracing::error!(
            "ANTHROPIC_API_KEY not set. Set the env var or store it via the \
             gateway secrets API."
        );
    }
    String::new()
}

/// Handle `keychain status`, `keychain migrate`, and `keychain set` subcommands.
///
/// These let the user verify Keychain connectivity, migrate legacy keychain
/// items to the Data Protection Keychain, and manually seed credentials.
async fn handle_keychain_subcommand(
    data_dir: &std::path::Path,
    args: &[String],
) -> anyhow::Result<()> {
    let sub = args.first().map(|s| s.as_str()).unwrap_or("status");

    match sub {
        "status" => {
            let available = rustykrab_store::keychain::keychain_available();
            println!(
                "OS credential store: {}",
                if available {
                    "available (macOS Data Protection Keychain)"
                } else {
                    "not supported on this platform"
                }
            );

            if !available {
                println!(
                    "\nThe `keychain` subcommand is macOS-only. On Linux/Docker, \
                     set RUSTYKRAB_MASTER_KEY and the per-credential RUSTYKRAB_* \
                     env vars (or write secrets to the encrypted store via the \
                     gateway secrets API). See the README for details."
                );
                return Ok(());
            }

            // Master key (separate service).
            let master_status = match rustykrab_store::keychain::get_credential(
                "com.rustykrab.master-key",
                "rustykrab-encryption-key",
            ) {
                Ok(Some(_)) => "present",
                Ok(None) => "not set",
                Err(_) => "error",
            };

            let svc = rustykrab_store::registry::keychain_service();
            println!(
                "\n{:<25} {:<25} {:<10} STATUS",
                "CREDENTIAL", "ACCOUNT", "REQUIRED"
            );
            println!("{}", "-".repeat(75));
            println!(
                "{:<25} {:<25} {:<10} {}",
                "Master key", "rustykrab-encryption-key", "-", master_status
            );

            // All registry entries.
            for spec in rustykrab_store::registry::REGISTRY {
                let status =
                    match rustykrab_store::keychain::get_credential(svc, spec.keychain_account) {
                        Ok(Some(_)) => "present",
                        Ok(None) => "not set",
                        Err(_) => "error",
                    };
                let req = if spec.required { "yes" } else { "no" };
                println!(
                    "{:<25} {:<25} {:<10} {}",
                    spec.description, spec.keychain_account, req, status
                );
            }
            println!();
        }

        "set" => {
            // Build the list of accepted names from the registry.
            let known_names: Vec<&str> = rustykrab_store::registry::REGISTRY
                .iter()
                .map(|s| s.keychain_account)
                .collect();
            let names_list = known_names.join(", ");

            let name = args.get(1).ok_or_else(|| {
                anyhow::anyhow!(
                    "usage: rustykrab-cli keychain set <name> <value>\n  \
                     names: {names_list}, or <service>:<account>"
                )
            })?;
            let value = args.get(2).ok_or_else(|| {
                anyhow::anyhow!("usage: rustykrab-cli keychain set <name> <value>")
            })?;

            if !rustykrab_store::keychain::keychain_available() {
                anyhow::bail!(
                    "the `keychain` subcommand is macOS-only. On Linux/Docker, \
                     set the credential's RUSTYKRAB_* env var or write to the \
                     encrypted store via the gateway secrets API."
                );
            }

            let svc = rustykrab_store::registry::keychain_service();

            // Look up the name in the registry first, then fall back to
            // arbitrary service:account pairs.
            let (service, account, store_name) =
                if let Some(spec) = rustykrab_store::registry::lookup_by_account(name) {
                    (svc, spec.keychain_account, Some(spec.store_name))
                } else if let Some((s, a)) = name.split_once(':') {
                    (s, a, None)
                } else {
                    anyhow::bail!(
                        "unknown credential name '{name}'. \
                         Use: {names_list}, or <service>:<account>"
                    );
                };

            rustykrab_store::keychain::set_credential(service, account, value)
                .map_err(|e| anyhow::anyhow!("failed to store: {e}"))?;
            println!("Stored in credential store: {service}/{account}");

            // Also persist to the encrypted store if the DB exists.
            if let Some(sn) = store_name {
                let db_path = data_dir.join("db");
                if db_path.exists() {
                    if let Ok(master_key) = rustykrab_store::keychain::resolve_master_key() {
                        if let Ok(store) = rustykrab_store::Store::open(&db_path, master_key) {
                            let _ = store.secrets().upsert_system(sn, value).await;
                            println!("Also stored in encrypted store as '{sn}'");
                        }
                    }
                }
            }
        }

        "migrate" => {
            if !rustykrab_store::keychain::keychain_available() {
                anyhow::bail!(
                    "the `keychain migrate` subcommand is macOS-only. On \
                     Linux/Docker, credentials live in env vars or the \
                     encrypted store — there is no OS keychain to migrate to."
                );
            }

            println!("Migrating credentials to OS credential store...\n");

            // Re-resolve master key — this ensures it is stored in the credential store.
            match rustykrab_store::keychain::resolve_master_key() {
                Ok(_) => println!("  master key: OK"),
                Err(e) => println!("  master key: FAILED ({e})"),
            }

            // Migrate all registry secrets from the encrypted store.
            let db_path = data_dir.join("db");
            if db_path.exists() {
                if let Ok(master_key) = rustykrab_store::keychain::resolve_master_key() {
                    if let Ok(store) = rustykrab_store::Store::open(&db_path, master_key) {
                        let svc = rustykrab_store::registry::keychain_service();
                        for spec in rustykrab_store::registry::REGISTRY {
                            if let Ok(val) = store.secrets().get(spec.store_name).await {
                                match rustykrab_store::keychain::set_credential(
                                    svc,
                                    spec.keychain_account,
                                    &val,
                                ) {
                                    Ok(()) => {
                                        println!("  {}: migrated", spec.description)
                                    }
                                    Err(e) => {
                                        println!("  {}: FAILED ({e})", spec.description)
                                    }
                                }
                            } else {
                                println!(
                                    "  {}: not in store (set via 'keychain set {}')",
                                    spec.description, spec.keychain_account
                                );
                            }
                        }
                    }
                }
            } else {
                println!(
                    "  No database found at {} — skipping store migration",
                    db_path.display()
                );
            }

            println!("\nMigration complete. Restart rustykrab-cli to verify.");
        }

        _ => {
            eprintln!("Unknown keychain subcommand: {sub}");
            eprintln!("Usage:");
            eprintln!("  rustykrab-cli keychain status              Show credential store status");
            eprintln!("  rustykrab-cli keychain set <name> <value>  Store a credential");
            eprintln!(
                "  rustykrab-cli keychain migrate             Migrate store to OS credential store"
            );
            eprintln!();
            eprint!("Credential names: ");
            let names: Vec<&str> = rustykrab_store::registry::REGISTRY
                .iter()
                .map(|s| s.keychain_account)
                .collect();
            eprintln!("{}, or <service>:<account>", names.join(", "));
            std::process::exit(1);
        }
    }

    Ok(())
}

/// Recursively copy a directory.
fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dest_path = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &dest_path)?;
        } else {
            std::fs::copy(entry.path(), &dest_path)?;
        }
    }
    Ok(())
}

/// Carries credential-request events to both parties.
///
/// Filing goes outward to the user (APNs, when configured). Fulfilling
/// goes back inward to the agent, by queueing a wake for the conversation
/// that asked. Keeping both on one notifier means the store has a single
/// hook and neither half can be wired without the other.
struct CredentialNotifier {
    push: Option<Arc<dyn rustykrab_store::RequestNotifier>>,
    /// Filled once the task queue exists. `TaskQueue` needs `AppState`,
    /// which is built after the store, so this cannot be a plain field.
    queue: Arc<std::sync::OnceLock<task_queue::TaskQueue>>,
}

impl std::fmt::Debug for CredentialNotifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialNotifier")
            .field("push", &self.push.is_some())
            .field("queue_ready", &self.queue.get().is_some())
            .finish()
    }
}

impl CredentialNotifier {
    /// Queue a resume of `conversation_id`. Detached for the reason given in
    /// `request_fulfilled`: the store write that triggered it must not wait.
    fn wake(&self, conversation_id: &str, what: &str, request: task_queue::TaskRequest) {
        let Some(queue) = self.queue.get() else {
            tracing::warn!(
                what,
                conversation_id,
                "answer arrived before the task queue was ready — not resuming"
            );
            return;
        };
        let queue = queue.clone();
        let what = what.to_string();
        tokio::spawn(async move {
            if let Err(e) = queue.submit(request).await {
                tracing::error!(what = %what, "could not queue wake: {e}");
            }
        });
    }
}

impl rustykrab_store::RequestNotifier for CredentialNotifier {
    fn request_filed(&self, credential_name: &str, action: &str) {
        if let Some(push) = &self.push {
            push.request_filed(credential_name, action);
        }
    }

    fn request_fulfilled(
        &self,
        conversation_id: Option<&str>,
        credential_name: &str,
        service: Option<&str>,
    ) {
        let Some(conversation_id) = conversation_id else {
            // Filed outside a runner scope. The credential is stored and
            // usable; there is simply no turn to return to.
            tracing::debug!(
                credential = %credential_name,
                "credential supplied, but the request recorded no conversation — nothing to wake"
            );
            return;
        };
        let Some(queue) = self.queue.get() else {
            tracing::warn!(
                credential = %credential_name,
                "credential supplied before the task queue was ready — not resuming"
            );
            return;
        };

        let request = task_queue::TaskRequest {
            prompt: task_queue::credential_wake_prompt(credential_name, service),
            source: task_queue::TaskSource::CredentialFulfilled {
                conversation_id: conversation_id.to_string(),
                credential_name: credential_name.to_string(),
            },
            // One wake per conversation. A request answered with two
            // fields, or two requests answered together, must not start
            // two agent runs over the same history.
            dedupe_key: Some(format!("credential-wake:{conversation_id}")),
        };

        // `request_fulfilled` is synchronous and must not block the write
        // that triggered it, so the submit is detached. Losing it costs
        // the resume, never the credential.
        let queue = queue.clone();
        let name = credential_name.to_string();
        tokio::spawn(async move {
            if let Err(e) = queue.submit(request).await {
                tracing::error!(credential = %name, "could not queue credential wake: {e}");
            }
        });
    }

    fn payment_authorized(
        &self,
        conversation_id: Option<&str>,
        request: &rustykrab_store::PaymentRequest,
    ) {
        let Some(conversation_id) = conversation_id else {
            tracing::debug!(
                request = %request.id,
                "payment approved, but the request recorded no conversation — nothing to wake"
            );
            return;
        };
        let task = task_queue::TaskRequest {
            prompt: task_queue::payment_wake_prompt(
                &request.merchant,
                &request.amount.to_string(),
                &request.origin,
            ),
            source: task_queue::TaskSource::PaymentAuthorized {
                conversation_id: conversation_id.to_string(),
                request_id: request.id.clone(),
            },
            // Shares the credential wake's key: either kind of answer
            // resumes the same stalled turn, and two runs over one
            // conversation's history must never start together.
            dedupe_key: Some(format!("credential-wake:{conversation_id}")),
        };
        self.wake(conversation_id, "payment approval", task);
    }
}

#[cfg(test)]
mod cron_inheritance_tests {
    use super::inherit_channel_for_create;
    use rustykrab_core::types::Conversation;
    use uuid::Uuid;

    fn empty_conv() -> Conversation {
        Conversation {
            id: Uuid::new_v4(),
            messages: Vec::new(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            title: None,
            summary: None,
            detected_profile: None,
            channel_source: None,
            channel_id: None,
            channel_thread_id: None,
        }
    }

    fn channel_conv(source: &str, id: &str, thread: Option<&str>) -> Conversation {
        let mut c = empty_conv();
        c.channel_source = Some(source.to_string());
        c.channel_id = Some(id.to_string());
        c.channel_thread_id = thread.map(|s| s.to_string());
        c
    }

    #[test]
    fn caller_args_win_over_inherited() {
        let conv = channel_conv("telegram", "999", Some("7"));
        let (ch, cid, tid) =
            inherit_channel_for_create(Some("slack"), Some("CABC"), Some("ts.1"), Some(&conv));
        assert_eq!(ch.as_deref(), Some("slack"));
        assert_eq!(cid.as_deref(), Some("CABC"));
        assert_eq!(tid.as_deref(), Some("ts.1"));
    }

    #[test]
    fn missing_args_fall_back_to_conversation() {
        // The exact bug: model creates a cron from a Telegram chat without
        // passing channel/chat_id; the conversation's channel_source must
        // bridge that gap so the job persists with a delivery target.
        let conv = channel_conv("telegram", "42", Some("9"));
        let (ch, cid, tid) = inherit_channel_for_create(None, None, None, Some(&conv));
        assert_eq!(ch.as_deref(), Some("telegram"));
        assert_eq!(cid.as_deref(), Some("42"));
        assert_eq!(tid.as_deref(), Some("9"));
    }

    #[test]
    fn partial_args_fill_remaining_from_conversation() {
        // Caller passed channel only (e.g. "make this a Slack job") but
        // forgot chat_id — inherit chat_id from the active conversation
        // rather than persisting a half-configured job.
        let conv = channel_conv("telegram", "42", Some("9"));
        let (ch, cid, tid) = inherit_channel_for_create(Some("slack"), None, None, Some(&conv));
        assert_eq!(ch.as_deref(), Some("slack"));
        // chat_id falls back to conv even though the channel switched —
        // not perfect (Slack chat_ids look different), but better than
        // dropping every fire on the floor. The model can override.
        assert_eq!(cid.as_deref(), Some("42"));
        assert_eq!(tid.as_deref(), Some("9"));
    }

    #[test]
    fn no_session_and_no_args_yields_all_none() {
        let (ch, cid, tid) = inherit_channel_for_create(None, None, None, None);
        assert!(ch.is_none());
        assert!(cid.is_none());
        assert!(tid.is_none());
    }

    #[test]
    fn empty_conversation_doesnt_inherit_anything() {
        let conv = empty_conv();
        let (ch, cid, tid) = inherit_channel_for_create(None, None, None, Some(&conv));
        assert!(ch.is_none());
        assert!(cid.is_none());
        assert!(tid.is_none());
    }
}
