# Data Model

Two SQLite databases, opened independently, never joined.

| File | Owner | Tables |
|---|---|---|
| `<data_dir>/db/store.db` | `rustykrab-store` | 32 tables + 29 indexes |
| `<data_dir>/memory.db` | `rustykrab-memory` | 4 tables + 1 FTS5 virtual table + 9 indexes |

DDL is idempotent (`CREATE TABLE IF NOT EXISTS`) inside
`Store::run_migrations` / `SqliteMemoryStorage::run_migrations`, followed by
additive `ALTER TABLE` blocks guarded by `PRAGMA table_info`. There is no
version table and no down-migration; the schema is whatever the union of every
guarded ALTER produces.

## `store.db`

### Conversation history

```
conversations(id PK, data JSON, title, created_at, updated_at)
messages(conversation_id, idx, data JSON, PK(conversation_id, idx))
recall_archive(conversation_id PK, archive JSON, created_at, updated_at)
```

`conversations.data` holds a `Conversation` with `messages` stripped —
`meta_only()` builds it as an explicit struct literal so adding a field to
`Conversation` forces a decision here. That is a good pattern.

`title`, `created_at`, `updated_at` are promoted out of the JSON into real
columns so `list_summaries` never parses JSON. `summary`, `detected_profile`,
`channel_source`, `channel_id`, `channel_thread_id` stay inside the blob.

**Assessment: mostly right, one soft spot.** Normalising messages into rows was
the correct call — it is what makes `save_turn` an append instead of a full
rewrite. Keeping low-cardinality metadata in a JSON blob is fine while nothing
queries it. But `channel_source`/`channel_id`/`channel_thread_id` *are*
queried — just in the opposite direction, via two dedicated tables (below).
They are one fact stored in two shapes.

### Channel binding

```
channel_bindings(channel, external_key,
                 conv_id REFERENCES conversations(id) ON DELETE CASCADE,
                 created_at,
                 PRIMARY KEY (channel, external_key))
   INDEX (conv_id)
```

**Resolved since the first pass.** This was two tables —
`telegram_chat_map(chat_id, thread_id)` and
`slack_chat_map(team_id, channel_id, thread_ts)` — expressing one relation
twice, with Signal having neither and therefore no persistence at all. The
addressing tuple is now flattened to `external_key` by
`ChannelAddress::external_key`, so the spelling is derived in one place
rather than at each call site.

The cascade closed a live bug: deleting a conversation through the API left
the binding pointing at it, and the channel answered *"Internal error — please
try again"* to that message and every message after it. Legacy databases fold
both tables into this one on first boot and drop them; bindings naming a
conversation that no longer exists are not carried over, because they cannot
be and because they are exactly the rows that were breaking the channel.

The in-memory half of that bug — a channel loop caching the resolved id and
never reconsulting the binding — is handled by `load_or_rebind`, which treats
a conversation that no longer loads as an instruction to start a new one.
Only `NotFound` is healed; a storage failure propagates, because minting a
replacement conversation because the disk is unhappy would discard history
that is still there.

**Remaining:** `conversations.data` still carries `channel_source`,
`channel_id` and `channel_thread_id` inside its JSON blob, so the same fact
lives in two shapes with nothing reconciling them. Low-severity — nothing
queries the blob copy — but it is the residue of the old design.

### Channel inbound admission journal

```
channel_inbound(message_id TEXT PRIMARY KEY, channel, external_key, data,
                conversation_id REFERENCES conversations(id) ON DELETE CASCADE,
                status CHECK(status IN ('accepted','retained','cancelled')),
                created_at DEFAULT CURRENT_TIMESTAMP)
   INDEX (channel, external_key) WHERE status = 'accepted'
```

`InboundStore` journals the exact user `Message` UUID and JSON before Telegram
or Slack launches or injects a turn. Assignment is nullable until the binding
resolves. Only a successful conversation save can mark matching history IDs
`retained`; this means durable history, not successful execution or delivery.
Reset cancels the exact captured admission IDs, leaving later arrivals intact.
An independent SQLite reopen test checks identity, idempotence and cascade.

This is not an exactly-once upstream queue: channel-generated UUIDs do not
deduplicate transport replays, and the pre-admission transport gap remains.
After restart pending entries generate a warning, not automatic replay of
possibly applied external actions. Compacted-away IDs can remain pending.
Conversation deletion cascades bound entries; unassigned entries have no TTL
or recovery UI yet. Data has the same plaintext-at-rest exposure as chat rows.

### Secrets and the credential guard

```
secrets(name PK, data BLOB, created_at, updated_at, version DEFAULT 1)
secret_versions(name, version, data BLOB, replaced_at, replaced_by,
                PK(name, version))
secret_audit(id AUTOINC, name, op, authority, request_id, at)
credential_requests(id PK, name, action, proposed_data BLOB, reason,
                    conversation_id, status, created_at, decided_at, decided_by,
                    target_version, service, fields, link_token_hash,
                    link_expires_at)
```

**Assessment: the best-designed part of the schema.** Current value, superseded
values, and the audit log are three separate concerns in three tables.
`target_version` on a request is optimistic concurrency done properly — a stale
approval cannot clobber a newer user edit. Only the hash of the one-time link
token is stored. `secret_audit` is append-only with a `(name, at DESC)` index.
The partial index `idx_credential_requests_pending ON (name) WHERE status =
'pending'` matches the only hot query exactly.

Two notes: `secret_versions` has no FK to `secrets` — deliberately, since a
deleted secret must stay recoverable, and that should be a comment on the
table. And `credential_requests.conversation_id` is an unenforced reference.

### Payment approvals

```
payment_requests(id PK, conversation_id, merchant, origin, amount_minor,
                 currency, description, status, created_at, decided_at,
                 decided_by, card_last4, used_at, link_token_hash,
                 link_expires_at, claimed_at, duplicate_of,
                 duplicate_confirmed)
```

One purchase the agent asked the user to approve: the merchant, the exact
origin a card may be entered on, and the most it may pay, in integer minor
units. **The card is not in this table or anywhere else on disk** — it lives in
`CardVault`, an in-memory map keyed by request id, until the agent presses pay,
15 minutes pass, a newer request in the same conversation supersedes it, or the
daemon restarts. The row is the approval and its audit trail; `card_last4` is
the only card-derived value kept. Like credential links, only the hash of the
one-time approval link is stored.

Status runs `pending → authorized → paying → used`, with `declined`, `expired`,
`superseded` and `held` as the other terminal states. An `authorized` row whose
card is no longer in the vault is marked `expired` the next time anything asks,
so the record never claims an approval nothing can act on. The partial index
`idx_payment_requests_live ON (conversation_id) WHERE status IN ('pending',
'authorized', 'paying')` serves the one-purchase-per-conversation supersede and
the browser's "may this conversation pay here" lookup; a `paying` row is live,
because it is a press in flight, and a `held` row is not, because it was stopped
before the user was ever asked. `conversation_id` is an unenforced reference,
for the same audit reason as on `credential_requests`.

**`paying` is the single-spend lock, and the row is where it lives.** Tool
calls in one model turn run concurrently, and the earlier design read the card
with `authorized_for`, which returns a *clone*: two `pay` calls on one approval
both got a card, both pressed, and the second `mark_used` updated zero rows and
discarded the count. The press is now claimed first. `claim_for_pay` runs one
conditional `UPDATE` whose rows-affected count must be exactly 1:

```sql
UPDATE payment_requests SET status = 'paying', claimed_at = ?now
 WHERE id = ?id AND status = 'authorized'
   AND NOT EXISTS (SELECT 1 FROM payment_requests
                    WHERE status = 'paying' AND id <> ?id)
   AND NOT EXISTS (SELECT 1 FROM payment_requests
                    WHERE status = 'used' AND used_at > ?now - ?cooldown_ms)
```

Three guarantees ride on that statement. **Single spend**: a second claim on the
same request finds a row that is no longer `authorized`. **A global lock**: the
second `NOT EXISTS` clause means at most one row is `paying` across the whole
daemon — a checkout is a serial act, and two at once is far more likely a
runaway loop than two purchases. **A throttle**: the third clause refuses while
anything was marked `used` inside the cooldown (default 30 s,
`RUSTYKRAB_PAYMENT_COOLDOWN_SECS`, `0` disables). Only the winner of the row is
handed the card, and it is *taken* out of the vault rather than copied, so the
loser gets neither. A won row whose card had already left the vault is marked
`expired` instead, so it cannot hold the lock for a press that can never happen.
A claim that touches no rows is diagnosed against the same connection into a
typed refusal — `NotAuthorized { status }`, `AnotherPaymentInFlight`,
`Cooldown { remaining }` — each carrying a message that tells the model what to
do next.

`mark_used` moves `paying → used` and errors on zero rows rather than shrugging.
The one route back to `authorized` is `release_claim`, for a press the browser
can prove never left the process; it restores the card on its *original* vault
deadline, so a claim/release loop cannot extend `CARD_TTL`. **Stale claims**:
a `paying` row whose `claimed_at` is older than `STALE_CLAIM_MS` (2 minutes) is
swept to `used`, never back to `authorized` — a daemon that died mid-press may
well have charged the merchant, and guessing otherwise risks the second charge
the lock exists to prevent. Its `used_at` is set to `claimed_at`, which is when
the press would have happened and keeps a long-stuck lock from imposing a fresh
cooldown the moment it clears. The sweep runs in `sweep_expired` and at the head
of `claim_for_pay` and `authorized_for`, so a crash cannot wedge the global lock
until someone notices.

**`held` stops the same purchase being made twice.** Everything above protects
one *approval* from being spent twice; none of it stops the agent buying the
same thing twice. An agent that has lost track of a booking it already made —
a turn resumed from a stale summary, a cron re-run, the user asking again
because no confirmation email arrived — files a fresh request, the user sees a
plausible approval page for a purchase they do want, and pays for the ferry
twice. Each half is correct in isolation, which is why nothing caught it.

The **duplicate key** is `(origin, amount_minor, currency)` within
`DEFAULT_DUPLICATE_WINDOW_MS` (24 h, `Store::with_duplicate_window_ms` from
`RUSTYKRAB_PAYMENT_DUPLICATE_WINDOW_HOURS`; `0` disables). `description` and
`merchant` are deliberately *not* in the key: both are model-authored, and a key
the model can reword its way past is not a key. The origin is canonicalised from
the checkout URL and is what the card is actually bound to. A day is the shape
of the mistake — the same site and amount a week later is more likely a standing
order.

`file` looks for an earlier request matching the key whose status is live or
spent — `pending`, `authorized`, `paying`, `used`, `held` — with one exclusion:
within the *same* conversation a `pending` or `authorized` prior is the ordinary
re-file (the cart total changed) and is handled by the supersede path, so it
does not count. A `used` or `paying` prior in the same conversation does count,
and across conversations everything in that list counts. `declined`, `expired`
and `superseded` never count: each is a request that demonstrably produced no
charge. On a match the new row is inserted `status = 'held'` with `duplicate_of`
naming the earlier *payment*, no approval link is minted, and — importantly —
nothing is superseded, because a hold must not kill a live approval the user
already gave.

**The model cannot opt out.** `PaymentTerms::confirm_duplicate` is honoured only
when a `held` row with the same key already exists **in the same conversation**,
i.e. the agent was stopped and the user answered. Then the new row is filed
`pending` with `duplicate_confirmed = 1`, `duplicate_of` pointing at the payment
(not at the hold), and the held row is marked `superseded`. Set on a first
attempt, where no held row exists, the flag is ignored entirely and the request
is judged as if it were absent — otherwise the whole check would be one JSON
field away from being switched off by the party it exists to restrain.

The check runs a second time in `claim_for_pay`, because a twin can be approved
and paid in the minutes between filing and the browser reaching the pay button,
and by then a hold is no longer available. The clause added to the same
conditional `UPDATE`:

```sql
   AND (duplicate_confirmed = 1 OR ?window_ms = 0
        OR NOT EXISTS (SELECT 1 FROM payment_requests AS twin
                        WHERE twin.id <> ?id
                          AND twin.status IN ('used', 'paying')
                          AND twin.origin = payment_requests.origin
                          AND twin.amount_minor = payment_requests.amount_minor
                          AND twin.currency = payment_requests.currency
                          AND ABS(twin.created_at
                                  - payment_requests.created_at) < ?window_ms))
```

The window is measured between the two rows rather than from now, so it says the
same thing the key at filing says whichever row came first. The refusal is
`PayRefusal::Duplicate { earlier }`, carrying the earlier payment so the model
can say *what* it nearly paid twice; `retry_safe()` is false, and the diagnosis
checks it **before** `AnotherPaymentInFlight` and `Cooldown` even though all
three may hold at once — those two say "wait and press again", which here is a
loop ending in the second charge.

The partial index `idx_payment_requests_dup ON (origin, amount_minor, currency,
created_at) WHERE status IN ('pending', 'authorized', 'paying', 'used', 'held')`
serves both lookups, and excludes the terminal rows that make up the bulk of an
old table and can never match.

### Devices and pairing

```
devices(id PK, name, token_hash BLOB, created_at, last_seen_at, revoked_at,
        push_token)
pairing_codes(code_hash BLOB PK, expires_at, used_at)
```

**Assessment: correct.** Tokens stored only as SHA-256 hashes; revoked rows
retained so audit entries naming them still resolve; single-use codes with
expiry. Nothing to change.

### Scheduling

```
scheduled_jobs(id PK, schedule, task, channel, chat_id, thread_id, one_shot,
               enabled, next_run_at, last_run_at, created_at, conversation_id,
               created_version, timezone, work_item_id, execution_json)
   INDEX (next_run_at) WHERE enabled = 1
job_runs(id PK, job_id, status, output, started_at, finished_at,
         rustykrab_version)
   INDEX (job_id, finished_at DESC)
```

**Assessment: right shape.** Job definition and job history are correctly
separated; the partial index on `next_run_at WHERE enabled = 1` is exactly the
poller's query. `job_runs.job_id` now cascades from `scheduled_jobs`, including
for existing databases through FK adoption, so deleting a job cannot orphan
its run history. `created_version` / `rustykrab_version` stamping is a useful
way to attribute behaviour to a build.

Recurring jobs are deduplicated on `(task, channel, chat_id, thread_id)` at
insert, under the same lock as the write. The tuple deliberately excludes
`schedule`: a second job running the same task on a *different* schedule is
exactly what a failed replace leaves behind, and it is indistinguishable from
intent afterwards. `JobStore::create_job` takes an `allow_duplicate` escape
hatch for the case that is genuinely two jobs — the same task at 8:00 and
17:30 cannot be one expression when the minute fields differ. `delete_job`
answers `NotFound` rather than `Ok(false)`, so "deleted it" and "there was
nothing to delete" are not the same successful call.

`timezone` holds the IANA zone the `schedule` string is written in; every
timestamp column stays UTC. The split matters because an offset is not a
timezone: storing `next_run_at` alone is enough to fire a job once, but not to
advance it, since the offset between 09:00 local and its UTC instant changes at
each DST transition. Keeping the zone means `mark_executed` re-derives the
offset from the zone database on every advance, so a job holds its wall-clock
time year-round. Rows predating the column read back as `UTC`, which is the
lens they were created under — the migration backfills rather than
reinterprets, because moving a live job's fire time is not a migration's call
to make.

`work_item_id` is the control layer's link from a job to the work item its
latest firing became (control-layer plan, section 13), added by a guarded
`ALTER`. It is nullable and unenforced, since the item may be archived while
the job keeps its schedule. With `RUSTYKRAB_CRON_WORK_ITEMS=1` the daemon
writes it for every firing (`rustykrab-cli/src/scheduled_work.rs`); the
controller reads it (`job_for_work_item`) to run a firing in the job's own
`conversation_id`, a column no model writes, so no filing can point a run at
a conversation of its choosing. With the switch off (the default) nothing
writes it and jobs run through the task queue as before.

`execution_json` is an additive nullable resource-requirement contract. Older
rows remain NULL. `create_managed_job` validates and inserts it atomically with
the job; malformed JSON fails a read instead of selecting an unconstrained
worker. Enabling `RUSTYKRAB_WORK_MANAGER` also enables the durable firing path.
The execution contract is not a credential or a writable work-item status.

The remaining duplication is `(channel, chat_id, thread_id)` on
`scheduled_jobs`: it repeats addressing information that can also live in
`channel_bindings`. That is intentional today because a scheduled job retains
its own delivery target after its originating conversation is deleted.

### Delegated tasks

```
delegated_tasks(id PK, message, conversation_id, status, result, error,
                principal, hop_budget, allowed_tools, trace_id,
                created_at, started_at, finished_at, work_item_id,
                required_tools, brief, run_id, result_json, usage,
                attempts DEFAULT 0)
   INDEX (status, created_at)
   INDEX idx_delegated_tasks_run (run_id) WHERE run_id IS NOT NULL
```

`work_item_id` arrived with the control layer, for the work item a task runs
on the controller that leased it; like the `scheduled_jobs` column it is
nullable and unenforced (the item lives in another machine's store). Phase 5
writes it, with the rest of a structured submission: `required_tools` (JSON,
activated before the node's first model call, inside its ceiling), `brief`
(the typed brief as JSON), and `run_id`, the submitting controller's run,
which makes a submission idempotent: at most one task per run, found again by
`idx_delegated_tasks_run`. A structured task's result is typed:
`result_json` is the section 5 `ResultReport`, and `usage` what the run
spent. `attempts` counts claims; a restart returns a `running` task to
`queued` instead of failing it, and fails it only once it has been claimed
three times.

**Assessment: correct.** The worker's hot query is "oldest queued", and the
index is `(status, created_at)`; a resubmission's lookup by run has its own
partial index. `allowed_tools` as a serialised list is
acceptable — it is a policy snapshot, not a queryable relation.

### Outcome instrumentation

```
outcome_records(id PK, conversation_id, session_id, recorded_at,
                verdict CHECK IN (success|failure|ambiguous),
                signal  CHECK IN (verifiable|explicit|implicit|judge),
                confidence, detail, tool_calls, tool_failures, iterations,
                compactions, rustykrab_version)
   INDEX (recorded_at DESC), INDEX (conversation_id, recorded_at DESC)
outcome_attributions(record_id REFERENCES outcome_records(id) ON DELETE CASCADE,
                     kind CHECK IN (skill|memory|tool), target_id,
                     PK(record_id, kind, target_id))
   INDEX (kind, target_id)
```

Analysis passes are kept alongside them:

```
dream_reports(id PK, generated_at, readiness, total_records, summary,
              report)                       -- full AnalysisReport as JSON
   INDEX (generated_at DESC)
```

Two denormalised columns (`readiness`, `total_records`) so "has this ever been
ready?" is a query rather than a JSON scan; the rest is stored as JSON because
the shape of an analysis will change and a schema per revision is not worth the
migrations. Capped at 2000 rows, pruned on insert.

Without this table the only record that the outer loop ran at all was a log
line, which made the Phase 1 gate — "reports show real, actionable patterns" —
unanswerable by anything but a human with `grep`.

A mutating cycle records its whole change-set before touching anything, which is
what makes staged work inert and promoted work reversible:

```
dream_cycles(id PK, agent_id, kind,
             status CHECK IN (staged|promoted|rolled_back|aborted),
             started_at, promoted_at, summary, rustykrab_version)
   INDEX (agent_id, status, started_at DESC)
dream_changes(cycle_id REFERENCES dream_cycles(id) ON DELETE CASCADE,
              seq, op, target_id, payload,
              applied INTEGER NOT NULL DEFAULT 0,
              PK(cycle_id, seq))
   INDEX (target_id)
```

`applied` is the column the reversal path turns on, and it is not decoration.
Promotion skips changes whose target moved between planning and promoting; a
manifest that recorded only what was *staged* would have reversal restore those
too, resurrecting a memory the cycle never retired and undoing whatever decision
did retire it. `applied_changes()` is what a reversal walks; `changes()` is the
intent, useful only for audit.

**Assessment: the most sophisticated modelling in the codebase, and correctly
normalised.** Write-once event rows; per-artifact tallies derived by
aggregation, so the scoring function can change without losing the evidence.
This is the one place with a real declared foreign key, a real cascade, and
real `GROUP BY` joins (`outcomes.rs:143-207`). `CHECK` constraints enforce the
enums at the database rather than trusting the writer.

The one flaw is not in the table but in where the referent lives: for
`kind = 'memory'`, `target_id` is a UUID in **`memory.db`**. It cannot have a
foreign key, cannot be joined, and deleting a memory silently orphans every
attribution naming it. `rustykrab-dream` analyses these tallies by id and would
report a finding against a memory that no longer exists.

### Conversational project planning

```
projects(id PK, create_request_id UNIQUE, repository_id,
         canonical_conversation_id, title, status, judgment_policy,
         current_revision, create_request,
         data, created_at, updated_at)
   FK (id, current_revision) REFERENCES project_revisions(project_id, id)
project_revisions(id PK,
                  project_id REFERENCES projects(id) ON DELETE CASCADE,
                  parent_revision, sequence,
                  request_id, request_data, author, conversation_id,
                  source_message_id, summary, project_data, data, created_at,
                  UNIQUE(project_id, sequence),
                  UNIQUE(project_id, request_id), UNIQUE(project_id, id))
   FK (project_id, parent_revision) REFERENCES project_revisions(project_id, id)
   INDEX (project_id, sequence)
plan_nodes(revision_id, project_id REFERENCES projects(id) ON DELETE CASCADE,
           id, kind, data, PK(revision_id, id))
   FK (project_id, revision_id)
      REFERENCES project_revisions(project_id, id) ON DELETE CASCADE
   INDEX (project_id, id)
plan_edges(revision_id, project_id REFERENCES projects(id) ON DELETE CASCADE,
           id, from_node, relation, to_node, data, PK(revision_id, id))
   FK (project_id, revision_id)
      REFERENCES project_revisions(project_id, id) ON DELETE CASCADE
   FK (revision_id, from_node/to_node)
      REFERENCES plan_nodes(revision_id, id) ON DELETE CASCADE
   INDEX (project_id, from_node, to_node)
```

**Assessment: sound event history with deliberately redundant read indexes.**
`project_revisions.data` is the immutable reconstruction source. The project
row is the current pointer; `plan_nodes` and `plan_edges` materialize each
revision for indexed inspection and are inserted atomically with it. Request
ids make create and apply safe to replay, and the store compares the complete
serialized command before treating a duplicate as success. Conversation and
message identifiers are provenance references rather than ownership, so they
are intentionally not foreign keys and can survive conversation deletion.

Composite foreign keys make project identity a database invariant rather than
an assumption about `ProjectStore`: current and parent revisions must belong to
the named project, materialized rows must belong to their revision, and edge
endpoints must be nodes in that same revision. Direct-SQL negative tests attempt
each cross-project write and require SQLite to reject it; `foreign_key_check`
must remain empty afterward.

### Work items (control layer)

```
work_items(id PK, kind, title, objective, done_when,
           status, status_reason, status_origin, priority, parent,
           worker_kind, origin_conversation_id, trigger_at, expires_at,
           plan_id, held_by, created_at, updated_at, closed_at,
           constraints, decisions_made, artifact_refs, required_tools,
           required_mcp_servers, writable_resources, inputs_from,
           preconditions, budget, trigger)            -- the last ten JSON
   INDEX idx_work_items_ready   (status, priority)
   INDEX idx_work_items_parent  (parent, status)
   INDEX idx_work_items_trigger (status, trigger_at)
   INDEX idx_work_items_expiry  (status, expires_at)
   INDEX idx_work_items_closed  (closed_at) WHERE closed_at IS NOT NULL
work_item_deps(item REFERENCES work_items(id) ON DELETE CASCADE,
               depends_on, kind, PK(item, depends_on, kind))
   INDEX idx_work_item_deps_upstream (depends_on, kind)
work_item_events(id AUTOINC, item, at, kind, from_status, from_reason,
                 to_status, to_reason, actor, reason, upstream, origin,
                 evidence_ref)
   INDEX idx_work_item_events_item (item, at)
   INDEX idx_work_item_events_at   (at)               -- events_since windows
work_item_evidence(id AUTOINC, item, kind, ref, hash, verified_by, at)
   INDEX idx_work_item_evidence_item (item)
   INDEX idx_work_item_evidence_kind (kind, id)
   INDEX idx_work_item_evidence_item_verified (item, verified_by)
                                                      -- monitor counts, no row read
leases(item PK REFERENCES work_items(id) ON DELETE CASCADE,
       worker, since, ttl_seconds, heartbeat_at, inputs JSON)
work_lease_history(id AUTOINC, item, worker, since, ttl_seconds,
                   heartbeat_at, inputs JSON, released_at)
   INDEX idx_work_lease_history_item (item, since)
work_spend(id AUTOINC, item, run, worker, tokens, wall_ms, iterations, at)
   INDEX idx_work_spend_item (item)
work_plans(id PK, root, filed_by, rationale, approval_question, policy,
           created_at)
work_outbox(id PK, parent, origin, channel, body, created_at, delivered_at,
            not_before)
   INDEX idx_work_outbox_pending (created_at) WHERE delivered_at IS NULL
work_item_archive(id PK, kind, title, parent, status, status_reason, worker,
                  cost JSON, closed_at, archived_at, summary, edges JSON)
   INDEX idx_work_item_archive_closed (kind, closed_at)
workers(name PK, kind, capabilities JSON, config JSON, health, last_seen,
        cost_tier, routing_record JSON, created_at, updated_at)
routing_defaults(class PK, tier, set_by, reason, set_at)
```

The durable half of the control layer
(`docs/plans/control-layer-and-worker-fleet.md`, section 13; code in
`rustykrab-store/src/work_items/`). The controller in `rustykrab-control`
reads the open items and their edges into memory, computes readiness, cascade
and roll-up there, and writes each decision back through the store. The row
types are `rustykrab_core::work` (`WorkItem`, `Edge`, `WorkEvent`, `Evidence`,
`Lease`), so the store, the controller, the tools and the CLI share one
vocabulary. `workers` arrived with Phase 3; the `questions` and
`judgment_policies` tables of section 13 are Phase 4; Phase 6's
tables are the next section.

**Workers are keyed by the registry's name, and nothing points at them.**
`leases.worker`, a lease event's `worker:<name>` actor and the archive's
`worker` column name a worker as text, because a worker's history outlives
its removal. `config` is the spec an external worker or a peer was added with
(its command, repositories and limits; a peer's node URL), which rebuilds it
after a restart. A peer's token is never in it: the registry keeps it
encrypted in `secrets` as `worker.<name>.token`, a name the row implies
rather than references. A peer's `capabilities` are what its node last
advertised, refreshed with its health.
`routing_record` is one JSON object keyed by work class; its shape is
written out in `rustykrab-store/ARCHITECTURE.md` because dreaming reads it.
It changes only through a read-modify-write in one transaction
(`WorkerStore::update_record`), so concurrent results never lose an update.
`routing_defaults` holds each routed class's default tier: seeded by the
controller with its policy's prior, moved only by an accepted routing
proposal (`set_by` names it).

**Scalar where the controller filters, JSON where it only reads.** `status`,
`status_reason` (set for `blocked` and `cancelled` only), `status_origin`,
`priority`, `parent`, `trigger_at`, `expires_at` and `closed_at` are columns,
each behind the index named for the query it serves. The list fields a
worker's brief needs are JSON, because nothing queries inside them. `trigger`
is the truth; `trigger_at` copies its `at(time)` instant for the timer sweep.
Every time is RFC 3339 UTC with nanoseconds at a fixed width, so text order is
time order and a round trip is exact.

`priority` is the item's base priority. The scheduler derives effective urgency
from unmet `blocks`/`waits_for` edges and parent gates on each pass: prerequisites
inherit the highest priority of interested open work. Inherited urgency is the
primary rank; distinct waiter count, creation time and id break ties. Inheritance
does not rewrite the base column;
closed, expired, future-triggered and approval-held donors contribute nothing.
Closing the last interested waiter removes its boost without a cleanup write.
An explicit human reorder is different: the controller validates a complete,
current order consistent with inherited urgency, then atomically writes descending base
priorities through `WorkOp::SetPriority`, with expected-value checks and decision
events. The existing column preserves the order across restart. Status, scope,
budget and `updated_at` do not change; no ordering table or migration is needed.
Failure-resolution `internal` items carry a `failure_fingerprint` artifact for
stable reuse within the same repository; the title remains a legacy fallback.
The `resolution_depth` artifact carries the bounded depth of diagnosis creation.
Creation/reuse and the blocking edge pass the existing validator atomically.

**Edges are rows, not JSON.** The primary key of `work_item_deps` answers
"what does this item wait on"; `idx_work_item_deps_upstream` answers "what
depends on this item", which every transition asks. Re-pointing (a plan B
released, an upstream superseded) rewrites `depends_on` in place and moves the
matching `inputs_from` entry with it; the `repoint` event keeps the old value
in its `upstream` column, because the row no longer does. Dropping a
superseded item's upstream edges removes only its ordering edges: its own
`supersedes` and `discovered_from` edges are history and stay.

**Closed is final, and the store enforces it.** A transition out of `done`,
`failed`, `cancelled` or `expired` is refused with a typed error, and so is
one whose expected current status is stale. The status columns, `closed_at`
and the event row are written in one transaction, and a note event (a rung, a
rejection, a warning) may not carry a status, so the log never disagrees with
the row. `Store::work_apply` runs an ordered batch of writes (inserts, edges,
re-points, transitions, notes, outbox notices) in one transaction, which is
how a filing with its supersede, and a closing transition with its cascade,
land whole or not at all.

**Unreadable values parse to the conservative case.** There is no `CHECK` on
`status` or `kind`. An unknown status, kind or worker kind, or a JSON or time
column that does not parse, makes the whole item read as `failed`, and an
unknown edge kind reads as `blocks`, so a row the controller cannot interpret
never becomes work that runs early. Such a row still appears among the open
items, so the controller holds whatever depends on it rather than losing it.

**A lease exists only while its item is active.** `leases.item` is the primary
key, so an item holds at most one. Acquiring it moves the item from `ready` to
`leased` and writes a `lease` event whose actor is `worker:<name>`, in one
transaction; a transition into any waiting or closed status drops it. The
brief's copied `inputs` are stored on the lease (section 4.3) and go with it.
What outlives the lease is its copy in `work_lease_history`, written in the
same transaction that drops the live row, whatever drops it, with
`released_at`, so what a worker was given stays readable after the item
closes or is archived; and the `run` evidence row the controller writes at
lease time: the id the run's transcript is kept under (the local worker's
conversation id, or a scheduled job's own conversation for its firing), so
a cancelled or lost run still points at its partial work.

**Activity is not completion.** The existing lease heartbeat is renewed from
adapter-observed activity; its original since timestamp remains unchanged.
Per-run counters and trusted merge-repair fingerprints are ephemeral controller
state, not new database tables or model-authored evidence. A restart reattaches
only under the existing attempt rules and rebuilds an observation baseline.
Workspace evidence freezes the fetched upstream/exact dependency base; full
project context remains durable even when unrelated history is excluded from
that base. No status alone establishes landed, deployed or effective repair.

**Spend is one row per run.** `work_spend` records what each worker run
spent (tokens across its model calls, wall time, iterations) when it ends
or is stopped, whether or not its item is still live. Totals survive retries
and restarts as observations; they never gate admission or reserve parent
capacity. Compaction writes the item's total into the archive's `cost`.
The legacy `budget` JSON stays readable, but new execution fields are zero;
finite recovery rungs remain. No schema migration is needed.

**Evidence kinds the controller reads back.** Besides the artifacts a report
claims, `work_item_evidence` carries the controller's own rows: `summary`,
`error` (`hash` the failure's fingerprint, which is how
`investigate::failure_history` finds every item that hit one), `run`,
`run_log` (the path of the run's session log, `hash` its run
id, `verified_by` the worker that wrote it; what an investigation of a failed
run opens, and what the next worker on the item is given a digest and
transcript of; every worker type writes one now, the local worker included),
`daemon_build` (written with `run` at lease time: `<version>+<commit>` of the
daemon that ran the run, `hash` its run id; the work tables carry no
`rustykrab_version` column of their own, so this row is what later tells a
failure on an older build from a failed fix), `investigation_bundle` (on a fix
item: the path of the bundle the controller wrote for that run, `hash` the
fingerprint), `resolution_outcome` (on an item released from a fix item that
parked without landing: that item's id and the fact), `attempt_state` (written
right after `run` at lease time: `hash` a digest of what could change the
attempt's outcome, `reference` the JSON it digests), `attempt_failure` (a
judged failed attempt: its run, fingerprint and class as JSON, `hash` its
attempt state), `circuit_open` (the repeated-outcome breaker tripped: the
runs and the attempt state as JSON, `hash` the fingerprint), `budget_grant`
(historical top-up evidence: `reference` the question whose answer released it,
`verified_by` who answered; retained for audit, never grants execution capacity),
`repair_generation` (on an item parked behind a capability with a registered
probe, written before the probes that judge it: `{n, cause, source_item,
permission_digest, probes}` as JSON, `hash` `<item>:<n>`, `verified_by =
'controller'`), `operation_probe` (on that capability item: the receipt a
worker's `Worker::probe` returned, `hash` the expected inputs digest,
`verified_by = 'executor:<worker>'`; what `capability_proof::capability_proven`
judges a capability's `done` and its waiter's revival by), and `classifier_rule` (a `<subclass>: <pattern>` row an
`internal` item landed, `verified_by = 'replay'` once the controller replayed
the failure through it). The last is reloaded across items on start
(`work_evidence_of_kind`), which is how a landed rule survives restarts and
aging (section 9). The SSE progress stream pages `work_item_events` by its
autoincrement `id` (`work_events_after`), not by time.

**A fix item is told apart by an artifact ref, not a column.** The ladder's
item for a recurring or unknown failure is an `internal` item whose
`artifact_refs` hold `failure_fingerprint: <fingerprint>`; each failing item it
was filed or reused for is an `item` ref, and one filed after an earlier fix
item closed `done` holds `previous_fix: <that item's id>`. One for a failure in
the daemon's own code holds `daemon_source: <source repository path>`, and its
`repo:` writable resource is that repository: what it lands is recorded like
any repository-scoped item's (a `workspace` row at lease time, `commit` and
`changed_path` rows `verified_by = 'git'`), which is what a release process
reads to take the fix further. The refs go when
the item is compacted, so a history also finds an aged-out fix item through
the `improve` rung events of the items that waited on it, which outlive
compaction. Two things about it live on disk beside the store, both under the
daemon's data directory and both pointed at by evidence rows rather than
stored in them: `run-logs/<run id>.jsonl` (every run's session log, 30 days)
and `investigations/<item>-<run>/` (a fix item's bundle for one run, 30 days).
`build-cache/<repository>/<builder>/` is also there and recorded nowhere:
Cargo's build output for that repository's worktree runs by one builder
(`slot-<key>` for the workers sharing a resource slot, `worker-<name>` for
any other), shared across its runs and safe to delete whenever no run is
building. A `build-cache/<repository>/target/` left from before per-builder directories, when
every worker shared one target directory, is no longer used and can be
deleted. So is `build-cache/cargo-home/`,
the Cargo home every worker's builds share (downloaded registry index and
sources, no credentials), equally safe to delete when nothing is building.

**Aging is lossy by design.** `work_item_archive` takes one line per
compacted closed item, written in the transaction that deletes its
`work_items` row and the edges it holds: kind, title, parent, closed status
and reason, the worker from its last `lease` event, closing time, those edges
as JSON, and a summary built from the typed fields with no model involved.
Constraints, decisions and the rest of the brief go; events and evidence stay.
Which items age is the control crate's decision (section 4.6); the store only
refuses to compact an item that is not closed. `cost` is the item's total
spend as JSON (`runs`, `tokens`, `wall_ms`, `iterations`), NULL when no run
recorded any.

`work_outbox` holds the notices a transition causes, written in the same
transaction and delivered from here, so a restart neither drops nor repeats
one; `delivered_at` is set once and `idx_work_outbox_pending` is the
notifier's queue. `not_before` (Phase 4, section 6.6) is when a notice may go:
NULL or a past time is due now; a notice written while an earlier one for the
same parent is still waiting for its time replaces that row in place, and only
while it is still waiting, so child transitions inside the coalescing window
reach the user as one message and nothing is lost to a race with delivery. A
question goes at once. `work_plans` records each accepted `work_plan` call for
`work plan <id>`; a rejected call writes no row, only a rejection event.

### Questions and standing judgment (control layer, Phase 4)

```
questions(id PK, item, root, kind, class, text, options JSON,
          default_answer, asked_class, rule, asked_by, status,
          delivered_via, answer, answered_by, answered_at,
          research_item, decision JSON, created_at, superseded_by FK → questions.id,
          answer_submission JSON nullable)
   INDEX idx_questions_item    (item, created_at)
   INDEX idx_questions_waiting (status, created_at)
         WHERE status IN ('open', 'recorded', 'researching')
judgment_policies(id PK, scope, text, checks JSON, policy JSON,
                  unrecognised JSON, granted_by, granted_at, revoked_at)
```

Section 7 of the control-layer plan, code in `rustykrab-store/src/questions.rs`.
Every question a worker asked is a row, as the router in `rustykrab-control`
classified it: `class` is the router's verdict (`blocking_now`,
`blocking_later`, `researchable`, `defaultable`, `delegated`, `obsolete`),
`asked_class` what the asking model claimed, `rule` which router rule decided,
`kind` what it asks for (`decision`, `consent`, `credential`, `capability`,
or a plan's `approval`, whose id is the `held_by` of the items it holds).
`status` moves once from waiting (`open`, `recorded` for a question kept for
a later message or held back while a plan B runs, `researching`) to settled
(`answered`, `defaulted`, `delegated`, `obsolete`); a settle on a settled
question is refused, so an answer is given once. `answered_by` is
`user:<principal>`, `default`, `policy:<grant id>` or `research:<item>`;
`decision` is the delegated-decision record (chosen, alternatives, rationale,
why it fell inside authority, how to revisit it); `delivered_via` names the
channel an open question was sent on. Rows are never deleted: the settled
record is what the evaluation of section 10 reads for avoidable escalations
(Phase 6: a surfaced question whose answer equals `default_answer`, is a candidate).
Unreadable values parse to the conservative case: an unknown class reads as
`blocking_now`, an unknown status as `open`.

`answer_submission` is an additive nullable receipt on this existing question,
not another work queue. It records a submission UUID, normalized words, the
server-derived actor and submission time, and `pending`, `applied` or `rejected`
with completion time/error. Legacy rows remain NULL. Saving a pending receipt
changes no question status, answer, permission, budget or work status. Exact
identity/payload retries return the original receipt, conflicting reuse and a
different pending answer are refused. The controller commits the actual answer,
graph effects and `applied` receipt in one `work_apply` transaction. A refused
application retains a `rejected` receipt plus a question event with the submitted
words; retrying that still-open question creates a new identity. Pending receipts
are recovered from the question after restart and processed by submission time.

`judgment_policies` keeps standing judgment in the user's words (`text`),
what it compiled to (`checks`, the controller's inspectable checklist), the
same grant in the projects crate's `JudgmentPolicy` shape (`policy`:
statement, delegated scopes, reserved decisions), and the sentences that
compiled to nothing (`unrecognised`), which are reported back rather than
guessed at. A revoked grant keeps its row with `revoked_at` set. A checklist
that no longer parses reads as empty, so an unreadable grant delegates no
authority.

Unenforced on purpose: `questions.item`, `root` and `research_item` name work
items that may since have been archived, and the question outlives them.

Unenforced on purpose, and the DDL says so:

- `work_item_deps.depends_on`: a `supersedes` or `discovered_from` edge may
  outlive its target's live row, while aging never archives an item that an
  open item orders after.
- `work_items.parent`: a closed parent and its closed children are archived in
  whatever order the control crate picks, so the link cannot be a constraint.
- `work_items.status_origin`, `plan_id`, `held_by`, `origin_conversation_id`:
  provenance, not ownership.
- `work_item_events.item`, `work_item_evidence.item`,
  `work_lease_history.item` and `work_spend.item`: the history must outlive
  compaction, so none cascades from `work_items`.
- `work_outbox.parent` and `origin`, `work_plans.root` and `filed_by`,
  `work_item_archive.parent`: records about items that may since have been
  archived.
- `leases.worker` and the `worker` columns and actors that name a worker:
  a removed worker's history keeps its name.

### Evaluation, proposals and the review surface (control layer, Phase 6)

```
work_item_facets(item PK, capability, subject, review_tier)
   INDEX idx_work_item_facets_subject (subject) WHERE subject IS NOT NULL
proposals(item PK, subject, criterion, metric, body JSON, filed_by, created_at,
          review, decided_by, decided_at, code_item, baseline,
          outcome, observed, outcome_at)
   INDEX idx_proposals_subject (subject, review)
   INDEX idx_proposals_created (created_at)
proposal_evidence(proposal, source, ref, PK(proposal, source, ref))
expectation_metrics(id AUTOINC, pass, name, value, sample, data JSON,
                    computed_at)
   INDEX idx_expectation_metrics_pass (pass)
   INDEX idx_expectation_metrics_name (name, computed_at)
work_projections(item, surface, external_id, url, digest, projected_at,
                 last_comment, PK(item, surface))
```

Code in `rustykrab-store/src/proposals.rs`; plan sections 1.1, 10, 11 and 13.
`work_item_facets` is what the review surface needs beside a work item's row:
a `capability` item's mode (only a build is projected) and a `proposal`'s
subject and review tier. It is written by `WorkOp::Facets` in the
`work_apply` that inserts the item, rather than as columns on `work_items`,
because those two fields apply to two kinds out of six. `proposals` is
section 13's "a kind of work item plus a join": the proposal itself is a
`work_items` row of kind `proposal`; this row is dreaming's record of why it
filed it (the section 10 body), the decision taken on the review surface, and
what probation found, with `proposal_evidence` as the join to the
`outcome_records`, `dream_reports`, work items and events it cites.
`expectation_metrics` keeps every pass's section 1.1 metrics, the newest pass
being what `GET /api/work/metrics` serves and what the next pass compares
against. `work_projections` maps an item to its issue with a digest of the
fields last written, so hand edits are detected and overwritten.

Unenforced on purpose, as the work tables are: every item id here is a record
about an item that may since have been archived, and `proposal_evidence.ref`
names rows in several tables (and, for a memory, another database).

## `memory.db`

```
memories(id PK, agent_id, content, content_hash,
         scope CHECK IN (session|user|agent|global), session_id, user_id,
         lifecycle_stage CHECK IN (working|episodic|semantic|archival|tombstone),
         importance, importance_source, decay_rate, confidence,
         access_count, last_accessed_at, last_relevant_at, created_at,
         parent_memory_ids JSON, consolidation_generation, proof_count,
         occurred_start, occurred_end,
         is_valid, invalidated_by, invalidated_at, tags JSON, metadata JSON)
chunks(id PK, memory_id REFERENCES memories(id), chunk_index, content,
       embedding BLOB, embedding_model_version, created_at)
extracted_facts(id PK, source_memory_id REFERENCES memories(id), fact_type,
                subject, predicate, object, confidence, valid_from, valid_to,
                extraction_method, created_at)
memory_links(source_id, target_id, link_type, weight, created_at,
             PK(source_id, target_id, link_type))
memories_fts USING fts5(memory_id UNINDEXED, agent_id UNINDEXED, content)
```

**Assessment: well normalised, with two structural caveats.**

The decomposition is right: a memory, its embedded chunks, the triples
extracted from it, and the graph edges between memories are four genuinely
different things. `memory_links` as `(source, target, type)` with a weight is a
textbook edge table. The six partial indexes on `memories` all have
`WHERE is_valid = 1`, matching the soft-delete access pattern. `CHECK`
constraints on `scope` and `lifecycle_stage` are enforced in the database.

Caveat 1 — **`memory_links` has no foreign keys** while `chunks` and
`extracted_facts` do. Nothing stops an edge naming a deleted memory. Since
deletion is soft (`is_valid = 0`) the practical exposure is small, but the
asymmetry looks accidental rather than reasoned.

Caveat 2 — **semantic search is a full linear scan.**
`get_all_chunk_embeddings` (storage.rs:1290) pulls every non-null embedding for
the agent into process memory via a proper join, then cosine-scores in Rust.
It is cached per agent and invalidated on write, and the join and filter are
correct, but there is no ANN index. This is the right trade at a few thousand
memories and the wrong one at a few hundred thousand; the design should say
which regime it targets.

Caveat 3 — **`session_id` means two different things.**
The gateway's auto-persist path writes turns with `session_id = conversation.id`
(orchestrate.rs:229). The `memory_save` tool writes with
`HybridMemoryBackend::session_id`, which the CLI sets to a fresh UUID at process
boot (main.rs:725). The read path — `MemoryAdapter::search` — parses the
argument as a *conversation* id. So facts the agent explicitly saves land with a
session id that no session-scoped search will ever match, and the shutdown
`finalize_session(agent_id, session_id)` promotes the boot session rather than
any conversation. One column, two meanings.

## Join analysis: enforced, and deliberately not

`store.db` declares eighteen foreign keys, up from one. The ones that are
ownership cascade; the ones that record provenance are unenforced *on
purpose*, and the DDL now says which is which.

| Relationship | Enforced? | Note |
|---|---|---|
| `messages.conversation_id` | **CASCADE** | |
| `recall_archive.conversation_id` | **CASCADE** | |
| `channel_bindings.conv_id` | **CASCADE** | closed the live bug above |
| `channel_inbound.conversation_id` | **CASCADE** | nullable until admission is assigned; preserves conversation deletion semantics |
| `job_runs.job_id` | **CASCADE** | `delete_job` used to orphan run history forever |
| `outcome_attributions.record_id` | **CASCADE** | was the only FK before |
| `project_revisions.project_id` | **CASCADE** | project owns immutable revision history |
| `work_item_deps.item` | **CASCADE** | an edge belongs to the item that holds it |
| `leases.item` | **CASCADE** | a lease means nothing without its live item |
| `(projects.id, current_revision)` | **Yes, composite** | current revision must belong to the project |
| `(project_revisions.project_id, parent_revision)` | **Yes, composite** | parent must belong to the same project |
| `(plan_nodes/plan_edges.project_id, revision_id)` | **CASCADE, composite** | revision owns materialized rows and must belong to the same project |
| `plan_edges.(revision_id, from_node/to_node)` | **CASCADE, composite** | endpoints must exist in the same revision |
| `chunks.memory_id`, `extracted_facts.source_memory_id` | **Yes** | in `memory.db` |
| `scheduled_jobs.conversation_id` | No, deliberate | a cron job keeps its own delivery channel and should keep firing |
| `credential_requests.conversation_id` | No, deliberate | audit-relevant after the conversation is gone |
| `payment_requests.conversation_id` | No, deliberate | what the agent paid for stays answerable after the conversation is gone |
| `delegated_tasks.conversation_id` | No, deliberate | the row records where work came from |
| `outcome_records.conversation_id` | No, deliberate | evidence outlives the conversation |
| `work_item_deps.depends_on` | No, deliberate | a history edge outlives its target's live row |
| `work_items.parent` | No, deliberate | a closed subtree is archived in any order |
| `work_items.status_origin`, `plan_id`, `held_by`, `origin_conversation_id` | No, deliberate | provenance |
| `work_item_events.item`, `work_item_evidence.item` | No, deliberate | history outlives compaction |
| `work_outbox`, `work_plans`, `work_item_archive` item ids | No, deliberate | records about items that may be archived |
| `questions.item`, `root`, `research_item` | No, deliberate | a question's record outlives the items it names |
| `scheduled_jobs.work_item_id`, `delegated_tasks.work_item_id` | No, deliberate | the item may be archived; the row keeps working |
| `work_item_facets.item`, `proposals.item`, `proposals.code_item`, `work_projections.item` | No, deliberate | records about items that may be archived |
| `proposal_evidence.ref` | No, deliberate | names rows in several tables, and a memory in another database |
| `outcome_attributions.target_id` (memory) | **Impossible** | other database |
| `memory_links.source_id/target_id` | No | asymmetric with `chunks`; looks accidental |

`PRAGMA foreign_keys = ON` now earns its keep. Cleanup moved out of the HTTP
handler: `delete_conversation` no longer has to know what a conversation
owns, and its remaining work is the recall cache and todo list — process
state the database cannot reach, which is genuinely the handler's job.

Existing databases adopt the constraints through the rebuild SQLite requires
(`adopt_foreign_key`): create the new shape, copy the rows that satisfy it,
drop, rename, restore indexes — guarded on `PRAGMA foreign_key_list` so it
runs once, with foreign keys off for the duration so the drop does not
cascade into the copy, and `PRAGMA foreign_key_check` before the commit.

**Remaining:** `memory_links` still has no foreign keys while its sibling
tables do. Soft deletion limits the exposure, but the asymmetry is unexplained.

## Should the two databases be one?

Yes, on the current evidence. The split buys independent file lifecycle (you
can delete `memory.db` without touching credentials) and independent
connection contention. It costs:

- no referential integrity for memory attributions,
- no ability to answer "which memories were in play for the conversations that
  failed last week" in one query — the join has to be done in Rust,
- two migration mechanisms, two `run_migrations`, two conventions.

SQLite `ATTACH` would restore cross-database joins without merging the files,
which is the cheap middle path if the file separation is genuinely wanted.

## SQLite engine

The store, memory and E2E crates use bundled SQLite from `libsqlite3-sys`
0.39.1 through `rusqlite` 0.41. This upgrades the engine for
[RUSTSEC-2026-0459](https://rustsec.org/advisories/RUSTSEC-2026-0459.html)
and sets the workspace's declared Rust minimum to 1.89. The bindings retain
checked conversions for unsigned counters and the existing statement cache.
The existing database schemas and migration entry points apply to the upgraded
engine.

## Concurrency

Every `store.db` access goes through
`with_conn(&Arc<Mutex<rusqlite::Connection>>, f)` — **one connection behind one
std mutex**, so all reads and writes across every repository handle and the
`work_*` methods serialise.
WAL mode is enabled; two read-only connections claim its concurrent-reader
benefit: `Store::outcomes_reader` for the dream analysis pass, and
`Store::observer`, shared by every observation read (the work monitor
snapshot, the overseer's recovery check, dreaming's reads, `/api/monitor`).
Before the observer, a monitor snapshot read and parsed every displayed item's
latest recorded project context (tens of MB of JSON) inside one transaction on
the shared connection, every 15 seconds from the overseer, and the controller's
ticks, lease heartbeats and cancels queued behind it. There is still exactly
one writer: a second writing connection would make the shared connection's
deferred read-then-write transactions fail with `SQLITE_BUSY` whenever it
committed between their read and their write (see the store's
`ARCHITECTURE.md`).

`work_item_evidence.ref` holds recorded project contexts of up to hundreds of
KB, and `verified_by` and `hash` are stored after it, so any query that reads
either from the table walks the row's overflow pages.
`idx_work_item_evidence_item_verified` answers the monitor's per-item counts
from the index alone. Since this change a lease records the complete project
context only on an item's first lease per project revision (per controller
process); repeats record the execution slice (`ProjectContext::execution_slice`,
bounded by the 128 KB prompt limit). Existing rows are untouched.

**Resolved since the first pass.** Every lock on the connection now recovers
from poisoning rather than propagating the panic. That took two passes:
`with_conn` first, on the reasoning that all access funnels through it, and
then the eight sites that bypass it — `SecretStore` locks directly inside its
own `run_blocking` closures, and `RecallArchiveStore` locks directly because
`RecallPersistence` is a synchronous trait. Test fixtures deliberately keep
`.unwrap()`: a test that tolerates a poisoned lock is worth less than one
that fails on it.

## Smaller notes

- The hand-written DDL remaining in test fixtures is now the deliberate kind:
  `jobs.rs`, `conversation.rs` and `channel_binding.rs` simulate *legacy*
  schemas to exercise the migration path, which is the right technique.
- No schema version table. The guarded-ALTER approach is idempotent and works,
  but "what shape is this database" is only answerable by reading 250 lines of
  Rust and mentally replaying every guard.

## Monitoring reads

The monitoring suite introduces no persistence. `work_items/monitor.rs`
takes one read transaction across existing work rows, leases, lease history,
events, evidence, finalized spend, archive counts, questions and the outbox.
The latest event row id is captured with the work snapshot so a consumer can
resume the existing event stream without missing a later event. Counts and
per-worker active assignments cover all rows even when the displayed item
limit is reached. Outbox delay is measured from `not_before` when present,
rather than penalizing intentionally scheduled delivery.

## Project handoff receipts (2026-10-02)

No table is added. `work_item_evidence.kind = 'project_context'` stores the exact
provider-neutral project/work/question snapshot supplied at lease time, with the
revision id in `hash` and `verified_by = 'controller'` establishing its source.
Its planning facts retain their own provenance; that marker does not verify a
worker's summary. `workspace` records pin the corresponding verified code base.
`work_lease_acquire_recorded` commits these and the run pointer with the lease.
Receipts, questions and verified evidence outlive archive compaction. A new run
joins those records to immutable project revisions and live/archive statuses;
only done work's git-verified commits become continuation candidates.

Cleanly merged continuation candidates are retained as namespaced Git refs,
not new work rows or a claim that the combined code passed checks. The existing
workspace receipt pins that integration base. Revalidation settles a repaired
controller handoff question as obsolete (no answer or delegated decision) and
queues its work in the same work transaction; other open decisions remain held.

Unfinished-attempt records point to controller-owned run/workspace evidence and
classified errors, not model-written workspace artifacts. Monitor, verifier and
reattachment reads likewise select the controller's pinned workspace records.
These pointers permit inspection and never establish completed code or effects.

## Project dreaming reviews

`dream_project_reviews(id, project, stage, version, created_at, data)` keeps
versioned ProjectReview receipts. Immutable input and mutable progress live
in typed JSON; project/creation/stage/version support scheduling and CAS.
An index orders creation and a partial unique expression index allows only
one nonterminal cycle. Work/proposal pointers deliberately have no FK so
archival preserves auditability. Published proposals use the existing
proposals/proposal_evidence/expectation_metrics and probation tables.

WebChat work notices reuse `work_outbox`: a bounded read joins each live parent
work item's `origin_conversation_id`, includes due consumed rows, and keeps the
model transcript separate. No table or column is added. The history window is
100 notices for live work; archived work remains on its archive receipt surface.

## Browser identity follow-up

Automatic browser access through explicitly allowed Tailscale Serve owners uses
Principal::Tailnet and existing string actor/author audit fields. It adds no
session, token, cookie, table or migration. Device pairing rows and revocation
remain the bearer-client fallback. View disconnect clears browser access only.

## Instance consolidation receipts

`store.db.instance_imports`: `source TEXT PRIMARY KEY`, `fingerprint TEXT`,
`report TEXT`, `imported_at TEXT`, all required. One receipt guards a whole
source merge and records disabled schedule intent, inserted/reused counts,
integer-ID offsets, retired notices and re-encrypted payload counts.

`work_outbox.retired_at` is nullable and separate from `delivered_at`. Historical
imported notices remain inspectable but are excluded from pending delivery,
coalescing and backlog metrics. Retirement does not attest a delivery.

`memory.db.memory_imports`: `source TEXT PRIMARY KEY`, `fingerprint TEXT`,
`report TEXT`, all required. It records the destination agent and per-table
counts. Imported memories retain IDs and lifecycle/validity, with source and
original agent in metadata. Both ledgers reject changed replays. Runtime worker
registrations, routing defaults, live leases and pairing codes are not merged.

## Scheduled delivery observations and saved notes

`work_item_evidence` kinds `scheduled_delivery_attempt` and `scheduled_delivery`
retain content-free channel/chat/topic and acknowledgement status; successful
Telegram sends include message IDs. They are separate from `job_runs.status`,
which describes execution. An attempt without final evidence has an uncertain
outcome. Neither is a durable retry queue. Optional dated briefing Markdown
files live in an operator-selected private vault with SHA-256 read receipts;
no SQLite schema change accompanies this filesystem store.

### Execution-scope context receipts

The existing project_context evidence JSON gains a default-empty execution_items
list naming the current item, ancestors and dependency inputs. Older receipts
deserialize unchanged. Full work history and the exact immutable planning
snapshot remain in the receipt; worker prompts project only those selected work
records plus pinned-base sources and related questions. No table, index or
migration is added. Standalone multi-draft post-tasks use an ordinary parent work
row and the existing dependency/input relations, inserted as one validated batch.


## Work discussion and repeated decisions (base 54f82f3)

Comments are work_item_events rows with kind=comment, host actor, timestamp and text in reason. They are append-only and change no status. No separate comments table exists. questions.superseded_by is an optional enforced foreign key to a canonical question; it is added idempotently to legacy schemas. Consolidation marks a repetition obsolete, preserves its words/history, and supplies no answer. A duplicate ID resolves to its canonical decision; on_answer references to that ID become satisfied only after the canonical question receives an answer. Scope/choices/default/class differences prevent consolidation.

Nonempty discussion is frozen as controller-authored work_discussion input evidence on the lease; reattachment restores that snapshot rather than injecting comments added during the run. This attests the input record, not the truth of an agent’s claims. Reconciled worker summaries append bounded, explicitly labeled agent-report comments with the actual worker actor, including native Claude/Codex reports.


## Reviewed work examples (base 1784ce3)

judgment_policies scope work_template records a typed WorkTemplate checklist,
explicit once/automatic choice, daily limit, authenticated grantor, note and
revocation time. WorkOp::Judgment inserts it atomically with the work decision.
Once rows are examples only; revoked rows remain in the exported dataset.
Unsupported older freeform scopes no longer apply globally. The schema is
unchanged; work_item_events review actors name automatic permissions and supply
the per-24-hour start counter. No training or fuzzy authorization is performed.

## Generic task compatibility

Ordinary tasks use kind=task in the existing text column. Historical category
and backend pin values remain readable but do not constrain dispatch. Draft
transport ignores retired selectors; reviewed-template matching ignores them
while retaining exact scope, objectives and recovery policy. Retired execution
estimates are normalized before matching. Recovery of legacy
worker-unavailable rows uses existing transitions and question settlements;
audit rows are retained. No schema migration is needed.

## Exact file grants in worker configuration

The scheduling repair against 5bc3309 adds the default-empty `writable_files`
array to WorkerSpec, serialized inside `workers.config`. Empty grants omit the
field, so historical configurations remain valid. Each grant names one exact
output file; derived capabilities advertise `file:<absolute path>`. No table,
index, foreign key or second lease ledger is introduced. Worktree-isolation
state is transient on live runs and recovered conservatively after restart.

The separate default-empty `readable_files` worker option grants exact read-only
inputs (`worker add --readable-files PATH[,PATH...]`). Reads may use those inputs;
write/edit calls still require a requested exact output grant or the run's own
repository worktree. Input grants do not advertise writable resources and remain
out of native shell arguments. The native host path preserves both grant arrays
from its stored spec.


## Shared Git recovery records (2026-10-28)

No schema or table is added. A controller-authored `work_item_evidence` row of
kind `merge_recovery` on the originating item stores the shared repair id,
project id, repository, observed parents, conflicting paths and Git diagnostic.
`verified_by=controller` distinguishes this dispatch/verifier input from model
artifacts; reports cannot write this kind. Existing `internal` work rows own
repair budgets, leases, events and verified commit evidence. `waits_for` edges
let original goals wait without inheriting cancellation of a failed repair.
Reusing a repair retains the original conflict receipt. A controller transition
to Queued naming the repair is written with each additional wait edge. The
handoff recheck uses that event with the original receipt to identify later
derived edges, preserving unproven edges and owner direction.
Evidence outlives live-row compaction, retaining deduplication and verified
continuation history. Allocation retires only synthetic technical questions;
independent owner decisions and pending answer receipts keep their semantics.

## Surfaced loop history on explicit resume (2026-11-01)

No schema change: `work_item_events` already records the lease's worker and the
subsequent Surface rung's typed loop error. Controller history reconstructs that
worker as excluded and derives an upgrade floor from the current registry. An
owner/delegated answer resuming an exhausted technical Surface stop starts a
new finite recovery cycle, derived from the authorized question-answer
transition. Prior rung records, routing failures and cumulative usage remain.
Workers, defaults and controller retries cannot create cycles; policy stops
remain stops. Independent approval holds retain their prior semantics.

Retained controller merge dependencies are revalidated through existing event,
project, evidence and edge records. Successful preparation without a derived
WaitsFor edge permits its removal through WorkOp::RemoveEdge, with a Repoint
event recording the checked base and reason. The old merge evidence and all
execution history remain. An orphaned unheld repair can be cancelled; normal
question sweeping retires its now-obsolete technical question. No answer or
completion evidence is invented.

## Local context continuity (2026-11-03)

No schema is added. Existing message JSON may contain ordinary assistant text
immediately before its call message. Existing recall_archive rows retain frozen
project context and complete oversized observations; active ToolResult.output
JSON carries a preview, original byte count and recall byte range. Call IDs
remain. Raw session logs retain unprojected observations. The conversation
parent is saved before archive insertion; durability uses existing best-effort
RecallPersistence, not a second evidence ledger.
