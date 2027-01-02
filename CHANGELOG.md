# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

- Redact secrets that earlier runs wrote in commands, summaries, comments, questions and errors from what the next worker is given of them: the project history, its inputs, router-filed research, a fix item and its bundle, and the discussion and `ask_user` tools. Where a long text is cut inside a secret, keep the redacted text

## [6.6.38] - 2026-12-30

- Hand the earlier run to the worker that takes over (#766)

- Give a worker that takes over an item the earlier run's digest, full transcript and leftover code; keep the log of a run that is stopped; redact more secret shapes from what workers read; add `rustykrab transcript` to move a session between Claude Code and Codex by hand

## [6.6.37] - 2026-12-30

- Update zbus and zvariant for RUSTSEC-2026-0740 and RUSTSEC-2026-0741 (#767)

- Update `zbus` to 5.19.2 and `zvariant` to 5.15.2, which clears RUSTSEC-2026-0740 and RUSTSEC-2026-0741 (optional `computer-use` feature, Linux only)

## [6.6.36] - 2026-12-29

- List skills in a fixed order; record cache use and model timings (#764)

- List skills by name, so the system prompt keeps its cached prefix across restarts
- Log Ollama load, prompt and generation timings, and prompt-cache use for Claude and Codex runs and model turns; read Codex's cached tokens, which were always recorded as 0

## [6.6.35] - 2026-12-28

- Update zbus for RUSTSEC-2026-0724 (#765)

- Update `zbus` to 5.19.1, which clears RUSTSEC-2026-0724 (optional `computer-use` feature, Linux only)

## [6.6.34] - 2026-12-20

- Verification confirms the intent: say whether the work does what was asked (#762)

## [6.6.33] - 2026-12-20

- Update dependencies to clear 20 security advisories; move skill signatures to ed25519-dalek 3 (#763)

- Update dependencies to clear 20 security advisories; move skill signature checking to ed25519-dalek 3 and add signature tests

## [6.6.32] - 2026-11-12

- Give external runs a short TMPDIR, report the build slot only for takeable items (#761)

## [6.6.31] - 2026-11-12

- Serialise builds by workspace, give external runs a TMPDIR, keep local leases alive during long tool calls (#760)

## [6.6.30] - 2026-11-12

- Keep observation reads, template checks, cancels and heartbeats off the controller's store connection (#759)

## [6.6.29] - 2026-11-12

- Give each worker its own build directory and one build at a time beside a local model (#758)

## [6.6.28] - 2026-11-12

- Keep the controller observable, its leases alive and cancels prompt while a tick is slow (#757)

## [6.6.27] - 2026-11-12

- Keep worker builds alive: refuse backgrounding, share a persistent Cargo home, stop repeated identical failures, keep unfinished worktrees (#756)

## [6.6.26] - 2026-11-11

- Read project-context receipts incrementally, lease one item per shared model slot, and never close a run that did not report (#755)

## [6.6.25] - 2026-11-11

- docs: verification is part of the work, with an independent subagent run and a list of behavioral changes (#754)

## [6.6.24] - 2026-11-11

- Serialise local sessions, share a build cache across runs, and match checks by command (#753)

## [6.6.23] - 2026-11-10

- Recheck all waiters on a shared Git repair (#751)

## [6.6.22] - 2026-11-04

- Keep unrelated project ambiguity from blocking valid handoffs (#750)

## [6.6.21] - 2026-11-04

- Repair worker reports, process isolation and native timeouts (#749)

## [6.6.20] - 2026-11-04

- Preserve worker context and archive large observations (#745)

## [6.6.19] - 2026-11-04

- Recover stale merge gates and escalate resumed failures (#744)

## [6.6.18] - 2026-11-01

- Start code work from fresh upstream and recover stalled execution (#743)

## [6.6.17] - 2026-10-31

- Guide missing credentials into secure requests (#742)

## [6.6.16] - 2026-10-31

- Move macOS release builds to the supported macOS 15 runner (#741)

## [6.6.15] - 2026-10-31

- Remove task execution budgets and retain observed usage (#740)

## [6.6.14] - 2026-10-28

- Let workers own execution and recover from persistent loops (#739)

## [6.6.13] - 2026-10-28

- Skip obsolete unanswered questions in execution prompts (#738)

## [6.6.12] - 2026-10-28

- Make shared Git conflicts executable recovery work (#737)

## [6.6.11] - 2026-10-27

- Register inventory before worker tool snapshots (#736)

## [6.6.10] - 2026-10-27

- Fix capability acquisition dispatch and inventory access (#735)

## [6.6.9] - 2026-10-25

- Let managers discover and use the full session tool catalog (#734)

## [6.6.8] - 2026-10-23

- Restore Git access in confined worktrees under private data (#733)

## [6.6.7] - 2026-10-22

- Save answers promptly and show their application state (#732)

## [6.6.6] - 2026-10-22

- feat(cli): `rustykrab-cli mcp-bridge` hands a native agent its run's granted tools over stdio MCP (#730)

## [6.6.5] - 2026-10-21

- fix(deps): take the patched rustls-webpki and webpki roots (#728)

## [6.6.4] - 2026-10-19

- A work item's default turn budget is 100, not 25 (#725)

## [6.6.3] - 2026-10-17

- Retain native command outcomes for investigations (#708)

## [6.6.2] - 2026-10-16

- feat(agent): compaction writes an explicit state handoff (#719)

- feat: compaction writes an explicit state handoff. The default summarizer
  records the objective with its exact values, the latest instruction,
  constraints and preferences, candidates and their status, findings, failed
  attempts as observations, what is done and open, and the next step. It gets
  its own system message and no longer reads the agent's own instructions,
  which a local model would act on instead of summarizing. On qwen at 128K the
  next action stayed on task in 5 of 6 trials of this build (6 of 6 in the
  prompt hill-climb), up from 2 of 6.

## [6.6.1] - 2026-10-16

- feat: configure each local model once, in models.toml (#718)
- feat: share agency and recovery direction with development and dreaming (#694)
- feat: freeze operational review evidence and enforce local read-only jobs (#696)
- feat: verify capability claims with trusted local probes (#695)
- feat(control): bound recovery with cumulative budgets, owner-only grants and a repeated-outcome breaker (#697)
- feat(control): prove a capability's operation before it closes or revives what waits on it (#698)
- feat(control): observe foreground dispatchability, and one probe registry (#699)
- fix(cli): production local workers run their capability probes (#700)
- test(control): wait for runs that are still working before a test calls its scenario settled (#716)
- test(control): a failed git call shows what git said; scripted commits always change something (#717)

- feat: bounded recovery. A work item's budget is cumulative over all its
  attempts, restarts and revivals; one whose budget is spent is not leased and
  asks its owner, whose answer grants one more allotment. Answers now resume
  items stopped on a spent budget or a failed verification. A failure that
  comes back three times running with nothing changed trips a circuit breaker
  that queues the item behind one investigation instead of another identical
  attempt (`RUSTYKRAB_BREAKER_REPEATS`, default 3).

## [6.6.0] - 2026-10-15

- feat: make task priorities authoritative and tasks readable (#714)

## [6.5.9] - 2026-10-15

- Let Claude Code run without a turn cap (#710)

## [6.5.8] - 2026-10-15

- fix: wait out a momentarily busy CLI executable instead of failing the start (#702)

## [6.5.7] - 2026-10-14

- fix: restore parallel worker execution and queue progress (#693)

## [6.5.6] - 2026-10-14

- feat: an investigation kit for failures, a check on fixes, and fixes in RustyKrab's own source (#691)

- feat: an investigation kit for fix items. `rustykrab work investigate
  <fingerprint|id> [--json]` and `GET /api/work/investigate/{target}` return
  everything on record about a failure, run by run. A fix item is leased in a
  worktree at the commit the failing run started from, with that history
  written as its investigation bundle (the daemon log for each failed run's
  window included, secrets redacted) and read access to it. A fix item is
  `done` only when it lands a commit git verifies or a classifier rule that
  replays; otherwise it parks with its conclusion as a question to its owner
  and releases what waited on it. A failure that comes back after a `done`
  fix names that fix, what it concluded and landed, and whether the fix was in
  what ran. Local workers leave session logs like external ones. A failure
  in RustyKrab's own code is fixed in a worktree of its own source at the
  running build's commit, and the commit stays on the fix item's branch.
- fix: the Telegram channel no longer writes the bot token to the daemon log
  when a Bot API request fails.
- fix: a repository-scoped run that changed nothing verifies as unchanged
  after its adapter has removed its worktree, instead of failing as
  `incomplete`.

## [6.5.5] - 2026-10-14

- fix(deps): rustls 0.23.46 for RUSTSEC-2026-0346 to 0349 (#692)

## [6.5.4] - 2026-10-14

- Allow general agent execution and prioritize shared blockers (#688)

## [6.5.3] - 2026-10-14

- fix: accept bulk work status reads with bounded pagination (#689)

## [6.5.2] - 2026-10-14

- feat: default toolsets for every worker, session logs and resume at the turn cap (#690)

## [6.5.1] - 2026-10-13

- Remove task category gates and keep unavailable work queued (#687)

## [6.5.0] - 2026-10-13

- feat: create and prioritize failure prerequisites (#686)

## [6.4.11] - 2026-10-13

- docs: align Claude quota guidance with native usage checks (#685)

## [6.4.10] - 2026-10-13

- Observe native Claude subscription usage before routing work (#684)

## [6.4.9] - 2026-10-13

- Prioritize owner views and record bounded automatic-work preferences (#683)

## [6.4.8] - 2026-10-12

- fix: preserve user direction in work handoffs (#682)

## [6.4.7] - 2026-10-12

- feat: centralize work item discussions and decisions (#681)

## [6.4.6] - 2026-10-12

- feat: prioritize local Ollama coding and integration resources (#680)

## [6.4.5] - 2026-10-11

- fix: execute small work slices and preserve post-task dependencies (#679)

## [6.4.4] - 2026-10-11

- fix: keep work notices brief and respect Telegram cooldowns (#678)

## [6.4.3] - 2026-10-09

- fix: restore WebChat conversation creation and submission (#677)

## [6.4.2] - 2026-10-09

- fix: preserve complete integration deliverables (#676)

### Fixed

- Allow the integration worker to report complete bounded briefings and listing details, preserving source links through controller attestation and scheduled delivery instead of forcing the ordinary 1,500-character work summary.

## [6.4.1] - 2026-10-09

- fix: attest integration reports before controller completion (#675)

### Fixed

- Attach integration host observations before result_report reaches the controller. Missing required executions and forged observations cannot bypass completion checks through the early model-facing report path.

## [6.4.0] - 2026-10-09

- feat: persist private briefings and verify scheduled delivery (#674)

- Add private managed Markdown briefings with authenticated monitoring reads.
- Validate Telegram message acknowledgements and persist scheduled delivery evidence separately from execution.
- Allow idle dreaming while legacy work waits for user decisions.

## [6.3.0] - 2026-10-09

- feat: consolidate legacy work under the v6 manager (#673)

### Added

- Offline instance consolidation stages committed SQLite snapshots, merges conversations, channel bindings, schedules, work history, project state and memory, and re-encrypts credential history for the destination key. Import receipts prevent replay; conflicting IDs abort instead of overwriting current v6 state. Imported schedules remain disabled for an explicit integration handoff.
- A restricted personal integration worker uses the existing Claude Max CLI provider, shared model slot and durable controller. Gmail/calendar reads, web research and dated Obsidian briefing notes carry adapter-observed tool evidence; missing execution cannot be reported as completed. Native Claude and Codex coding workers retain their existing repository boundaries.
- Historical outbox notices have an explicit retired stamp, preserving their history without replaying old notifications or claiming they were delivered.

### Fixed

- Gmail body and thread reads use IMAP `BODY.PEEK[]`, preserving read flags during automated briefings.

## [6.2.0] - 2026-10-09

- feat: use Tailscale identity for shared browser access (#672)

## [6.1.3] - 2026-10-08

- fix: refresh infrastructure health and surface WebChat work notices (#671)

### Fixed

- WebChat displays durable work updates from the originating conversation's outbox instead of attempting an unsupported message transport. Dashboard-only actions remain visible in their receipts, and completion notices no longer accumulate as undelivered.
- Infrastructure worker health timestamps refresh periodically instead of producing a stale-worker dashboard warning after two minutes. Refresh reuses fresh host observations and performs no lifecycle action; an absent service can still be recovered.

## [6.1.2] - 2026-10-08

- fix: return host requests from Claude CLI manager turns (#670)

### Fixed

- Claude CLI model turns return explicit `host_requests` for RustyKrab to execute, distinguishing host tool schemas from native CLI tools. The bridge disables native tools and limits internal CLI turns instead of allowing unavailable-tool loops. A real Claude Max protocol probe exposed and verified this boundary.

## [6.1.1] - 2026-10-08

- fix: send registered Origin on service health probes (#669)

### Fixed

- Service overseer health probes include the registered loopback Origin so gateway policy does not misclassify healthy main and builder services. The controller-backed lifecycle fixture now rejects missing Origin.

## [6.1.0] - 2026-10-08

- feat: v6 work manager for agent assignments, cron and service oversight (#668)

### Added

- Opt-in conversational work manager with resource census, native Claude/Codex
  coding assignments, questions and durable project references.
- Resource-aware cron execution requirements persisted with each schedule;
  managed firings use the existing controller, leases, verification and run history.
- Registered launchd infrastructure monitoring and tracked recovery/restart work,
  verified against fresh health, kernel executable identity and supervisor ownership.
- Protected schedule/resource APIs, dashboard controls and Prometheus service and
  schedule gauges, accessible through the existing private Tailscale gateway.

### Operation

- Enable `RUSTYKRAB_WORK_MANAGER=1` on the manager instance. Service registration
  is explicit through `RUSTYKRAB_SERVICE_RESOURCES`; other instances retain their
  schedules, integrations and channel ownership until deliberately migrated.
- Manager turns can assign work but cannot execute shell/write/message tools.
  Prior cron outputs remain in authenticated run history and are not copied into
  new external-runtime briefs.

## [6.0.0] - 2026-10-06

- Release RustyKrab 6.0 native agent work system (#667)

### RustyKrab 6.0 — Native agent work system

This major release brings the durable work controller, project context layer,
native subscription-backed runtimes, remote monitoring and project dreaming
into one recorded milestone. It includes the implementations merged in
[#664](https://github.com/gcbh/rustykrab/pull/664),
[#665](https://github.com/gcbh/rustykrab/pull/665) and
[#666](https://github.com/gcbh/rustykrab/pull/666). Their earlier automatic patch
releases remain in the history below.

### Added

- **Durable execution:** a SQLite work graph, controller ownership lock, worker
  leases and heartbeats, dependency scheduling, explicit completion criteria,
  bounded recovery and controller verification before work is accepted as done.
  Work, questions, decisions, evidence and finalized usage persist across restarts.
- **Project continuity:** immutable project revisions carry intent, constraints,
  decisions, answered questions and verified progress into each new run. Fresh
  Claude or Codex workers continue from the verified commit chain. Controller-owned
  pointers make unfinished attempts inspectable without accepting their code.
- **Native Claude and Codex workers:** isolated CLI profiles and managed worktrees
  run Claude Max and Codex ChatGPT subscriptions. Distinct authenticated accounts
  can provide separate subscription capacity; profiles on the same account share
  its limits. Account fingerprints, subscription checks and observed cooldowns
  inform availability. Subscription-only profiles do not fall back to paid APIs.
- **Planning and review:** planner identity is separate from execution; durable
  questions, defaults, answers, plan approvals and consent gates resume blocked
  work through the existing control policy.
- **Agent monitoring:** an authenticated dashboard, bounded JSON observations,
  protected Prometheus metrics and `monitor --check` show agent health, actual
  assignments, controller activity, blocked work, recovery, usage, handoff context
  and verification evidence. Disconnection and stale observations are visible.
- **Private remote access:** Tailscale Serve can expose the loopback gateway over
  HTTPS. One-time pairing creates revocable device tokens; tokens stay out of URLs.
  Separate instances retain their own data, credentials and fleet observations.
- **Project dreaming:** explicitly opted-in projects receive bounded background
  reviews when the controller is idle. A native generator reads a frozen project
  revision, committed excerpts and operational evidence; recommendations become
  proposals awaiting human consent. Daily budgets, intervals, deduplication,
  stale-context checks and durable recovery constrain the loop.
- **Review of dreaming:** a separate fresh evaluator grades evidence, usefulness,
  novelty and testability, plus coverage and blind spots. Literal citations and
  strict output bounds gate publication. Fabricated evidence, already-built work
  and unfalsifiable improvements must all fail fixed negative controls. Monitoring
  separates operating facts, model grades, human decisions and measured outcomes.

### Fixed

- Updated `async-trait` to 0.1.92 for Rust 1.99 Clippy compatibility and `tar` to
  0.4.46 for the PAX parsing advisory in the ONNX build dependency.
- Corrected planner identity, question notification provenance, approval-budget
  handling, same-origin dashboard reads, mobile overflow and internal dreaming
  notification delivery during execution verification.

### Upgrade and operation

- Register projects with exact repository paths and bind work explicitly when a
  repository belongs to more than one project. Configure and authenticate native
  CLI profiles on the daemon host; additional accounts require separate logins.
- A native-only fleet disables local execution with `RUSTYKRAB_LOCAL_WORKER=off`.
  Claude CLI planning and native execution setup are described in the
  [configuration guide](https://github.com/gcbh/rustykrab/blob/v6.0.0/README.md#claude-max-cli-runtimes).
- Remote monitoring, browser pairing, project handoffs and instance isolation are
  documented in the [monitoring guide](https://github.com/gcbh/rustykrab/blob/v6.0.0/docs/agent-monitoring.md). Project reviews
  require explicit project opt-in; see [DREAMING.md](https://github.com/gcbh/rustykrab/blob/v6.0.0/DREAMING.md).
- The separately deployed agent service uses its own data and Tailscale port.
  Installing this release is an explicit deployment step; publishing it does not
  replace another running daemon or discover unrelated local CLI sessions.

### Verification and remaining scope

- The integrated implementation passed 2,067 workspace tests with zero failures
  and 31 intentionally ignored tests. All seven CI jobs passed for each of
  #664–#666. The final scripted daemon suite passed 63 scenarios, with seven known
  expected failures for remaining planning/delivery and consolidation contracts.
- Live checks verified fresh Codex-to-Codex project continuation, persistence over
  daemon restart, Tailscale HTTPS, device authentication and protected monitoring.
  Claude-to-Codex handoff has controller integration coverage; live Claude model
  execution was not part of those checks.
- A real native Codex generator/evaluator pair rejected all three calibration
  controls and produced a proposal awaiting consent. Its actual usefulness remains
  unmeasured until implementation and subsequent outcomes provide evidence;
  calibration does not eliminate shared-model bias.
- Memory consolidation remains unarmed. The remaining conversational intake and
  delivery contracts, PR delivery integration and full self-deployment are later
  phases, not completed by this release.

## [5.3.9] - 2026-10-06

- Add native project dreaming and calibrated meta-evaluation (#666)

## [5.3.8] - 2026-10-06

- Add project handoffs, native CLI profiles and remote agent monitoring (#665)

## [5.3.7] - 2026-10-06

- Add durable work control and verified worker execution (#664)

## [5.3.6] - 2026-09-25

- fix(agent): an empty reply to the task_complete reminder keeps the answer (#662)

## [5.3.5] - 2026-09-25

- fix(install): forward context-budget, Ollama timeout and outcome-capture env (#659)

## [5.3.4] - 2026-09-25

- fix(agent): keep session context and trace id in batched tool calls (#661)

## [5.3.3] - 2026-09-25

- fix(store): report an unreadable keychain as unreadable, not as a bad credential (#660)

## [5.3.2] - 2026-09-25

- fix(credentials): file a request for a known service under the name it is known by (#658)

## [5.3.1] - 2026-09-24

- Dreaming evals: say what the loop still owes, and prove it nightly (#633)

## [5.3.0] - 2026-09-16

- fix(browser): close three bypasses in the browser payment path [9/9] (#657)

## [5.2.40] - 2026-09-15

- fix(compaction): stop one opaque tool result from wedging a conversation (#654)

## [5.2.39] - 2026-09-12

- fix(browser): bind credential fills to verified origins and inputs (#645)

## [5.2.38] - 2026-09-05

- test(browser): add production journey evaluations (#640)

## [5.2.37] - 2026-09-04

- feat(browser): add CDP-native browser-use parity (#639)

## [5.2.36] - 2026-09-04

- feat(cron): show each job's next run in its own zone (#630)

## [5.2.35] - 2026-09-04

- fix(cron): let the caller name a zone, and stop the model converting by hand (#629)

## [5.2.34] - 2026-09-04

- fix(store): schedule in the operator's zone, not Greenwich (#628)

## [5.2.33] - 2026-09-04

- feat(browser): harden interactive browser workflows (#638)

## [5.2.32] - 2026-09-04

- ci(release): remove remaining Node 20 actions (#637)

## [5.2.31] - 2026-09-04

- ci(actions): move workflow runtime to Node 24 (#636)

## [5.2.30] - 2026-09-04

- fix(release): keep lockfile reproducible after version bump (#635)

## [5.2.29] - 2026-09-04

- feat(gateway): expose durable project planning (#609)

## [5.2.28] - 2026-09-03

- fix(store): refuse a second recurring job for the same task and target (#624)

## [5.2.27] - 2026-09-03

- fix(store): distinguish "deleted it" from "nothing to delete" (#623)

## [5.2.26] - 2026-09-03

- feat(memory): capture what the user says, and distil what is durable (#621)

## [5.2.25] - 2026-09-02

- fix(caldav): use the endpoint that accepts an app password (#620)

## [5.2.24] - 2026-09-02

- Dreaming P0/P1: make the outer loop's measurement readable and honest (#615)

## [5.2.23] - 2026-09-02

- Replace six tests that could not fail (#612)

## [5.2.22] - 2026-09-02

- fix(browser): validate action-specific arguments (#611)

## [5.2.21] - 2026-09-02

- docs(architecture): record the structural review, and audit the dead code (#596)

## [5.2.20] - 2026-09-02

- fix(memory): validate the config at construction, and fix a cap warning that could never fire (#604)

## [5.2.19] - 2026-09-02

- fix(credentials): preserve origin on form submission (#605)

## [5.2.18] - 2026-09-02

- refactor(core): one token estimator instead of five copies of the constant (#593)

## [5.2.17] - 2026-09-02

- refactor(core): move MemoryBackend to core, delete the adapter it forced (#592)

## [5.2.16] - 2026-09-01

- fix(context): anchor compaction to actual token usage, and stop the MaxTokens spiral (#599)

- fix(context): anchor compaction to actual token usage, and stop the MaxTokens spiral

## [5.2.15] - 2026-09-01

- perf(agent): keep the tool block on the compaction call (#600)

## [5.2.14] - 2026-09-01

- feat(store): enforce the foreign keys the schema already claimed (#590)

## [5.2.13] - 2026-09-01

- fix(browser): bound the renderer round trips that decorate a result (#587)

## [5.2.12] - 2026-09-01

- refactor(browser): make the isolated root a config field, read once (#586)

## [5.2.11] - 2026-09-01

- fix(credentials): ask for a new app password when Google rejects the stored one (#597)

## [5.2.10] - 2026-09-01

- fix(browser): bound element lookups, and say what went wrong (#581)

## [5.2.9] - 2026-09-01

- fix(browser): address tabs by Chrome target ID, not list position (#583)

## [5.2.8] - 2026-09-01

- fix(credentials): stop telling the agent a stored credential is empty (#575)

## [5.2.7] - 2026-08-31

- fix(credentials): derive website credential keys instead of trusting the spelling (#574)

## [5.2.6] - 2026-08-31

- fix(credentials): one Google credential, one way of asking for it (#573)

## [5.2.5] - 2026-08-31

- fix(credentials): tell the resumed turn how to sign in, and bound it (#572)

## [5.2.4] - 2026-08-31

- feat(credentials): send the link as its own message, not through the model (#571)

## [5.2.3] - 2026-08-31

- docs(nodes): pair the primary instead of sharing the node's master token (#569)

## [5.2.2] - 2026-08-31

- fix(tools): stop the nodes tests racing over a process-global env var (#565)

## [5.2.1] - 2026-08-31

- feat(security): let the operator name hosts the SSRF guard may reach (#560)

## [5.2.0] - 2026-08-31

- feat(credentials): resume the stalled turn when a credential arrives (#556)

## [5.1.41] - 2026-08-30

- fix(credentials): record which conversation asked for a credential (#555)

## [5.1.40] - 2026-08-27

- docs: fleet config and local-model benchmark script (#554)

## [5.1.39] - 2026-08-27

- feat(tools): real peer delegation for the nodes tool (#552)

## [5.1.38] - 2026-08-27

- fix(ci): skip notarization when Apple secrets are absent (#550)

## [5.1.37] - 2026-08-27

- build: app-bundle signing for Data Protection Keychain access (#549)

## [5.1.36] - 2026-08-27

- feat(providers): OpenAI-compatible model provider (#526)

## [5.1.35] - 2026-08-26

- feat: default to a 128k context window, with the ablation that justifies it (#547)

## [5.1.34] - 2026-08-26

- fix(ci): correct shasum paths in Package artifact step (#546)

## [5.1.33] - 2026-08-25

- e2e: live login scenarios, split from the credential ask (#542)

## [5.1.32] - 2026-08-25

- fix(webchat): make the client run, and answer credential requests (#544)

## [5.1.31] - 2026-08-25

- fix(agent): let the agent ask for a credential without tripping over one (#543)

## [5.1.30] - 2026-08-25

- feat: hand over a credential through a tailnet-only page (#545)

## [5.1.29] - 2026-08-23

- fix(providers): ask Ollama what a model can do instead of guessing (#541)

## [5.1.28] - 2026-08-23

- fix(providers): fail loudly when Ollama generates nothing (#530)

## [5.1.27] - 2026-08-23

- e2e: adopt the better mechanisms from the parallel investigation (#532) (#540)

## [5.1.26] - 2026-08-23

- fix(agent): the router preserved three of the seven fields it claimed to (#535)

## [5.1.25] - 2026-08-23

- fix(ollama): a window swallowed by its reserves silently killed compaction (#533)

## [5.1.24] - 2026-08-23

- tools: scripted stand-in tools for the evaluation harness (#524)

## [5.1.23] - 2026-08-23

- Let the agent ask for credentials it does not have (#521)

## [5.1.22] - 2026-08-22

- fix(agent): stop retrying deterministic exec failures (#514)

## [5.1.21] - 2026-08-22

- Dreaming P1 (3/3): run analysis in downtime, yielding to real work (#511)

## [5.1.20] - 2026-08-22

- Dreaming P1 (1/3): track when the system was last busy (#509)

## [5.1.19] - 2026-08-22

- Dreaming P0 (6/6): wire outcome capture into the gateway, memory, and CLI (#508)

## [5.1.18] - 2026-08-22

- Dreaming P0 (5/6): record how each run went, and to what it is attributable (#507)

## [5.1.17] - 2026-08-22

- Dreaming P0 (4/6): let a SKILL.md declare what success means (#515)

## [5.1.16] - 2026-08-22

- fix(tools): parse quoted shell operators safely (#513)

## [5.1.15] - 2026-08-22

- Dreaming P0 (3/6): persist outcome records and their attributions (#505)

## [5.1.14] - 2026-08-22

- chore: sync Cargo.lock with the workspace manifests (#512)

## [5.1.13] - 2026-08-22

- Dreaming P0 (2/6): retrieval log linking recalled memories to a conversation (#504)

## [5.1.12] - 2026-08-22

- Dreaming P0 (1/6): core outcome vocabulary (#503)

## [5.1.11] - 2026-08-21

- feat: add official macOS install flow (#501)

## [5.1.10] - 2026-08-21

- Dreaming (stack base): design for the self-improvement outer loop (#472)

## [5.1.9] - 2026-08-21

- test(memory): executable harness for every lifecycle stage transition (#499)

## [5.1.8] - 2026-08-21

- feat(memory): admission control, duplicate-write counter split, and scoped recall (#498)

## [5.1.7] - 2026-08-21

- Phase 4 (E): APNs push for pending credential requests (#493)

## [5.1.6] - 2026-08-20

- Phase 2 (C): origin allowlist + WebChat approvals panel — completes Phase 2 (#491)

## [5.1.5] - 2026-08-20

- Phase 2 (B): device pairing, per-device tokens, revocation — suite reaches 16/16 (#490)

## [5.1.4] - 2026-08-20

- fix(caldav): reject clobbered credentials before issuing a request (#496)

## [5.1.3] - 2026-08-20

- fix(cron): append a user turn to scheduled job runs (#494)

## [5.1.2] - 2026-08-20

- fix: repair two lint failures from the Rust 1.98 toolchain bump (#495)

## [5.1.1] - 2026-08-20

- Phase 2 (A): the agent can no longer overwrite or delete a credential (#489)

## [5.1.0] - 2026-08-20

- perf(providers): make Ollama requests KV-cache friendly (#488)

## [5.0.0] - 2026-08-20

- Phase 1: evaluation harness for the credential guard (#487)

## [4.6.0] - 2026-08-20

- fix(cron): carry real context into scheduled runs (#486)

## [4.5.15] - 2026-07-06

- perf(tools): reuse IMAP sessions and HTTP clients, hoist regexes, stream file reads (#478)

## [4.5.14] - 2026-07-06

- perf(store): normalize conversation storage — append messages instead of rewriting the blob (#485)

## [4.5.13] - 2026-07-06

- chore: sync Cargo.lock with workspace version 4.5.7 (#479)

## [4.5.12] - 2026-07-06

- perf(cli): lazy embedder, background index rebuild, concurrent startup (#483)

## [4.5.11] - 2026-07-06

- perf(gateway,channels): shard rate limiter, single-pass routing, cheaper SSE and channel loops (#480)

## [4.5.10] - 2026-07-06

- perf(agent): stop re-serializing history and rebuilding schemas every iteration (#477)

## [4.5.9] - 2026-07-06

- perf(store): run SQLite work on blocking threads, tune pragmas (#476)

## [4.5.8] - 2026-07-06

- perf(providers): linear stream buffering, fix UTF-8 chunk-boundary corruption (#475)

## [4.5.7] - 2026-07-06

- fix: resolve cargo-audit vulnerabilities in CI (#481)

## [4.5.6] - 2026-06-07

- chore: sync Cargo.lock workspace versions to 4.5.5 (#473)

## [4.5.5] - 2026-06-07

- Computer-use Phase 5: capability gate + read-only mode (security hardening) (#471)

## [4.5.4] - 2026-06-07

- Wiki discoverability: summaries, backlinks/orphans, related-page hints (#469)

## [4.5.3] - 2026-06-07

- Computer-use Phase 4: labeled coordinate-grid overlay for screenshots (#470)

## [4.5.2] - 2026-06-07

- Computer-use Phase 3: enigo+xcap backend + CLI wiring (optional feature) (#468)

## [4.5.1] - 2026-06-07

- memory: honor search tags, surface extracted facts, prompt recall (#466)

## [4.5.0] - 2026-06-06

- Computer-use foundations: image-bearing tool results + computer-use tool (#467)

## [4.4.0] - 2026-06-06

- Add intra-loop todo list that survives compaction (#465)

## [4.3.1] - 2026-06-04

- fix(caldav): strip whitespace from the Google app password (#464)

## [4.3.0] - 2026-06-02

- Add internal wiki tool: filesystem-backed interlinked HTML knowledge base (#463)

## [4.2.0] - 2026-06-02

- feat(agent): seed `skills` into the active set so authoring is reachable (#462)

## [4.1.4] - 2026-06-01

- Add vision (image input) support to the Ollama provider (#460)

## [4.1.3] - 2026-06-01

- Raise snapshot max_depth default to 50 for deep SPAs (#461)

## [4.1.2] - 2026-06-01

- Group caldav under the integration tool category (#459)

## [4.1.1] - 2026-06-01

- feat(recall): persist compaction-displaced history across restarts (#458)

## [4.1.0] - 2026-05-29

- Add CalDAV tool for Google Calendar integration (#456)

## [4.0.2] - 2026-05-28

- build(deps): bump openssl from 0.10.79 to 0.10.80 (#447)

## [4.0.1] - 2026-05-28

- fix(browser): reframe stale-ref recovery payload as observation, not failure (#455)

## [4.0.0] - 2026-05-28

- feat(gateway): Apollo BFF integration contract (#454)

- feat(gateway): Apollo BFF integration — `/api/conversations` now lists
  full `{id, title, createdAt, updatedAt}` objects, `POST` accepts an
  optional `title`, `/api/conversations/{id}/messages` exposes the
  transcript, and the SSE stream emits `text`/`done` events with the
  shape Apollo's HTTP client expects.

## [3.5.3] - 2026-05-28

- Forward structured error context to the agent on tool failure (#453)

## [3.5.2] - 2026-05-28

- fix(browser): self-heal stale refs in act instead of relying on the model (#452)

## [3.5.1] - 2026-05-26

- Remove tool circuit breaker that disabled tools after repeated failures (#451)

## [3.5.0] - 2026-05-25

- feat(mcp): credential refs + chat REPL with no-echo secret onboarding (#448)

## [3.4.0] - 2026-05-20

- feat(mcp): support stdio transport and arbitrary HTTP headers per server (#446)

## [3.3.4] - 2026-05-20

- fix(tools): bound HttpSession, AdaptiveStore, and SnapshotStore caches (#445)

## [3.3.3] - 2026-05-18

- refactor(agent): share task_complete loop logic + retry-cap test (#444)

## [3.3.2] - 2026-05-18

- refactor(agent): hide task_complete until the model uses its first tool (#442)

## [3.3.1] - 2026-05-18

- feat(prompt): inject current UTC date into system prompt (#440)

## [3.3.0] - 2026-05-18

- feat(agent): add task_complete tool and gate EndTurn on it after tool use (#441)

## [3.2.1] - 2026-05-18

- fix(browser): stop calling .apply on the snapshot IIFE's return value (#439)

## [3.2.0] - 2026-05-16

- feat(agent): per-tool timeouts, circuit breaker, and tool heartbeats (#438)

## [3.1.0] - 2026-05-16

- fix(browser): process tracking, health checks, and stealth at launch (#437)

## [3.0.1] - 2026-05-16

- fix(browser): apply remote_cdp_timeout_ms to Browser::connect calls (#435)

## [3.0.0] - 2026-05-16

- feat(security): gate subagent tools behind env var + capability (#421)

## [2.10.21] - 2026-05-16

- fix(cron): inject skill body into system prompt and force tool use on iter 0 (#428)

## [2.10.20] - 2026-05-16

- fix(release): explicit versioned libstdc++ link + install diagnostics (#434)

## [2.10.19] - 2026-05-16

- fix(release): install gcc-11 and link against its libstdc++ (#433)

## [2.10.18] - 2026-05-16

- ci(release): amend merge commit on PR-merge release path (#432)

## [2.10.17] - 2026-05-16

- fix(release): add multiarch lib path so zig lld finds libstdc++ (#431)

## [2.10.16] - 2026-05-16

- fix(release): pass multiarch CFLAGS for openssl-sys zigbuild probe (#430)

## [2.10.15] - 2026-05-16

- fix(release): vendor openssl-sys for cargo-zigbuild Linux build (#429)

## [2.10.14] - 2026-05-16

- fix(release): install full Rust toolchain in macOS bootstrap step (#426)

## [2.10.13] - 2026-05-14

- fix(release): bootstrap rustup before build on macos-14 runner (#425)

## [2.10.12] - 2026-05-14

- fix(release): use cargo-zigbuild for glibc 2.35-compatible linux build (#422)

- fix(release): build linux x86_64 with cargo-zigbuild to keep glibc 2.35 compat
- security(deps): bump lettre to 0.11.22 (RUSTSEC-2026-0141, boring-tls feature unused)

## [2.10.11] - 2026-05-13

- feat(agent): add recall_append for manual context stash (#420)

## [2.10.10] - 2026-05-08

- fix(release): pin fastembed to 4.9.1 so Ubuntu 22.04 binary links (#418)

## [2.10.9] - 2026-05-08

- ci(release): build x86_64 linux on ubuntu-22.04 for glibc 2.35 compat (#417)

## [2.10.8] - 2026-05-08

- chore: sync Cargo.lock with v2.10.7 workspace version (#416)

## [2.10.7] - 2026-05-07

- Refresh README description and architecture for current agent (#415)

## [2.10.6] - 2026-05-04

- fix(cron): match skills referenced by natural-language task strings (#411)

## [2.10.5] - 2026-05-04

- fix(cron): inline skill body and stamp channel context onto job conversation (#410)

## [2.10.4] - 2026-05-03

- fix(cron): catch refusal idle responses and inherit channel on create (#409)

## [2.10.3] - 2026-05-03

- fix(cli): wire message tool to Telegram/Slack/Signal channels (#407)

## [2.10.2] - 2026-05-03

- feat(sandbox): add NetDiscovery capability for raw-packet LAN scans (#408)

## [2.10.1] - 2026-05-03

- fix(tools): make credential_read/write keychain params conditional (#405)

## [2.10.0] - 2026-05-01

- feat: add prompt tracing with trace_id correlation (#404)

## [2.9.1] - 2026-05-01

- fix(agent): execute scheduled briefings instead of asking for tasks (#403)

## [2.9.0] - 2026-04-29

- feat: event-driven agent loop with multi-modal content support (#400)

## [2.8.2] - 2026-04-29

- build(deps): bump openssl from 0.10.77 to 0.10.78 (#389)

## [2.8.1] - 2026-04-29

- feat(browser): pierce shadow DOM and iframes, occlusion-aware snapshot (#401)

## [2.8.0] - 2026-04-29

- feat(channels): add Slack channel via Socket Mode with thread-aware replies (#399)

## [2.7.1] - 2026-04-29

- feat(agent): preserve compaction-displaced history via RLM recall tools (#398)

## [2.7.0] - 2026-04-28

- feat(agent): enable subagent delegation via agents_list/subagents tools (#397)

## [2.6.14] - 2026-04-28

- fix(store): make non-macOS credential path safe for headless Linux/Docker (#396)

## [2.6.13] - 2026-04-26

- fix(agent): catch progress-narration responses in loop classifier (#393)

## [2.6.12] - 2026-04-26

- feat(skills): add load action so skills are actually invoked, not just narrated (#394)

## [2.6.11] - 2026-04-24

- feat(agent): configurable max_context_tokens for local inference (#391)

## [2.6.10] - 2026-04-23

- fix(agent): target compaction output cap at every recursion step (#390)

- fix(agent): thread the compacted-summary token cap through every summarizer call so the recursive reducer targets the final output size (not just the single-call input budget) — prevents post-compaction prompts from still exceeding the provider HTTP timeout when the model ignores the "1000 words" hint
- fix(agent): repair oversized stored summaries on agent-loop start so conversations compacted by pre-fix code can't wedge the next model call with a bloated prompt — pure truncation, no extra model calls

## [2.6.9] - 2026-04-20

- fix(agent): hard cap on compacted-history summary size (#388)

- fix(agent): hard cap on compacted-history summary size so an oversized summary can't refill the context window

## [2.6.8] - 2026-04-19

- feat(tools): add tools_list and tools_load meta-tools (#387)

## [2.6.7] - 2026-04-19

- fix(agent): halve compaction input budget to avoid provider timeouts (#386)

## [2.6.6] - 2026-04-19

- fix(agent): recursive compaction for oversized histories (#385)

## [2.6.5] - 2026-04-18

- fix(memory): default retain() to Working lifecycle stage (#383)

## [2.6.4] - 2026-04-18

- feat(memory): auto-persist every conversation turn to working memory (#382)

## [2.6.3] - 2026-04-18

- fix(agent): derive compaction threshold from provider's context limit (#381)

## [2.6.2] - 2026-04-17

- refactor(tools): remove tts, image_generate, and pdf tools (#379)

## [2.6.1] - 2026-04-17

- fix(providers): stop overriding server's num_ctx by default (#380)

## [2.6.0] - 2026-04-17

- feat: hot-reload skills and add skill_delete tool (#378)

## [2.5.0] - 2026-04-17

- refactor(tools): replace net_* tools with network-recon skill over `exec` (#377)

## [2.4.4] - 2026-04-17

- feat(cron): persistent conversations across scheduled runs (#375)

## [2.4.3] - 2026-04-17

- feat(providers): make Ollama provider context-window aware (#374)

## [2.4.2] - 2026-04-16

- fix(providers): raise Ollama HTTP timeout to 15 min and skip retry on timeout (#373)

## [2.4.1] - 2026-04-16

- feat: enable thinking mode by default for Ollama models (#372)

## [2.4.0] - 2026-04-16

- feat: add task queue with dedup and bounded concurrency for cron jobs (#370)

## [2.3.6] - 2026-04-16

- fix: grant net_discovery capability to Telegram chat sessions (#371)

## [2.3.5] - 2026-04-16

- fix: prevent Ollama 500s from context window overload (#368)

## [2.3.4] - 2026-04-16

- Fix rustls-webpki vulnerabilities RUSTSEC-2026-0098 and RUSTSEC-2026-0099 (#369)

## [2.3.3] - 2026-04-15

- Fix stop reason fallthrough causing misleading re-prompts and infinite loops (#367)

## [2.3.2] - 2026-04-15

- Expose Telegram chat ID and thread ID to the agent (#364)

## [2.3.1] - 2026-04-15

- fix: handle stream read errors gracefully instead of crashing (#366)

## [2.3.0] - 2026-04-15

- feat: add network device discovery mechanisms (Part 1) (#365)

## [2.2.6] - 2026-04-15

- Fix agent visibility of Telegram chat IDs (#363)

## [2.2.5] - 2026-04-14

- Debug Telegram chat IDs and fix silent bare @mention drops (#362)

## [2.2.4] - 2026-04-14

- debug: add raw JSON logging for Telegram updates to diagnose chat ID issues (#361)

## [2.2.3] - 2026-04-12

- fix: add missing sandbox requirements for net_discovery and nodes tools (#360)

## [2.2.2] - 2026-04-12

- debug: dump raw LLM response when message text is empty (#359)

## [2.2.1] - 2026-04-12

- fix: require explicit EndTurn stop reason before exiting agent loop (#358)

## [2.2.0] - 2026-04-12

- feat: add net_discovery tool for network discovery (#357)

## [2.1.0] - 2026-04-12

- fix: replace hardcoded sandbox allowlist with Tool::sandbox_requirements() (#356)

## [2.0.4] - 2026-04-12

- fix: add net_scan, net_admin, net_audit to runner sandbox policy allowlist (#354)

## [2.0.3] - 2026-04-12

- fix: Data Protection Keychain via provisioning profile (#353)

## [2.0.2] - 2026-04-12

- refactor: simplify system prompt, remove orchestration pipeline, clean up agent loop (#351)

## [2.0.1] - 2026-04-12

- Improve agent persistence: raise iteration limits, add context flush, strengthen prompts (#350)

## [2.0.0] - 2026-04-12

- refactor: replace RLM text markers with REPL-style tool-based context exploration (#256)

## [1.4.12] - 2026-04-12

- [feat] register Gmail credentials in secret registry (#346)

## [1.4.11] - 2026-04-12

- [fix] read tool returns NotFound for missing files (#344)

## [1.4.10] - 2026-04-12

- Add central secret registry and cross-platform OS keychain support (#343)

## [1.4.9] - 2026-04-12

- Fix orchestration pipeline timeout by adding deadline awareness and missing timeouts (#342)

## [1.4.8] - 2026-04-12

- Add tool availability checking to prevent unavailable tools from being used (#341)

## [1.4.7] - 2026-04-11

- Fix credential_read tool to return actual credential values (#340)

## [1.4.6] - 2026-04-11

- feat: increase Telegram heartbeat timeout from 5 to 30 minutes (#329)

## [1.4.5] - 2026-04-11

- fix: upgrade croner v2→v3 and improve cron tool error messages (#262) (#264)

## [1.4.4] - 2026-04-11

- fix: make account/service required in credential tool schemas (#263) (#265)

## [1.4.3] - 2026-04-11

- fix: harden release script against special characters in PR titles (#261)

## [1.4.2] - 2026-04-11

- fix: enforce account and service as required params for keychain source in credential_read schema (#259)

## [1.4.1] - 2026-04-11

- Fix net_scan timeout: skip non-retryable errors and add deadline awareness (#258)

## [1.4.0] - 2026-04-11

- Add central secret registry and cross-platform OS keychain support (#255)

## [1.3.3] - 2026-04-11

- Drop Intel macOS build, fix release workflow (#257)

## [1.3.2] - 2026-04-11

- Fix macOS release builds: pin runners to correct architectures, add manual dispatch (#254)

## [1.3.1] - 2026-04-11

- Show Telegram conversations in web UI, persist chat mapping (#253)

## [1.3.0] - 2026-04-11

- Add network reconnaissance tools and skill (net_scan, net_admin, net_audit) (#252)

## [1.2.0] - 2026-04-11

- Add Obsidian vault integration with automatic Notion document sync (#246)

## [1.1.4] - 2026-04-11

- Add Telegram forum topic (thread) support (#251)

## [1.1.3] - 2026-04-11

- Add task scheduling with SQLite job store and executor loop (#247)

## [1.1.2] - 2026-04-11

- Fix semver release action: use GitHub App token to push to protected main (#249)

### Added
- Semantic versioning with git metadata embedded at build time
- `--version` / `-V` CLI flag prints version, git hash, and build date
- Version banner logged at startup
- CHANGELOG.md following Keep a Changelog format
- Release script (`scripts/release.sh`) for automated version bumps
- GitHub Actions release workflow for tag-triggered builds

## [0.1.0] - 2026-04-11

### Added
- Initial release
- Multi-crate workspace: core, store, gateway, agent, providers, tools, channels, skills, cli, memory
- Anthropic Claude and Ollama model providers
- Axum-based HTTP gateway with authentication
- SQLite-based persistent storage with encrypted credentials
- Communication channels: WebChat, Telegram, Signal, Video
- Hybrid memory system with fastembed embeddings, BM25, temporal, and knowledge graph retrieval
- Built-in tools: browser automation, email, Notion, file operations
- Composable skill system with YAML definitions
- OS-level sandbox and code execution isolation
- macOS Keychain integration for credential management
- CI pipeline: check, clippy, test, fmt, security audit
