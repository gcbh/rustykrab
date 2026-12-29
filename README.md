# RustyKrab (Rust)

A security-first, modular AI agent gateway written in Rust. RustyKrab runs a long-lived agent loop backed by Claude (Anthropic) or local Ollama models, exposes it over a loopback HTTP+SSE gateway, and bridges it to Telegram, Signal, Slack, WebChat, and MCP clients. The agent has access to 40+ built-in tools spanning filesystem, web, browser automation, code execution, scheduling, media, and a hybrid retrieval memory (vector + BM25 + temporal + graph).

Built from scratch to address the architectural security flaws in the original Node.js version — no shared-memory single process, no plaintext credentials, no unsandboxed tool execution, ed25519-signed skill packages, and per-conversation least-privilege capability scoping.

## Prerequisites

- **Rust 1.75+** (install via [rustup](https://rustup.rs))
- **One of:**
  - An [Anthropic API key](https://console.anthropic.com/) for Claude
  - [Ollama](https://ollama.com) installed locally for open-source models

## Installation

```bash
git clone https://github.com/gcbh/rustycrab.git
cd rustycrab
make              # release build (+ codesign on macOS)
make debug        # debug build (+ codesign on macOS)
```

The binary will be at `target/release/rustykrab-cli`.

On macOS, `make` automatically ad-hoc codesigns the binary with the
`keychain-access-groups` entitlement required by the Data Protection Keychain.
You can also run `make codesign` or `make codesign-debug` separately.

### macOS LaunchAgent installation

For a signed release bundle, install the app and register its per-user
LaunchAgent with:

```bash
scripts/install.sh /path/to/RustyKrab.app
```

The installer verifies the bundle signature, installs it under
`~/Applications/RustyKrab.app`, preserves the previous bundle for rollback,
and starts `com.gcbh.rustykrab` at login. Use `scripts/uninstall.sh` to remove
the agent while retaining the app and data, or `scripts/uninstall.sh --purge`
to remove the app bundle as well. `--allow-adhoc` is available only for local
development builds; published releases should pass strict signature
verification.

## Quick Start

### Option A: Run with Claude (recommended)

```bash
export ANTHROPIC_API_KEY=sk-ant-your-key-here
cargo run --release -p rustykrab-cli
```

On first launch, the CLI generates and prints an auth token. Save it:

```
  RUSTYKRAB_AUTH_TOKEN=64-char-hex-token
```

### Option B: Run with a local model via Ollama

```bash
# Pull a model (Gemma 4 26B recommended for tool-use)
ollama pull gemma4:26b

# Start RustyKrab with Ollama
export RUSTYKRAB_PROVIDER=ollama
cargo run --release -p rustykrab-cli
```

### Option C: Run against any OpenAI-compatible server

Works with `llama-server` (llama.cpp), mistral.rs, vllm-mlx, `mlx_lm.server`,
LM Studio's headless daemon, exo, and OpenAI-compatible hosted APIs.

```bash
llama-server -m model.gguf --jinja --cache-reuse 256 -np 1 -c 32768 --port 8080

export RUSTYKRAB_PROVIDER=llama-server
export OPENAI_BASE_URL=http://localhost:8080
export OPENAI_MODEL=my-model
cargo run --release -p rustykrab-cli
```

Size the context deliberately: the system prompt plus the built-in tool
schemas is roughly 8k tokens before any conversation, and `-np N` divides the
context between N slots. `--jinja` is required for tool calling.

Point `OPENAI_BASE_URL` at another machine on the LAN or tailnet to run
inference on separate hardware — see [Delegating to a peer node](#delegating-to-a-peer-node)
below to also delegate whole *agent tasks*, not just inference, to that
machine.

#### Local models (`models.toml`)

Everything that is a property of a local model rather than of the harness is
set in one operator-owned file, `<data dir>/models.toml`, keyed by the model's
tag. The chat agent, the memory distiller, the local workers, sub-agents and
the evaluation harness all read a model's settings from it, so a window is
named once:

```toml
# Applies to every local model without an entry of its own.
[default]
context_window = 32768

# Names only what differs from [default].
[models."qwen3.8:27b-mlx"]
context_window = 32768
compaction_strategy = "structured-message-tail"

[models."gemma4:26b"]
context_window = 131072
```

| Field | Default | Meaning |
|---|---|---|
| `context_window` | `131072` | The window in tokens: the `num_ctx` on every request, the compaction budget and its ceiling (4096 to 262144) |
| `output_tokens` | `4096` | A turn's output allowance (`num_predict`; `max_tokens` on an OpenAI-compatible local server) |
| `keep_alive` | `30m` | How long the server keeps the model resident (Ollama duration syntax; `"server"` takes Ollama's default) |
| `temperature`, `top_p`, `think` | each caller's | Unset keeps each caller's own: the chat agent samples at 0.1 and decides thinking per model, the local workers and the distiller sample at 0 without thinking |
| `compaction_strategy` | `legacy` | `legacy` (an explicit state handoff: objective, latest instruction, constraints and preferences, candidates, findings, failed attempts, done, open, next step; first and latest user input kept verbatim), `structured`, `structured-tail`, `structured-message-tail` or `extractive` |
| `compaction_threshold` | `0.85` | Fraction of the usable window at which compaction fires; `0` never compacts |
| `compaction_summary_window` | unset | Serve compaction's summary calls at this larger window |
| `late_tool_binding` | provider's | `append` or `rerender` |

A missing file is the built-in defaults; a malformed or out-of-range one stops
the daemon with the file and table named. `rustykrab-cli models` prints what
each entry, the chat model and the local workers' model resolve to.

The window has a memory cost that depends on the model's attention, so choose
it from measurement rather than from what the model advertises, and measure at
a fresh load. Ollama's MLX runner keeps a prefix cache that grows over a run
to about 30 GiB for qwen3.8:27b whatever the window (2026-10-15, 36 GB Mac:
29–30 GiB held at 32k), so `/api/ps` after a long run overstates what the
window costs. qwen3.8:27b caches 64 KB per token in its 16 full-attention
layers, about 2 GiB at 32k and 8.6 GiB at 128k, over 17 GiB of weights.

These settings replace `RUSTYKRAB_NUM_CTX`, `OLLAMA_NUM_CTX`,
`RUSTYKRAB_COMPACTION_CONTEXT_CEILING`, `RUSTYKRAB_COMPACTION_EXPAND_CTX`,
`OLLAMA_KEEP_ALIVE` and the local workers' `context_tokens`, none of which is
read any more. For a local model they also replace
`RUSTYKRAB_MAX_CONTEXT_TOKENS` and `harness.toml`'s `max_context_tokens`,
`compaction_*` keys, which still size a hosted model. The daemon names any of
these still set at startup.

#### Tuning the Ollama server for KV-cache reuse

An agent loop re-sends the whole conversation on every iteration, so almost
all of its prompt is a prefix Ollama already evaluated on the previous turn.
Reusing the cached KV for that prefix is the difference between a fast turn
and one that re-reads the entire history. RustyKrab does its part on the
client — it pins one `num_ctx` for the process, sends `keep_alive` so the
runner stays resident, and trims history in infrequent deep cuts rather than
a little every turn — but three settings on the server side matter just as
much:

```bash
# Must be >= every local model's context_window in models.toml, or the
# server silently truncates prompts.
export OLLAMA_CONTEXT_LENGTH=131072

# One slot keeps a single conversation pinned to a single warm cache.
# Raising this splits KV memory across slots and round-robins requests, so
# consecutive turns of one conversation can land on a cold slot.
export OLLAMA_NUM_PARALLEL=1

# Halves KV-cache memory, buying back the VRAM a larger window costs.
# q8_0 requires flash attention and is close to lossless; q4_0 is cheaper
# but degrades quality on long contexts.
export OLLAMA_FLASH_ATTENTION=1
export OLLAMA_KV_CACHE_TYPE=q8_0
```

Keep `OLLAMA_CONTEXT_LENGTH` and the model's `context_window` in sync. If the server
window is the smaller of the two, RustyKrab's own trimming budget is too
generous and the server truncates from the front of the prompt — which moves
the truncation point every turn and throws away the cached prefix each time.

#### Where the context window goes

The pinned window is not all available for conversation history. On the 64k
default, a turn is budgeted roughly like this:

| Reservation | Tokens | Why |
|---|---|---|
| `num_predict` (output) | 4,096 | The turn's own response has to fit alongside the prompt |
| Tool schemas | ~1,800–10,000 | Measured per request; grows as the model loads tools |
| Template framing | 512 | Role tags, tool preamble, BOS/EOS |
| **Usable for history** | **~50,000–58,000** | Compaction fires at 85% of this |

Two consequences worth knowing:

- **Compaction runs before trimming, by design.** Compaction summarizes
  displaced history into the `recall_*` archive, so detail stays reachable;
  trimming just drops the oldest turns. RustyKrab derives both budgets from
  the same figure to keep that order. If you see the "history trimming will
  pre-empt compaction" warning, the loaded tool schemas have grown large
  enough to invert it — raise the model's `context_window` or load fewer tools.

- **Compaction is configured once per model.** When an agent is built,
  `CompactionConfig::for_model` resolves the threshold, the summary's size
  cap, what one summary call may read, and what it may generate, from the
  harness profile and the provider's window. A summary call gets its own
  output allowance (the summary cap plus 1,024 tokens) with thinking off,
  rather than a turn's `num_predict`. If the summary still cannot be had,
  compaction keeps the recent turns verbatim and archives the rest for
  `recall_*` instead of ending the run.

- **One number sets a local model's window.** A model's `context_window` in
  `models.toml` (see [Local models](#local-models-modelstoml)) is the `num_ctx`
  every request pins, the compaction budget and its ceiling, so they cannot
  disagree. To run a model at 128k:

  ```toml
  [models."gemma4:26b"]
  context_window = 131072
  ```

  The default is deliberately below what a long-context model advertises.
  A model supporting 256k does not mean 256k is the right operating point:
  the KV cache is allocated for the whole window up front, and attention cost
  grows with how much of it is filled. At startup RustyKrab logs the measured
  footprint for your model and window (`estimated KV cache footprint`, with
  both f16 and q8_0 figures and what the model's native maximum would cost) —
  pick a window from those numbers and your free VRAM rather than from the
  model's advertised limit.

- **Loading tools invalidates the KV cache.** Tool definitions render into the
  prompt *prefix*, ahead of the conversation, so a tool set that changes
  mid-run moves every token after it and forces a full prompt re-evaluation.
  This is the price of the `tools_list` / `tools_load` design, which exists
  because the full catalog is ~10k tokens and cannot be sent every turn. The
  cost is per *change*, not per tool, so loading everything a task needs in
  one `tools_load` call is much cheaper than discovering tools incrementally.
  The `tool set changed since the last request` log line marks each one.

## Configuration

Notion and Obsidian credentials are optional. A standalone agent service can
start without them; configure credentials when enabling those integrations.
See [agent monitoring](docs/agent-monitoring.md) for private Tailscale access
and a separate local service.

All configuration is via environment variables. No plaintext config files.

| Variable | Default | Description |
|---|---|---|
| `RUSTYKRAB_PROVIDER` | `anthropic` | Model backend: `claude-cli` (Max subscription via native CLI), `anthropic`, `ollama`, `scripted` (E2E harness), or an OpenAI-compatible alias (`openai`, `llama-server`, `llamacpp`, `mistralrs`, `lmstudio`, `mlx`, `exo`, `vllm`) |
| `RUSTYKRAB_CLAUDE_COMMAND` | `claude` | Native Claude CLI executable for `RUSTYKRAB_PROVIDER=claude-cli` |
| `RUSTYKRAB_CLAUDE_CONFIG_DIR` | unset | Selected signed-in Max profile. Unset uses the CLI default login, which can differ from explicitly setting `~/.claude`. Each other account needs its own profile and login |
| `RUSTYKRAB_CLAUDE_MODEL` | `sonnet` | Claude CLI model alias for interactive turns and the planner |
| `RUSTYKRAB_CLAUDE_TIMEOUT_SECS` | `900` | Wall timeout for one Claude CLI model turn |
| `RUSTYKRAB_CLAUDE_INPUT_BUDGET` | `100000` | Conservative input-token estimate cap. Oversized requests are refused without deleting history; the runner owns compaction |
| `RUSTYKRAB_PLANNER_WORKER` | follows local worker | Explicit `on` enables the planner with local execution disabled; `off`, `false`, `0`, `no` disable it |
| `ANTHROPIC_API_KEY` | — | Anthropic API key (required for the `anthropic` API provider; excluded from Max CLI runtimes) |
| `ANTHROPIC_MODEL` | `claude-sonnet-4-20250514` | Claude model to use. The Claude 4.X family (Opus 4.7 `claude-opus-4-7`, Sonnet 4.6 `claude-sonnet-4-6`, Haiku 4.5 `claude-haiku-4-5-20251001`) is recommended for new deployments |
| `ANTHROPIC_CONTEXT_LENGTH` | `200000` | Context window in tokens for the selected Claude model. Anthropic doesn't expose a discovery endpoint, so set this when enabling a non-default window (e.g. the 1M-token beta) so compaction thresholds stay in sync |
| `RUSTYKRAB_TIMEZONE` | host zone, else `UTC` | IANA zone name (e.g. `America/Los_Angeles`) that human-entered schedules are interpreted in. Cron expressions and offset-less one-shot timestamps passed to the `cron` tool are read as wall-clock times here; everything is still *stored* in UTC. Each job records the zone it was created with, so changing this does not move existing jobs. Use an IANA name, not a fixed offset like `UTC-8` — only the named zone tracks daylight saving |
| `RUSTYKRAB_WORK_MANAGER` | `0` | `1`, `true` or `on` adds work coordination through assignment, resources, schedules and questions. Interactive turns retain the ordinary available session tool catalog through progressive discovery, including direct execution tools. Explicit run denies and computer/subagent opt-ins still apply. Also enables durable cron work items. See [work-manager operation](docs/work-manager.md) |
| `RUSTYKRAB_BRIEFING_VAULT` | — | Absolute operator-owned directory for private dated Markdown briefings. Overrides Obsidian REST only for briefing note actions. Saved notes are readable through authenticated monitoring and `/api/briefings`; writes stay in the scoped host integration tool |
| `RUSTYKRAB_LOCAL_RESOURCES` | — | Absolute path to operator-owned JSON with model, loopback url and repositories (the model's window is its `context_window` in `models.toml`; a `context_tokens` key is ignored with a warning). Registers preferred local coding/integration resources while keeping the configured CLI workers. |
| `RUSTYKRAB_INTEGRATION_WORKER` | `0` | Opt in to the restricted `integrations` worker. Uses the manager's `claude-cli` with its verified Max login; optional local resources add an Ollama integration worker with the same restrictions. Shares each provider's model slot, exposes read-only Gmail/calendar and web research plus dated Daily Briefings notes, and requires host-observed tool execution. See [instance consolidation](docs/instance-consolidation.md) |
| `RUSTYKRAB_SERVICE_RESOURCES` | unset | Absolute path to operator-owned JSON registering local launchd services for cached monitoring and tracked ensure-running/restart actions. Health URLs must be loopback on another explicit port; binary/plist paths must exist. No services are registered by default |
| `RUSTYKRAB_CRON_WORK_ITEMS` | `0` | `1` fires each scheduled job as a work item using its persisted runtime/tool/resource requirements. Native CLI workers receive the scheduled instructions; local workers retain the job conversation and SKILL.md path. Manager mode enables this automatically instead of as a task-queue conversation. The run ends with `result_report`, whose summary is the message delivered. Off by default while the local-model suites have not measured that path; the e2e daemon turns it on |
| `RUSTYKRAB_MAX_CONTEXT_TOKENS` | `128000` | Context budget for a **hosted** model (Anthropic, Claude CLI, a remote OpenAI-compatible endpoint). A local model's budget is its `context_window` in `models.toml`; this does not apply to it |
| `RUSTYKRAB_COMPACTION_CONTEXT_CEILING` | — | **Retired.** A local model's ceiling is its `context_window` in `models.toml`. Ignored with a startup warning |
| `OLLAMA_MODEL` | `gemma4:26b` | Ollama model name |
| `OLLAMA_BASE_URL` | `http://localhost:11434` | Ollama server address |
| `RUSTYKRAB_NUM_CTX` | — | **Retired.** Set the model's `context_window` in `models.toml`. Ignored with a startup warning |
| `OLLAMA_NUM_CTX` | — | **Retired.** Set the model's `context_window` in `models.toml`. Ignored with a startup warning |
| `OLLAMA_KEEP_ALIVE` | — | **Retired.** Set the model's `keep_alive` in `models.toml`. Ignored with a startup warning |
| `OLLAMA_THINK` | `auto` | Whether to request thinking mode: `true`, `false`, or `auto` to ask Ollama what the model supports (falling back to the model tag if it doesn't say). Ollama returns a 400 for `think` against models that don't support it |
| `OLLAMA_VISION` | `auto` | Whether the model accepts image input: `true`, `false`, or `auto` to ask Ollama what the model supports (falling back to the model tag if it doesn't say) |
| `OLLAMA_TIMEOUT_SECS` | `900` | HTTP request timeout for Ollama in seconds |
| `OPENAI_MODEL` | `local-model` | Model name sent to the OpenAI-compatible server |
| `OPENAI_BASE_URL` | `http://localhost:8080` | OpenAI-compatible server address (with or without a `/v1` suffix) |
| `OPENAI_API_KEY` | — | Bearer token; optional, ignored by most local servers |
| `OPENAI_TEMPERATURE` | `0.1` | Sampling temperature |
| `OPENAI_MAX_TOKENS` | `8192` | Max tokens to generate per response |
| `OPENAI_INCLUDE_USAGE` | `1` | Request usage in the final stream chunk; set `0` for servers that reject `stream_options` |
| `RUSTYKRAB_NODES` | unset | JSON array of peer instances the `nodes` tool can delegate to: `{id, url, token, description, hop_budget}`. `hop_budget` defaults to `0`, which denies the node onward delegation. See [Delegating to a peer node](#delegating-to-a-peer-node) |
| `RUSTYKRAB_DELEGATION_TOOLS` | unset | On a *node*: which tools a task delegated by a peer may use. Unset applies the default posture (everything registered except the credential family, `message` and `gateway`); `all` lifts the allowlist but not those fixed denials; a comma-separated list names the only tools a delegated run may touch. Node-authoritative — a submitting peer can narrow this per task but never widen it. The sub-agent tool family is withheld from delegated runs unconditionally |
| `RUSTYKRAB_MACHINE_NAME` | host name | On a *node*: the machine name it advertises to a controller's peer worker (`GET /api/node`), and the device name it pairs under as a controller |
| `RUSTYKRAB_DELEGATION_RESOURCES` | unset | On a *node*: the writable resources (a calendar, a mailbox) a peer's work item may claim here, comma separated. Unset advertises none, so an item that writes a resource is never leased to this node |
| `RUSTYKRAB_NODE_TIMEOUT_SECS` | `900` | HTTP timeout for calls to a peer. Since delegation is asynchronous these calls are short (submit, poll, cancel); the generous default now only covers the fallback path against a peer too old to have the task queue |
| `CHROME_CDP_URL` | `ws://127.0.0.1:9222` | Chrome DevTools Protocol endpoint |
| `RUSTYKRAB_AUTH_TOKEN` | auto-generated | Bearer token for API auth |
| `RUSTYKRAB_MASTER_KEY` | auto-generated | Encryption key for secrets at rest |
| `TELEGRAM_BOT_TOKEN` | — | Telegram bot token from @BotFather |
| `TELEGRAM_ALLOWED_CHATS` | — | Comma-separated chat IDs allowed to use the bot |
| `TELEGRAM_WEBHOOK_URL` | — | Public webhook URL (omit for long-polling mode) |
| `TELEGRAM_WEBHOOK_SECRET` | — | Secret token for webhook validation |
| `SIGNAL_ACCOUNT` | — | Your Signal phone number (E.164, e.g. `+1234567890`) |
| `SIGNAL_CLI_URL` | `http://localhost:8080` | signal-cli-rest-api URL (shares its default port with `OPENAI_BASE_URL` — change one if running both) |
| `SIGNAL_ALLOWED_NUMBERS` | — | Comma-separated E.164 numbers allowed to message |
| `SIGNAL_WEBHOOK_URL` | — | Webhook URL (omit for polling mode) |
| `SIGNAL_WEBHOOK_SECRET` | — | Shared secret for webhook validation |
| `RUST_LOG` | `info` | Log level (`info`, `debug`, `rustykrab_gateway=debug`) |
| `RUSTYKRAB_LOG_STDOUT` | auto | Force stdout logging on (`1`) or off (`0`). Default: enabled only when stdout is a terminal. The rolling log file under the data directory is always written |
| `RUSTYKRAB_OUTCOME_CAPTURE` | `0` | Record how each completed run went, and which skill, memories, and tools were in play, into the `outcome_records` table. Observational only — it changes nothing about how the agent behaves. Groundwork for the self-improvement outer loop; see `DREAMING.md` |
| | | When enabled, this also starts a **downtime analysis worker**: read-only, it aggregates recorded outcomes and logs a digest once the system has been quiet for 10 minutes, abandoning a pass if activity arrives mid-flight. It never writes and never calls a model |
| `RUSTYKRAB_PUBLIC_URL` | unset | Base URL the agent puts in a credential or payment-approval link, e.g. `https://mac.tailnet.ts.net`. Unset, the agent falls back to telling the user a prompt is waiting in the app — so a link is never minted and the failure is silent |
| `RUSTYKRAB_TAILNET_AUTH_ORIGIN` | unset | Opt-in automatic browser access through Tailscale Serve at this exact HTTPS .ts.net origin, including port. Requires a nonempty RUSTYKRAB_TAILNET_USERS owner allowlist and the origin in RUSTYKRAB_ALLOWED_ORIGINS. Kernel peer must be loopback; CLI always binds loopback. Bearer tokens remain supported for other clients |
| `RUSTYKRAB_TAILNET_USERS` | unset | Comma-separated tailnet logins allowed to open a credential or payment-approval page, and to use automatic browser access when enabled. Empty permits any authenticated tailnet user on one-time link pages, but is refused for automatic browser access. Requires `tailscale serve` in front to inject `Tailscale-User-Login` |
| `RUSTYKRAB_PAYMENT_COOLDOWN_SECS` | `30` | Seconds after one payment is pressed before another may be claimed, across every conversation. Not a limit on what the user may buy — each purchase is approved separately — but on how fast the agent can act on approvals it already holds, so a retry loop is caught by a human before it can run. `0` disables the throttle; a value that is not a whole number of seconds is ignored with a warning and the default kept. Independent of the single-spend lock, which is unconditional: one payment may be in flight at a time and each approval is spendable exactly once |
| `RUSTYKRAB_PAYMENT_DUPLICATE_WINDOW_HOURS` | `24` | Hours back over which a payment counts as a repeat of one being filed now. The same site, amount and currency inside the window is held rather than sent to the user for approval: nothing is paid, the user is told, and the agent is told to stop. `0` disables the hold; a value that is not a whole number of hours is ignored with a warning and the default kept. The key is deliberately the origin, amount and currency — not the merchant name or the description, both of which the model writes and could reword its way past |
| `RUSTYKRAB_DREAM_PROJECTS` | Comma-separated durable project IDs eligible for native dreaming review; empty disables project reviews. |
| `RUSTYKRAB_DREAM_PROJECT_INTERVAL_SECS` | Interval per project, default 86400, minimum 3600. Three cycles maximum per day across projects, including manual requests. |
| `RUSTYKRAB_DREAM_REVIEW_RUNTIME` | Native review worker kind: `codex` (default) or `claude_code`; other values fall back to Codex. Generator and meta-evaluator use fresh separate sessions. |
| `RUSTYKRAB_EVALUATION_INTERVAL_SECS` | `86400` | How often the control layer's evaluation pass runs (`docs/plans/control-layer-and-worker-fleet.md`, sections 1.1, 10 and 11): the expectation metrics from stored events, the review surface's decisions synced back, proposals filed from ground-truth evidence only, and engineering items projected to issues. The first pass waits one interval; `0` turns the timer off and leaves `POST /api/work/evaluate`. It never calls a model |
| `RUSTYKRAB_CONTROL_TICK_SECS` | `5` | Seconds between the control loop's ticks, which advance the work-item graph, reconcile runs and deliver the work outbox's notices. With `RUSTYKRAB_CRON_WORK_ITEMS=1` it is also how often scheduled jobs are checked for firing. Values below `1` are raised to `1`; a value that is not a whole number keeps the default. Only the daemon holding `controller.lock` in the data directory ticks |
| `RUSTYKRAB_LOCAL_WORKER` | on | `off`, `false`, `0` or `no` register no local model execution worker. An explicitly configured infrastructure adapter may still have local kind and accepts only its typed service actions. For a daemon with no local model: the local worker sits on the cheapest tier, so every unconstrained item would otherwise go to it and fail. External workers and peers run as before |
| `RUSTYKRAB_HOLD_DISCOVERED` | off | `1`, `true`, `on` or `yes` hold every graph of follow-up items a worker reports as `discovered` for a person: they are filed as `blocked(needs_consent)` and released through `POST /api/work/{id}/approve`. For a daemon that builds its own repository, whose follow-ups would otherwise run at once on a base lacking their siblings' unmerged work |
| `RUSTYKRAB_DRAIN_SECS` | `20` | On shutdown, seconds the controller waits for the runs in flight to finish, leasing nothing new, before it ends them. A value that is not a whole number of seconds is ignored with a warning and the default kept |
| `RUSTYKRAB_BREAKER_REPEATS` | `3` | Failed attempts in a row, each with the same failure fingerprint and the same attempt state (what could change the outcome: the item's fields and answers, its inputs, base commit, worker and its effective access, required tools, the repair generation it waits on, the daemon build, and which ladder rung queued it), after which the control layer's circuit breaker gives a work item no further identical attempt and queues it behind one investigation of the failure instead. Budget failures do not count. `0` turns the breaker off; a value that is not a whole number keeps the default |
| `RUSTYKRAB_AGING_MAX_GAP_SECS` | `900` | Longest the control layer's aging pass (compaction of what may age) waits for an idle tick before it runs anyway, so steady load cannot starve it. Values below `1` are raised to `1`; a value that is not a whole number keeps the default. The evaluation harness shortens it |
| `RUSTYKRAB_GITHUB_REPO` | unset | `owner/name` of the repository whose issues are the review surface. `code`, `proposal`, `internal` and capability-build items are projected there under the `rustykrab` label; personal and research work never is. Unset, nothing is projected |
| `RUSTYKRAB_GITHUB_TOKEN` | unset | Token for the review surface, overriding the `github_token` entry in the credential store (`rustykrab keychain`); it needs issues read and write on the repository. `rustykrab update` also sends it, when set, to the releases API, for rate limits only |
| `RUSTYKRAB_UPDATE_REPO` | `gcbh/rustykrab` | `owner/name` whose latest GitHub release `rustykrab update check` and `rustykrab update stage` read. See [Updating (`update` subcommand)](#updating-update-subcommand) |
| `RUSTYKRAB_UPDATE_API_BASE` | `https://api.github.com` | GitHub API base for `rustykrab update` (a GitHub Enterprise host, or a test stand-in) |
| `RUSTYKRAB_UPDATE_AUTO` | unset | `1` lets `rustykrab update apply` swap without `--yes`; otherwise it only prints its plan |
| `RUSTYKRAB_UPDATE_TEAM_ID` | `3RRX845C4X` | Apple team a staged `RustyKrab.app` must be signed by. The team is pinned, so a correctly signed bundle from anyone else is refused; set this for a fork signed by another team |
| `RUSTYKRAB_GITHUB_API_BASE` | `https://api.github.com` | GitHub API base for the review surface (a GitHub Enterprise host, or the e2e harness's stand-in) |
| `RUSTYKRAB_DATA_DIR` | OS local data dir + `/rustykrab` | Data directory (store, logs, `soul.md`, `harness.toml`, agent definitions). Falls back to `./rustykrab` when the OS has no local data dir. The E2E harness points it at a throwaway directory |
| `RUSTYKRAB_RUN_TOKEN` | set by the daemon | Not an operator setting: the daemon starts each external worker run (Codex, Claude Code) with a token of that run, which everything the agent starts inherits, and kills every process still carrying it when the run ends, is cancelled or times out |
| `RUSTYKRAB_MODEL_CACHE_DIR` | `<data dir>/models` | Where the fastembed ONNX embedding model is downloaded and cached. Unused in builds without the `embeddings` feature. The E2E harness points it at one shared directory so its throwaway boots download the model once |
| `RUSTYKRAB_PORT` | `3000` | Gateway port. The bind address is always loopback (`127.0.0.1`) and is not configurable. `rustykrab pair` also uses it to build the default pairing URL when `RUSTYKRAB_PUBLIC_URL` is unset. A value that is not a port number is fatal |
| `RUSTYKRAB_GATEWAY_URL` | `http://127.0.0.1:3000` | Daemon base URL the client subcommands (`chat`, `work`, `worker`, `mcp-bridge`) talk to. Must be an http(s) URL with a host; `mcp-bridge` takes only a loopback address |
| `RUSTYKRAB_MCP_GRANT` | unset | A native run's grant for RustyKrab's host tools, read by `rustykrab-cli mcp-bridge` (the stdio MCP server Claude Code or Codex starts) and sent only to the loopback daemon's `POST /api/mcp`. Set by the daemon for the run, never by hand, and never passed in argv; the bridge refuses to start without it |
| `RUSTYKRAB_SOUL_PATH` | `<data dir>/soul.md` | Soul file loaded into the system prompt; seeded with the built-in default if missing |
| `RUSTYKRAB_HARNESS` | `default` | Harness profile preset: `default`, `coding`, `research` or `creative` (anything else means `default`). Ignored when `<data dir>/harness.toml` exists |
| `RUSTYKRAB_HARNESS_ROUTER` | on | `off`, `0`, `false` or `no` disable the per-message harness router and pin the configured profile for every message |
| `RUSTYKRAB_MAX_CONCURRENT_TASKS` | `4` | Background task-queue concurrency. A value that does not parse keeps the default |
| `RUSTYKRAB_ENABLE_SUBAGENTS` | `false` | `1` or `true` register the sub-agent tools |
| `RUSTYKRAB_DISTILL` | on | `off`, `0`, `false` or `no` disable memory distillation |
| `RUSTYKRAB_VIDEO` | `false` | `true` or `1` enable the video channel, which keeps its projects under `<data dir>/video` |
| `RUSTYKRAB_NPX_PATH` | `npx` | `npx` executable the video channel runs |
| `RUSTYKRAB_COMPUTER_USE` | `false` | `true` or `1` register the computer-use tools. Only in builds with `--features computer-use` |
| `RUSTYKRAB_COMPUTER_USE_READONLY` | `false` | `true` or `1` register the computer-use tools in read-only mode. Only read when `RUSTYKRAB_COMPUTER_USE` is on |
| `RUSTYKRAB_MCP_SERVERS` | unset | Comma-separated MCP connector names; each is configured with `RUSTYKRAB_MCP_<NAME>_*`. See [MCP servers: credential refs](#mcp-servers-credential-refs) |
| `RUSTYKRAB_MCP_<NAME>_TRANSPORT` | `http` | Transport for the MCP server `<NAME>` (its name from `RUSTYKRAB_MCP_SERVERS`, upper-cased): `http` or `stdio` |
| `RUSTYKRAB_MCP_<NAME>_URL` | unset | Endpoint of an `http` MCP server; required for that transport |
| `RUSTYKRAB_MCP_<NAME>_TOKEN` | unset | Bearer token sent to an `http` MCP server. May be a `ref:` reference |
| `RUSTYKRAB_MCP_<NAME>_HEADER_<KEY>` | unset | Extra HTTP header for an `http` MCP server; `<KEY>` becomes the header name with `_` as `-`. May be a `ref:` reference |
| `RUSTYKRAB_MCP_<NAME>_COMMAND` | unset | Executable spawned for a `stdio` MCP server; required for that transport |
| `RUSTYKRAB_MCP_<NAME>_ARGS` | unset | Comma-separated arguments for the `stdio` server's command |
| `RUSTYKRAB_MCP_<NAME>_ENV_<KEY>` | unset | Environment variable `<KEY>` passed to the `stdio` server's process. May be a `ref:` reference |
| `RUSTYKRAB_PROMPT_LOG` | off | `1`, `true`, `TRUE` or `yes` write every prompt and response to a daily-rolling `prompts.log` — for debugging only, as it records conversation content |
| `RUSTYKRAB_DEFAULT_CHANNEL` | unset | Fallback delivery channel for a scheduled job whose job and conversation carry none; without it such results are logged and discarded |
| `RUSTYKRAB_DEFAULT_CHAT_ID` | unset | Fallback chat ID paired with `RUSTYKRAB_DEFAULT_CHANNEL` |
| `RUSTYKRAB_DEFAULT_THREAD_ID` | unset | Fallback thread ID paired with `RUSTYKRAB_DEFAULT_CHANNEL` |
| `RUSTYKRAB_CREDENTIAL_BACKEND` | platform secure store | `memory` keeps credentials in process memory, lost on restart. Evaluation harness only; never set it on a real deployment |
| `RUSTYKRAB_SCRIPT_PATH` | unset | Script file for `RUSTYKRAB_PROVIDER=scripted` (E2E harness); required by that provider, which refuses to start without it |
| `RUSTYKRAB_TOOL_STUBS` | unset | Path to a tool-stub file that swaps real tools for scripted stand-ins, all active from turn 0. Evaluation harness only |
| `RUSTYKRAB_ACTIVE_TOOLS` | unset | Comma-separated tool names to seed active from turn 0. Evaluation harness only |
| `RUSTYKRAB_ALLOWED_ORIGINS` | unset | Comma-separated extra origins the gateway accepts browser requests from, e.g. the tailnet URL the credential page is served on. A malformed entry is skipped with a warning. See [Serving the credential page over your tailnet](#serving-the-credential-page-over-your-tailnet) |
| `RUSTYKRAB_CREDENTIAL_PAGE_ANONYMOUS` | off | `1`, `true`, `on` or `yes` let the credential and payment-approval pages answer without a `Tailscale-User-Login` identity. Never set it on a page reachable from beyond this machine |
| `RUSTYKRAB_DISABLE_KEYCHAIN` | off | macOS: any value but empty, `0`, `false`, `no` or `off` keeps the daemon off the real Keychain. The evaluation harness sets it on every throwaway boot |
| `RUSTYKRAB_APNS_KEY_ID` | unset | 10-character APNs signing key identifier. Push is off unless this, `RUSTYKRAB_APNS_TEAM_ID` and `RUSTYKRAB_APNS_TOPIC` are all set; the signing key itself lives in the encrypted store |
| `RUSTYKRAB_APNS_TEAM_ID` | unset | 10-character Apple team identifier that owns the APNs key |
| `RUSTYKRAB_APNS_TOPIC` | unset | The app's bundle id, sent as `apns-topic` |
| `RUSTYKRAB_RATE_LIMIT_MAX` | `20` | Requests one IP may make per window before it is locked out. Zero or unparseable values keep the default |
| `RUSTYKRAB_RATE_LIMIT_WINDOW_SECS` | `60` | Length of the rate-limit window in seconds. Zero or unparseable values keep the default |
| `RUSTYKRAB_RATE_LIMIT_LOCKOUT_SECS` | `300` | Seconds an IP stays locked out after exceeding the limit. Zero or unparseable values keep the default |
| `RUSTYKRAB_APNS_ENVIRONMENT` | `sandbox` | APNs host for push notifications: `production` (or `prod`) sends to `api.push.apple.com`; anything else uses the sandbox |
| `RUSTYKRAB_WORKSPACE` | current directory | Base directory the file tools are confined to |
| `RUSTYKRAB_SSRF_ALLOW_HOSTS` | unset | Comma-separated host names exempt from the web tools' private-address block. Exact, case-insensitive, no wildcards. The evaluation harness forwards it to the daemons it boots |
| `RUSTYKRAB_COMPACTION_EXPAND_CTX` | — | **Retired.** Set the model's `compaction_summary_window` in `models.toml`. Ignored with a startup warning |
| `RUSTYKRAB_BROWSER_ISOLATED_ROOT` | unset | Directory the browser tool isolates its profiles under, instead of redirecting `HOME`. The evaluation harness sets it per boot |
| `RUSTYKRAB_BROWSER_BORROW_SYSTEM_PROFILE` | off | `1` symlinks the account's active system-Chrome profile into RustyKrab's user-data directory to reuse its sessions. Unsafe while that Chrome is running |
| `RUSTYKRAB_BROWSER_DOWNLOAD_ROOT` | unset | Root for browser downloads, one subdirectory per profile. Unset, downloads stay under the profile's user-data directory |
| `RUSTYKRAB_BROWSER_SWEEP` | off | `1` kills stale Chromium processes whose user-data directory is RustyKrab's when the browser manager starts |
| `RUSTYKRAB_UPDATE_APPLY_UNREVIEWED` | unset | `1` lets `rustykrab update apply` run with the launchd service, which is held until what it still needs is built (`docs/plans/update-flow.md`, "Slice 6: status"); otherwise it refuses and exits 3. It does not gate `--service script:<cmd>`, which is only for a bare binary launchd does not run and refuses an `--installed` inside a `.app` or under `~/Applications`, and a staged app |
| `RUSTYKRAB_BIN` | `target/debug/rustykrab-cli` | Daemon binary the evaluation harness (`rustykrab-e2e`) boots. Harness only |
| `RUSTYKRAB_E2E_SOURCE_REVISION` | `unrecorded` | Source revision recorded in the evaluation harness's report. Harness only |
| `RUSTYKRAB_E2E_EVIDENCE_DIR` | unset | Directory the control suite's investigation scenarios copy what they read into (the investigation bundle, the investigator's brief and working directory, event trails, a local worker's session log), as the daemon and its worker produced them. Unset, nothing is copied. Harness only |
| `RUSTYKRAB_COMPACTION_STUDY_ARM` | unset | `message-tail` runs only the structured message-tail arm of the harness's compaction study. Harness only |
| `RUSTYKRAB_CONTEXT_BROWSER_READY` | unset | `1` tells the harness's context eval that its browser fixture is ready. Harness only |
| `RUSTYKRAB_CONTEXT_COMPACTION_STRATEGY` | default strategy | Compaction strategy the harness's context eval runs under, by its serialized name. Harness only |

### Persisting credentials

To avoid setting env vars every launch:

```bash
# Generate a stable master key (save this somewhere safe)
export RUSTYKRAB_MASTER_KEY=$(openssl rand -hex 32)

# Generate a stable auth token
export RUSTYKRAB_AUTH_TOKEN=$(openssl rand -hex 32)
```

Add these to your shell profile or a secrets manager. The master key encrypts all secrets stored in the database — if you lose it, stored secrets become unreadable.

### Linux / Docker setup

On macOS the master key is stored in the Data Protection Keychain. On Linux and Docker there is no comparable session-persistent backend that's safe to rely on, so **`RUSTYKRAB_MASTER_KEY` is required** — the daemon refuses to start without it. (This is intentional: an auto-generated ephemeral key would render previously-encrypted secrets in `store.db` permanently unreadable on the next restart.)

```bash
# One-time: generate and persist the key somewhere durable.
export RUSTYKRAB_MASTER_KEY=$(openssl rand -hex 32)
```

**systemd unit:** keep the key out of the unit file by sourcing it from a 0600-perm env file:

```ini
# /etc/systemd/system/rustykrab.service
[Service]
EnvironmentFile=/etc/rustykrab/env
ExecStart=/usr/local/bin/rustykrab-cli
Restart=on-failure
```

```bash
# /etc/rustykrab/env  (chmod 0600, owned by the service user)
RUSTYKRAB_MASTER_KEY=<hex>
RUSTYKRAB_AUTH_TOKEN=<hex>
ANTHROPIC_API_KEY=<sk-ant-...>
```

**Docker:** pass the key via `--env-file` or a Docker/Compose secret mounted as a file and exported in the entrypoint:

```bash
docker run --rm \
  --env-file /path/to/rustykrab.env \
  -v rustykrab-data:/var/lib/rustykrab \
  -e RUSTYKRAB_DATA_DIR=/var/lib/rustykrab \
  rustykrab:latest
```

Per-credential values (Anthropic, Notion, Telegram, etc.) come from their `RUSTYKRAB_*`/service-specific env vars — see the table above and the registry at `crates/rustykrab-store/src/registry.rs`. Anything resolved from an env var is also persisted into the encrypted SQLite store on first run, so subsequent restarts only need `RUSTYKRAB_MASTER_KEY` plus whatever you want to rotate.

The `rustykrab-cli keychain` subcommand is macOS-only; on Linux/Docker use env vars or the gateway's secrets API.

### Serving the credential page over your tailnet

The gateway binds loopback. `tailscale serve` fronts it with a real
Let's Encrypt certificate so a phone on the tailnet can open the secure
form the agent links to — a credential form at `/c/…`, or a payment
approval at `/p/…`, which shows the merchant, site and amount and takes
the card for that one purchase.

```sh
# 1. Enable HTTPS certificates for the tailnet, once, in the admin console:
#    https://login.tailscale.com/admin/dns  ->  HTTPS Certificates  ->  Enable

# 2. Front the gateway (3000 is the default port):
tailscale serve --bg https / http://127.0.0.1:3000
tailscale serve status          # confirms the https:// URL it now answers on

# 3. Point the daemon at that name, and say who may answer:
export RUSTYKRAB_PUBLIC_URL=https://<mac>.<tailnet>.ts.net
export RUSTYKRAB_TAILNET_USERS=you@example.com
export RUSTYKRAB_ALLOWED_ORIGINS=https://<mac>.<tailnet>.ts.net
```

`RUSTYKRAB_ALLOWED_ORIGINS` matters: the form posts back from that origin,
and the origin check rejects a POST it does not recognise.

### Paying twice for the same thing

Each approval is spendable exactly once, and one payment may be in flight at
a time. Neither stops the agent buying the *same thing* twice: a turn resumed
from a stale summary, a cron re-run, or the user asking again because no
confirmation arrived, and it files a fresh request for a purchase already
made. The user then sees a perfectly plausible approval page.

So a request that repeats an earlier one — the same origin, amount and
currency within `RUSTYKRAB_PAYMENT_DUPLICATE_WINDOW_HOURS` (24 h) of a
payment that is live or already made — is **held**. No approval link is
minted, nothing is paid, and the user is sent a message saying what was
stopped and what it looked like a repeat of. The same check runs again at the
pay button, for a twin paid in between, and refuses the press.

Only the user can override it. If they reply asking to pay a second time, the
agent files the request again with `confirm_duplicate`, which the store
honours *only* when a held request for the same purchase already exists in
that conversation — so the agent cannot set the flag pre-emptively and skip
the check. The resulting approval page carries a warning that this is a
second payment, naming the first.

Without `tailscale serve` in front there is no `Tailscale-User-Login`
header, so the page refuses every request — which is the intended failure.
`RUSTYKRAB_CREDENTIAL_PAGE_ANONYMOUS=1` turns that check off and exists
only for loopback development; `scripts/install.sh` deliberately does not
forward it, so it cannot be inherited into an installed service.

## Usage

The gateway listens on `127.0.0.1:3000` (loopback only, by design).

### API Endpoints

```bash
# Health check (no auth required)
curl http://127.0.0.1:3000/api/health

# Create a conversation
curl -X POST http://127.0.0.1:3000/api/conversations \
  -H "Authorization: Bearer $RUSTYKRAB_AUTH_TOKEN"

# List conversations
curl http://127.0.0.1:3000/api/conversations \
  -H "Authorization: Bearer $RUSTYKRAB_AUTH_TOKEN"

# Get a conversation
curl http://127.0.0.1:3000/api/conversations/{id} \
  -H "Authorization: Bearer $RUSTYKRAB_AUTH_TOKEN"

# Delete a conversation
curl -X DELETE http://127.0.0.1:3000/api/conversations/{id} \
  -H "Authorization: Bearer $RUSTYKRAB_AUTH_TOKEN"
```

### Telegram

Talk to your agent through Telegram.

**1. Create a bot** — message [@BotFather](https://t.me/BotFather) on Telegram, use `/newbot`, and save the token.

**2. Get your chat ID** — message [@userinfobot](https://t.me/userinfobot) to find your numeric chat ID.

**3a. Long-polling mode (local dev, no public IP needed):**

```bash
export TELEGRAM_BOT_TOKEN=123456:ABC-DEF...
export TELEGRAM_ALLOWED_CHATS=your_chat_id
cargo run --release -p rustykrab-cli
```

That's it — message your bot on Telegram and the agent responds.

**3b. Webhook mode (production, requires public URL):**

```bash
export TELEGRAM_BOT_TOKEN=123456:ABC-DEF...
export TELEGRAM_ALLOWED_CHATS=your_chat_id
export TELEGRAM_WEBHOOK_SECRET=$(openssl rand -hex 16)
export TELEGRAM_WEBHOOK_URL=https://your-domain.com/webhook/telegram
cargo run --release -p rustykrab-cli
```

If running locally, use ngrok or Cloudflare Tunnel to expose port 3000:

```bash
ngrok http 3000
# Then set TELEGRAM_WEBHOOK_URL=https://xxxx.ngrok.io/webhook/telegram
```

**Security notes:**
- `TELEGRAM_ALLOWED_CHATS` is **required** — without it, the bot denies all messages
- Webhook mode validates the `X-Telegram-Bot-Api-Secret-Token` header
- The webhook endpoint (`/webhook/telegram`) bypasses bearer auth but uses Telegram's own secret token

### Signal (E2E encrypted)

The most secure messaging option. Uses [signal-cli-rest-api](https://github.com/bbernhard/signal-cli-rest-api) as a bridge — all messages are end-to-end encrypted via the Signal protocol.

**1. Run signal-cli-rest-api in Docker:**

```bash
docker run -d --name signal-api \
  -p 8080:8080 \
  -v $HOME/.local/share/signal-cli:/home/.local/share/signal-cli \
  -e MODE=normal \
  bbernhard/signal-cli-rest-api
```

**2. Register your phone number** (one-time setup):

```bash
# Request a verification code via SMS
curl -X POST 'http://localhost:8080/v1/register/+1234567890'

# Verify with the code you received
curl -X POST 'http://localhost:8080/v1/register/+1234567890/verify/123456'
```

**3. Start RustyKrab with Signal:**

```bash
export SIGNAL_ACCOUNT=+1234567890
export SIGNAL_ALLOWED_NUMBERS=+1987654321,+1555555555
cargo run --release -p rustykrab-cli
```

Now message the registered number from an allowed phone — the agent responds via Signal.

**Webhook mode** (optional, for lower latency):

```bash
export SIGNAL_WEBHOOK_URL=http://localhost:3000/webhook/signal
export SIGNAL_WEBHOOK_SECRET=$(openssl rand -hex 16)
cargo run --release -p rustykrab-cli
```

**Security notes:**
- All messages are E2E encrypted by the Signal protocol — neither the server nor RustyKrab sees plaintext on the wire
- `SIGNAL_ALLOWED_NUMBERS` is **required** — without it, the bot denies all messages
- signal-cli-rest-api runs on localhost only — no external exposure
- Use a dedicated phone number for the bot, not your personal number

### WebChat UI

Open `http://127.0.0.1:3000` in a browser for the embedded WebChat interface.

### Updating (`update` subcommand)

```bash
rustykrab-cli update check                      # is the latest release newer?
rustykrab-cli update stage                      # download, verify and stage it
rustykrab-cli update stage --from path/to/RustyKrab.app   # stage a local build
rustykrab-cli update apply                      # print what apply would do
rustykrab-cli update apply --yes                # swap the staged version in
rustykrab-cli update apply --yes --service 'script:./start.sh' \
  --installed /path/to/rustykrab-cli --url http://127.0.0.1:3000   # no launchd
```

`check` and `stage` do not touch the running daemon. `stage` downloads
`rustykrab-<target>.tar.gz` from the latest release of
`RUSTYKRAB_UPDATE_REPO` and refuses it unless the release API's `digest`
for the asset is present and equals the SHA-256 of the bytes downloaded.
Only then is it extracted, with the system `tar`. On macOS the bundle must
pass `codesign --verify --deep --strict` and be signed as
`com.gcbh.rustykrab` by team `RUSTYKRAB_UPDATE_TEAM_ID`; only after that
does the staged binary run once, with `--version`, and it must print the
release's version. The result lands in `<data dir>/updates/<version>/`
with a `staged.json` record. A release that is not newer stages nothing,
and a version recorded as bad in `<data dir>/updates/bad.json` is refused
unless `--force`. `--from` takes a `RustyKrab.app` or a bare binary; it has
no digest, but a bundle still goes through the signature check. A local
build has no tag and reports the package version, so a rollback records it
in `bad.json` by its commit: a later build of the same version with another
commit still stages.

`apply` swaps in the newest staged version. It reads the running version
from `GET /api/version` (bearer token from `RUSTYKRAB_AUTH_TOKEN`, URL from
`--url` or `RUSTYKRAB_GATEWAY_URL`), stops the daemon and waits for it to
exit, renames the installed `RustyKrab.app` (default
`~/Applications/RustyKrab.app`) or binary to `.prev` and moves the stage
into its place, and starts it again. Within 90 s the new daemon must report
the staged commit, hold `controller.lock`, tick twice and have no failed
ticks. Otherwise `apply` stops it, restores `.prev`, starts and verifies
the old one, records the new one as bad and exits non-zero. The default
`--service launchd` uses `launchctl bootout` and `bootstrap` on the
`com.gcbh.rustykrab` LaunchAgent and only takes a bundle whose Developer ID
signature was verified at stage time; `--service script:<start-command>`
sends SIGTERM to the process listening on the daemon's port and runs the
command detached, and needs `--installed`. Without `--yes` or
`RUSTYKRAB_UPDATE_AUTO=1`, `apply` prints the plan and changes nothing.

### Terminal chat (`chat` subcommand)

A small REPL client that talks to the running daemon over loopback. Useful
when no messaging channel is configured, and as the safest path for
onboarding new credentials.

```bash
rustykrab-cli chat
```

Slash commands:

- `/set <name>` — prompt for a value with no echo and store it in the
  encrypted local secret store. The value is sent straight to
  `POST /api/secrets` and never enters the model's context, the
  conversation history, or any messaging channel.
- `/set <name> --keychain <service>/<account>` — store in the macOS
  Keychain instead.
- `/list` — list stored secret names (no values).
- `/delete <name>` — delete a secret.
- `/help`, `/quit`.

Anything that isn't a slash command is sent to the agent as a normal
chat turn. The client uses `RUSTYKRAB_AUTH_TOKEN` (or the OS keychain /
encrypted store fallbacks) and `RUSTYKRAB_GATEWAY_URL` (default
`http://127.0.0.1:3000`).

### MCP servers: credential refs

Any `RUSTYKRAB_MCP_<NAME>_TOKEN`, `_HEADER_<K>`, or `_ENV_<K>` value may be
either a literal or a reference resolved at connect time:

```bash
# Encrypted local SecretStore (namespaced to the server)
export RUSTYKRAB_MCP_GITHUB_TOKEN=ref:store:mcp.github.token
export RUSTYKRAB_MCP_DATADOG_HEADER_DD_API_KEY=ref:store:mcp.datadog.api_key

# macOS Keychain (operator-chosen service / account)
export RUSTYKRAB_MCP_NOTION_TOKEN=ref:keychain:Notion/api-token
```

Store refs are namespaced: server `github` can only resolve store keys
that begin with `mcp.github.`, so a misconfigured env var can't pull
another server's credentials. Keychain refs are not namespaced — the
operator's choice of env var is the gate.

Onboarding a token end-to-end:

```text
$ rustykrab-cli chat
> /set mcp.github.token
  value for mcp.github.token (hidden): ***
  ✓ stored in encrypted local store as `mcp.github.token`
  (MCP servers pick up new credentials at next daemon restart.)
> /quit

$ export RUSTYKRAB_MCP_SERVERS=github
$ export RUSTYKRAB_MCP_GITHUB_URL=https://api.githubcopilot.com/mcp/
$ export RUSTYKRAB_MCP_GITHUB_TOKEN=ref:store:mcp.github.token
$ rustykrab-cli   # restart the daemon
```

The resolver runs entirely inside the connector — the model never sees
the resolved values, and they are not surfaced through any tool.

### Tasks and resource availability

File work with an objective, completion criteria, required tools and authorized
resources. No task category or agent-type selector is required. Old selectors
are ignored. RustyKrab chooses the cheapest available compatible resource; an
occupied cheaper resource does not prevent another compatible one from running.

When no resource is available, work remains Queued without spending retries,
creating a failure, asking a capacity question or timing out. It resumes
automatically when a suitable resource is free. Older worker-unavailable holds
are requeued and their synthetic questions retired. Genuine execution failures,
explicit deadlines and permission requirements keep their normal behavior.

### Claude Max CLI runtimes

Native Max runtimes check both login and subscription usage. Claude's built-in
`/usage` command reports session, weekly and model-specific allowance consumption
without model inference; RustyKrab reads it at registration and on the existing
30-second native refresh. Exhausted applicable windows keep a worker unavailable
until a fresh native reading confirms capacity after the advertised reset.
Systems shows each observed window, reset and freshness;
unknown or failed reads are explicit. Native authentication remains inside Claude
CLI. Older CLI versions without a recognized native usage result report unknown
capacity. Observations are memory-only, with a new native probe on daemon startup.

For a direct read-only diagnosis using the same Rust observer:

```sh
cargo run -p rustykrab-providers --example subscription_status -- /path/to/claude /absolute/profile opus
```

The example exits nonzero for an unavailable login or exhausted subscription.
Pass `-` as the profile to use Claude's default login.


For a fleet using Claude subscriptions, select the native CLI provider for
planning/chat and disable local execution:

```sh
export RUSTYKRAB_PROVIDER=claude-cli
export RUSTYKRAB_CLAUDE_COMMAND="$HOME/.local/bin/claude"
export RUSTYKRAB_CLAUDE_CONFIG_DIR="$HOME/.claude-max-one"
export RUSTYKRAB_LOCAL_WORKER=off
export RUSTYKRAB_PLANNER_WORKER=on
```

Sign in normally with `CLAUDE_CONFIG_DIR="$HOME/.claude-max-one" claude auth login`.
Add each distinct Max account as a native execution worker:

```sh
rustykrab-cli worker add claude_code --name max-one --repos /absolute/repo \
  --command "$HOME/.local/bin/claude" --model opus \
  --claude-config-dir "$HOME/.claude-max-one" --require-max
```

Repeat with another profile signed into another account. Two profiles signed
into the same account share its subscription limits. Credentials stay with
Claude CLI; worker specs contain only the profile path. Max-only runtimes
clear API/provider environment overrides and disable inherited settings/MCP,
so there is no paid API fallback. The planner's CLI bridge disables native
tools and returns structured calls for the RustyKrab permission-controlled
harness; execution workers use native Claude tools in managed worktrees.
The turn bridge currently supports text/tool history, not image input.

The monitor shows the verified Max subscription, a hashed account identifier,
and observed allowance consumption and resets. Login and usage are separate
checks: valid authentication does not make an exhausted account available.
Native rejections retain the reported reset; a usage-limit error without a
recognized reset uses a five-minute retry delay and triggers a new usage read.
Observations are local to the running process.

### Delegating to a peer node

A RustyKrab instance can hand a self-contained task to another RustyKrab
instance running on different hardware — useful for a slower machine with a
stronger local model, or simply more compute you'd like the primary to draw
on. This is delegation, not shared execution: the task runs entirely on the
peer, using *its* tools and filesystem, and returns only a text result.

```bash
export RUSTYKRAB_NODES='[
  {
    "id": "m4max",
    "url": "https://your-node.your-tailnet.ts.net",
    "token": "<the node auth token>",
    "description": "M4 Max 32GB — qwen3.8:27b-mlx. Slower but capable; good for self-contained coding tasks with its own checkout at ~/code/rustycrab.",
    "hop_budget": 0
  }
]'
```

The `nodes` tool (`list`, `discover`, `send`, `check`, `cancel`) is hidden
from the model until `RUSTYKRAB_NODES` is set.

**Delegation is asynchronous.** `send` submits the task and returns a
`task_id` in about a second; the node runs it in the background and the
model collects the result with `check` on a later turn. That split is not a
convenience — a delegated task on a local model routinely runs for minutes,
and the agent loop caps a network tool call at 120 seconds, so a synchronous
delegation would be killed on the caller while the node kept working on a
result nobody could collect. `cancel` calls one off, aborting it mid-run if
the node has already started.

Pass the `conversation_id` from a previous `check` back into the next `send`
to continue the same thread on the node. Worth doing for any follow-up: a
continued thread reuses the prompt prefix the node already evaluated, where
a fresh one re-reads the whole system prompt and tool schemas first — a
measured 79.5s versus 3.3s on the same machine.

`hop_budget` is the recursion guard, and defaults to `0`. A node given zero
hops runs the task itself and is denied the `nodes` tool outright, so it
cannot hand any part of the work onward. Without this, two peers that each
list the other — the natural configuration when the node is another copy of
the same program — bounce a task between them indefinitely at minutes of
local inference per hop. The local `subagents` depth counter cannot help,
because it is process-local.

Prefer a paired token over the node's master token for the `token` field:
run `rustykrab-cli pair` on the node and redeem the code from the primary
with `POST /api/pair`. The result is accepted everywhere the master token
is, but it is attributable in the node's logs and individually revocable.

**A delegated run is scoped on the node, not by the caller.** The task text
is composed by the *peer's model*, so anything that reached that peer as
untrusted input — a fetched page, a search result — can arrive here phrased
as an instruction. So the node withholds the credential family, `message`
and `gateway` from every delegated run, and withholds the sub-agent tool
family unconditionally: a node is a sub-agent, and work it needs to break up
it queues for itself rather than spawning further agents. Narrow it further
with `RUSTYKRAB_DELEGATION_TOOLS`. A submitting peer may request a tighter
limit still (`allowedTools` on the task), which intersects with the node's
policy and can never widen it.

**A node is also a worker for the control layer.** Besides the `nodes`
tool, a primary's controller can lease work items to a paired node as a
`peer` worker: `rustykrab worker add peer --url <node> --pairing-code
<code>` redeems a code the node printed for a token of the primary's own,
kept encrypted in its secret store. The node advertises its models, the
tools inside its delegation ceiling and its machine (`GET /api/node`), and a
work item is leased to it only when those cover the item's
`required_tools`. The node activates those tools before its first model
call, refuses any outside its ceiling with a typed reason, and returns the
typed result contract rather than text. A restart on either side fails
nothing: the node queues an interrupted task again, and a restarted
controller re-attaches to a task its peer still holds.

See `scripts/setup-delegation-node.md` for standing up a node, exposing it
safely (Tailscale Serve, not the raw gateway port), and measured latency
expectations.

## Architecture

A Cargo workspace of 15 crates under `crates/`:

```
rustykrab-cli          Binary entrypoint, daemon management, channel loops
  |                    Wires concrete backends to tool adapter traits.
  |
  +-- rustykrab-gateway    Axum HTTP server, REST API, SSE streaming, WebChat static files
  |     +-- auth            Bearer token middleware (constant-time comparison)
  |     +-- rate_limit      Per-IP sliding window + lockout (anti-brute-force)
  |     +-- origin          Origin header validation (blocks cross-origin hijacking)
  |
  +-- rustykrab-agent      Agent loop: model call -> tool exec -> repeat
  |     +-- harness         Profile-driven orchestration (system prompts, tool sets, limits)
  |     +-- compaction      Provider-aware context compaction with re-summarization passes
  |     +-- sandbox         Sandbox trait + process-based isolation with policy
  |
  +-- rustykrab-providers  Model provider implementations
  |     +-- anthropic       Claude Messages API with full tool-use, streaming, and 1M-token beta
  |     +-- ollama          Local models via Ollama (Gemma, Qwen, Llama, Mistral, etc.)
  |
  +-- rustykrab-store      SQLite (rusqlite, WAL mode) persistent storage
  |     +-- conversations   CRUD for conversation history
  |     +-- secrets         Encrypted credential storage (HMAC-SHA256 key derivation)
  |     +-- jobs            Scheduled job store backing the cron tools
  |
  +-- rustykrab-tools      40+ built-in tool implementations
  |     +-- filesystem      read, write, edit, apply_patch
  |     +-- exec            sandboxed_spawn, process, code_execution
  |     +-- web             web_fetch, web_search, x_search, http_request, browser/*
  |     +-- memory          memory_save / search / get / delete (hybrid retrieval)
  |     +-- sessions        spawn / send / yield / list / history (sub-agent orchestration)
  |     +-- integrations    notion, gmail, obsidian, mcp_connector
  |     +-- media           image, canvas, video
  |     +-- scheduling      cron (with persistent JobStore backend)
  |     +-- credentials     credential_read / write (gated by capabilities)
  |
  +-- rustykrab-channels   Communication channel abstractions
  |     +-- telegram        Telegram bot (long-polling + webhook + chat allowlist)
  |     +-- signal          Signal via signal-cli-rest-api (E2E encrypted)
  |     +-- slack           Slack Events API adapter
  |     +-- webchat         In-process mpsc-backed channel for the WebChat UI
  |     +-- video           Live video/audio session channel
  |     +-- mcp / mcp_http  Model Context Protocol server (stdio + HTTP)
  |
  +-- rustykrab-memory     Hybrid retrieval: vector + BM25 + temporal + graph
  |
  +-- rustykrab-skills     SKILL.md loader with ed25519 signature verification
  |
  +-- rustykrab-projects   Immutable planning revisions, provenance, graph validation, projections
  |
  +-- rustykrab-core       Shared types, traits, error types
        +-- Tool trait, ModelProvider trait
        +-- Capability / CapabilitySet (least-privilege session scoping)
        +-- Session (per-conversation isolation with expiry)
```

## Security Model

This rewrite directly addresses the vulnerability classes found in the original Node.js RustyKrab:

| Original CVE Class | Mitigation |
|---|---|
| CVE-2026-22172 (scope self-declaration) | Bearer token auth, no client-declared scopes |
| CVE-2026-32025 (brute-force / ClawJacked) | Rate limiting with lockout + origin validation |
| CVE-2026-25253 (ClawBleed token exfil) | Loopback-only binding, origin checks |
| CVE-2026-32048 (sandbox escape) | Sandbox trait with policy enforcement on every tool call |
| CVE-2026-24763 (command injection) | Typed Tool trait — no shell string concatenation |
| ClawHavoc (supply chain) | Ed25519 skill signature verification |
| Plaintext credentials | Encrypted SecretStore with master key derivation |
| Cross-session leakage | Per-conversation CapabilitySet with least-privilege defaults |

### Design principles

- **Loopback only** — gateway binds to `127.0.0.1`, never `0.0.0.0`
- **Auth by default** — every API endpoint requires a bearer token
- **Encrypted at rest** — secrets use HMAC-SHA256 derived keystream encryption
- **Least privilege** — sessions start with minimal capabilities, tools must be explicitly granted
- **Signed skills** — external skill packages require ed25519 signatures from trusted publishers
- **Sandboxed execution** — tool calls run within policy-constrained sandbox boundaries
- **No shell execution** — tools are Rust trait implementations, not shell command strings

## Development

```bash
# Check all crates
cargo check

# Run with debug logging
RUST_LOG=debug cargo run -p rustykrab-cli

# Run a specific crate's tests
cargo test -p rustykrab-core
```

## License

MIT

### Native Codex subscription workers

Sign in separately to each account using Codex's own login flow, then register
its profile with the separate agent daemon:

```sh
CODEX_HOME=/absolute/path/to/profile codex login
rustykrab-cli worker add codex --name codex-one --repos /absolute/path/to/repo \
  --command /absolute/path/to/codex --codex-home /absolute/path/to/profile \
  --require-chatgpt
```

Subscription workers can also receive exact host-file output grants with
`--writable-files /absolute/path/to/audit.json`. Each file's parent directory must
already exist. These grants use scoped host read/edit/write tools; they authorize
neither neighboring files nor a shell outside a controller-owned worktree.
The default remains no additional file grants.

The daemon client must target that service's gateway and bearer credentials.
Each profile requires its own Sign in with ChatGPT login; multiple directories
for one account share limits. ChatGPT mode clears API credentials, ignores
user provider settings and keeps the normal workspace sandbox and automatic
approval review. It requires a CLI supporting `--ignore-user-config`,
`--no-daemon` and `--approve-for-me` (verified with 0.159.3). The authenticated
monitor shows the account fingerprint, plan, available quota windows, work
assignments and verified results. Quota failures stop that worker without an
API fallback. Claude and Codex workers can coexist; the planner provider is
selected separately.

### Moving a session between Claude Code and Codex

When a work item moves to another worker, the new run is given a digest of the
earlier run, its full transcript and a patch of the code it left. To do the same
by hand for one of your own sessions, name it by id or file:

```sh
rustykrab-cli transcript <session id>                        # print it as plain text
codex "$(rustykrab-cli transcript <claude session id> --handoff /tmp/t.md)"
claude "$(rustykrab-cli transcript <codex session id> --handoff /tmp/t.md)"
```

`--handoff` writes the full transcript to the file and prints an opening prompt
with the digest. Neither needs the daemon. Secrets of a recognised
shape (bearer tokens, common key prefixes, `..._TOKEN=` style pairs, PEM keys,
URL passwords) are redacted; a secret of any other shape, and everything else in
the session, goes to the other provider. Hidden
reasoning cannot be moved: Claude Code does not store its text, and Codex
encrypts it.

### Project continuity between CLI runtimes

Bind work to its durable project using `artifact_refs: [{"kind":"project",
"value":"<project UUID>"}]`, or create one project with its exact repository
path so new work matches it automatically. Children and discovered follow-ups
keep that binding. Each fresh Claude/Codex run receives project intent, current
constraints/decisions, answered questions and durable work progress, and starts
coding from the project's verified commit chain. A new revision reaches later
runs while old receipts remain immutable. `/monitor.html` shows delivered
context revisions, code bases and inherited agents. See
[project handoff operation](docs/agent-monitoring.md#continuing-a-project-with-another-runtime)
for bounds and missing/divergent-history handling.

Repository scope permits inspection without edits. When no Git changes are
claimed, a clean worktree at its starting commit records `repository_unchanged`
evidence rather than requiring an invented commit. Unreported edits and false
commit/path claims still fail verification.


### General agents and queue priority

Any agent can plan or execute work within its available tools and granted
resources. Legacy specialty names, task categories and backend pins do not
restrict assignment. Claude and Codex subscription workers can use the host
planning and integration tools as well as their native repository executor.
The existing restricted email/calendar and note actions keep their permissions.

The queue runs work needed by the most distinct open tasks first, counting
indirect blockers once per task. Inherited explicit urgency, age and id break
ties. Held, expired, completed, future-triggered and unreleased fallback work
do not increase priority. Running jobs finish normally. If no compatible
resource has free subscription capacity, the work stays queued for recovery.
The monitor displays the same derived blocking impact for the current queue.

The separate default-empty `readable_files` worker option grants exact read-only
inputs (`worker add --readable-files PATH[,PATH...]`). Reads may use those inputs;
write/edit calls still require a requested exact output grant or the run's own
repository worktree. Input grants do not advertise writable resources and remain
out of native shell arguments. The native host path preserves both grant arrays
from its stored spec.


### Task effort is measured, not budgeted

Durable work has no predicted token, iteration or task-runtime allowance. Usage
is recorded across attempts and restarts so task effort can be learned from
actual results. Plans do not reserve parent estimates or ask for token top-ups.
Legacy execution-budget stops are retired by the controller, preserving usage,
evidence, independent consent and unresolved questions. Exact reviewed templates
ignore retired execution estimates while preserving scope and recovery policy.

Finite failure-recovery rungs, repeated-outcome and no-progress checks remain.
Model context windows, process/transport/lease timeouts, actual account capacity,
explicit schedule frequency and owner permission boundaries remain in force.
