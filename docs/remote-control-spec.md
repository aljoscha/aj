# Remote control protocol

This document is the authoritative contract for the wire protocol, the
session host, the gateway, and the connected client. A change that
alters behaviour it describes updates the relevant section in the same
change. Implementation detail belongs to module documentation.

## 1. Overview

A **session host** serves all projects in one AJ store
over a control port. A **gateway** aggregates many hosts behind one
address and serves the same session-facing API. A **client** is the aj
TUI attached over the network instead of in-process, with a sidebar over
every reachable session. The wire carries a session's committed entries
by position, and events for what is in flight. A client derives what it
shows from the entries and folds the events on top, the same way whether
it is the host's own terminal or another machine.

**The local TUI and remote clients are peers.** Both attach to a session
host through the same interface, both submit through the same command
path, and conflicts resolve through the agent's queueing semantics (busy
agent, inputs, steering). There is no owner of a session beyond the host
itself.

## 2. Non-goals

- Transport encryption. aj never terminates TLS. The control port is
  protected by bind discipline and a connection identity gate (section
  5.11), not by credentials in the protocol.
- Per-connection human re-authentication. The posture is device-level
  trust, as with key-based SSH. Whoever wants check-mode semantics binds
  the host to loopback and tunnels the port through Tailscale SSH with
  `action: check`.
- Tool approvals or any client-to-agent mid-turn decision channel.
  Runtime status reports activity and turn outcomes, not approval requests.
- A web UI. HTTP plus SSE leaves that door open, nothing here builds
  toward it.
- Provisioning hosts or VMs. A gateway enrolls hosts that exist.

## 3. Roles and topology

- **Host**: `aj serve` (headless) or `aj --listen[=<addr>]`
  (interactive TUI plus embedded server). The address comes from
  `--listen` or `AJ_LISTEN` and defaults to `127.0.0.1:6161`. A host
  serves all projects in its store. Its startup directory is the default
  for new sessions. It persists a random `host_id` in `host-id` beside
  the session database. The id names the
  store, not the process, which is what makes `<host_id>:<session_id>`
  globally unique (section 5.2).
- **Gateway**: `aj gateway [--config <file>]`, listening on the same
  `--listen` / `AJ_LISTEN` address. Serves the same session-facing API
  as a host, proxying to the hosts behind it, and adds host enrollment
  endpoints (section 6.1). Clients distinguish the two only by `hello`.
- **Client**: `aj connect <url>`. The normal TUI, rendering from frames
  received over the wire and submitting via commands.

A gateway depends only on the session-facing API, so nothing precludes a
gateway fronting another gateway.

## 4. The session host

The host opens and writes sessions in one SQLite database. Only explicit
migration or import adds a JSONL file to the store. A connected client
can read and control sessions in every project in the store. The project
filter is not an access boundary. A user thread runs in its recorded
directory. A legacy thread without one must first open in its own project. See
[session storage](session-storage.md) for import rules, commit strength
and what an open settles.

The host's own terminal and the network server use the same attachment
interface and the same commands.

- **Lifecycle.** Thread runtimes open on demand, by an attach or a command.
  Once the host begins settling a thread, it finishes the open. Cancelling an open drops
  that client's interest but does not interrupt construction. Another open
  waits for the same runtime. Opening or retiring a thread reserves only
  that thread. The live directory shows installed runtimes without
  waiting for other opens. Only a supervised runtime watches recovered tasks.
  A stored thread with no turn, running task, active goal, pending input or
  undelivered notification, and no attached client, is released after an idle
  grace period. The original thread follows the same rule as every fork. Release
  ends only that runtime's epoch. Siblings keep their runtimes and epochs.
  The next attach or command rebuilds the released thread from storage with
  a fresh epoch and a block that starts afresh. Only stored state survives.
  Each runtime holds its own writer lock through cleanup. Opening or retiring
  one thread does not block a sibling. An opening attachment counts as use
  while its target is resolved.
  Attachment is the retention signal (section 8.2). An unsaved original-session
  draft cannot be reconstructed from storage and stays live for the host's
  lifetime. Shutdown drains commands already queued on every thread, then
  closes each thread’s writer before stopping its work.
- **Single-writer safety.** Opening a user thread takes an advisory lock (a
  file in the owning project’s `locks/` directory) before
  recovery or execution. Reading stored history needs no writer lock. A second process that hits the lock refuses to open that
  thread: HTTP 409 `locked`, or the `error` frame of section 5.5 on an
  attach. The lock file records its holder (pid and host id) and the
  refusal names it.
- **Positions.** The journal assigns an entry its epoch-local position
  (`seq`) after commit. This is not the SQLite sequence. Per thread address, the `entries` frames of commits reach any given
  stream in strictly increasing position order, and never at or below the
  position its attach block was read at (section 5.5).
- **Commands.** Section 5.6. A settings change is applied by the host,
  recorded as a settings entry, and followed by a refreshed `state` frame. A
  client derives a settings entry's notice from the entry. The host
  announces nothing beside it. A change that stored no entry, one made on
  a draft or one the session does not record, is confirmed in the
  command's answer to the client that issued it (section 5.6).
- **Threads.** A user thread is addressed by its session and thread
  UUID. Each running thread has its own agent, settings, goal, task registry and
  evaluator, permanently bound to that thread. A user thread and its sub-agents share a
  writer and ordered commit stream. Siblings can run on separate hosts.
  Each thread allocates sub-agent numbers above those it inherited.
- **Navigation and forks.** Selecting an existing thread changes only the
  client's view. It never reseeds an agent, stops a task, changes another
  client's selection or replaces a thread's epoch. Fork preparation is local
  to the client. Its first prompt or goal creates the new thread with
  that action in one transaction. Forking at a thread's tip still creates a
  distinct thread. Forking uses the store without taking the source lock.
  A fork inherits history and recorded thread state, not
  executable child work, queued input, notifications or live Code Mode cells.
  Those remain with their original owners. A control request for an inherited
  child is refused with 409 `conflict`.
- **Queue updates.** The host publishes a `QueueUpdate` on every change of
  an input a client can see: an input left waiting behind a running turn,
  a withdrawal, a delivery. A prompt to an idle agent is never an input:
  its turn stores it as a message
  ([queued messages](message-queue-spec.md), section 2).
- **Shutdown** (SIGTERM, or the interactive host quitting) leaves each
  thread as a host that died at that moment leaves it. A command the
  thread is in the middle of ends first. Then the thread is closed for
  writing, its turns are stopped where they stand, background agent runs
  and Code Mode cells end, and client streams are closed. Nothing is
  written after the close: no aborted message, no cancelled tool result,
  no end of a turn. A client sees its stream end, as when the host is
  lost. The host waits for none of the work it stops: the thread's lock
  is released once the thread is closed, the task tree is cancelled and
  the task drivers are dropped. A foreground `bash` command is signalled
  and may outlive the lock by the 2 seconds before `SIGKILL`. Background
  `bash` tasks keep running, and the next open of the
  thread settles what was left and takes them up
  ([background tasks](background-tasks-spec.md), section 5). An idle
  release and a storage failure stop a thread the same way. The process
  gives teardown one 30-second grace, then exits nonzero with a
  diagnostic if cleanup is unfinished. Another stop signal during
  teardown exits immediately. Every write is committed before it is
  acknowledged, so no exit loses an acknowledged write. The gateway uses
  the same process exit policy.
- **Persistence failure.** A failed write of an entry ends the user thread in
  this host: nothing more is written to it. A write that only found the
  database busy is not such a failure
  ([session storage](session-storage.md), "Commit strength"). The host
  publishes one `error` frame with code `persistence_failed` on every
  stream attached to that thread, detaches the thread from those
  streams, and releases it. The streams stay open. A later attach or
  command opens the thread again from the store, with every commit that
  landed. The message tells the user to reopen the thread and that the
  interrupted action may need to be retried. A failed write that would
  have created the session is not such a failure either: it refuses the
  action it was for, the store holds nothing, and the session is still
  there to prompt. A turn
  failure that is not a failed write stays scoped to the turn. A failed
  write of a turn's end ends the thread runtime the same way, after the busy
  wait: the stored turn state is what says whether a sub-agent is busy,
  so a host that went on would hold an agent busy that no turn ends. The
  next open settles the turn as it settles one a dead host left.
- **Compaction.** [Compaction](compaction-spec.md) describes when the host
  compacts. `state.working` stays true through a compaction inside a turn.
  A failed compaction leaves the main agent stopped (see "Waiting for
  the user" below).
- **Waiting for the user.** An agent whose turn the user cancelled is
  stopped, and so is the main agent after a failed compaction and a
  sub-agent whose run ended failed. An agent whose turn a host that ended
  cut short is interrupted. Either waits for the user: inputs and task
  notifications for it are stored as always, and the host starts no turn
  for it by itself, not for a task that ends, an input that waits or a
  goal. A prompt, a steer that starts a turn, `continue` and resuming the
  goal end the wait, and the turn that starts takes what waited. Thread
  `continue` resumes interrupted agents on the addressed thread, not finished
  or explicitly stopped children. It still explicitly resumes a cancelled
  main-agent turn. An input
  sent after a cancel, while the cancelled turn is still ending, starts a
  turn once it has ended. The wait is stored with the thread
  ([session storage](session-storage.md), "Turn state"). A stopped agent
  is idle in `state`. An interrupted main agent is `turn_interrupted`.

## 5. Wire protocol

### 5.1 Transport

HTTP. Commands are JSON POSTs, reads are GETs, effects arrive on an SSE
stream as one `data: <json>` frame per line. No WebSockets, no JSON-RPC,
no correlation ids. All routes live under `/v1/`. Unknown query
parameters are ignored.

`GET /v1/hello` is the reachability and identity probe: `{protocol,
app_version, host_id, working_directory?, name?}`. A gateway omits
`working_directory` and `name`, which is how a client tells the two
roles apart. `app_version` is display text giving the Cargo version and
Git's `HEAD` at build time, as in `0.1.0 (8cff8cc1abcd)`. It does not
report uncommitted changes. Clients show it and never parse or compare it.
Compatibility is `protocol`'s job.

A host's `name` is display metadata, never an address, and may collide.
The host states it at startup (`--name` or `AJ_NAME`, else its working
directory abbreviated to `~` under home), and there is no rename over
the wire. A name is one trimmed line of at most 80 bytes with no control
characters, which a reader enforces itself. Absent means the reader
falls back to the id.

SSE streams send a `heartbeat` frame after 30 seconds of idleness, and
clients treat 60 seconds of silence as a dead stream. A host sends no
heartbeat on a stream while an attach block it owes that stream is
incomplete (section 5.5). Error responses
carry `{code, message}` (section 5.6 for the envelope rules):

| Status | Code | Meaning |
|---|---|---|
| 400 | `invalid_request` | Malformed request: bad JSON, unknown field, bad cursor, a body naming two settings axes, an empty prompt, an attachment named twice in one attach. |
| 403 | `forbidden` | The identity gate refused the peer (section 5.11). The message never says why. |
| 404 | `unknown_session`, `unknown_thread`, `unknown_task`, `unknown_entry` | The named thing does not exist. A syntactically invalid session id is `unknown_session`. |
| 404 | `unknown_endpoint` | No such route on this peer. A client reads it as the peer lacking the feature (section 5.10). |
| 409 | `conflict` | Well formed but refused by session state: a turn running, tasks live, a turn stored as working that no turn or task owns. |
| 409 | `locked` | A rival writer holds the thread's lock (section 4). |
| 409 | `unsupported` | Well formed and unconflicting, but this host cannot serve it: a model it has no credentials for, a settings change for an agent that is not live. |
| 500 | `internal` | Host or gateway failure. |
| 503 | `host_unreachable` | Gateway only, on a proxied command, read or create: the owning host's control connection is down or the host did not answer in time. On the event stream the same code is a per-session `error` frame instead (section 5.3). |

A gateway adds its enrollment codes (section 6.1).

### 5.2 Sessions and addressing

A stored user thread has an explicit `{session, thread}` address. The thread
ID is a stable UUIDv7. Use the full lowercase, hyphenated UUID string in
JSON, paths and queries, including for sub-agent threads in history.
Thread names and abbreviated IDs are not wire addresses. Neither creation
order nor entry order is inferred from UUIDs.

The CLI resolves a full UUID or a unique suffix of at least eight hex
digits against the session directory before opening a thread. A gateway
can expose copies of the same thread on different hosts. In that case
qualify the address with `host_id:`. An exact session ID still opens its
first surviving user thread.

Thread-scoped frames carry `thread` beside `session`, and their epoch belongs
to that thread runtime. A reset or error without a thread is session-wide. Initial
session drafts have no stored thread ID yet. Their first durable commit
supplies that ID on frames with the same runtime epoch. An unbound client
accepts it only for its existing session and epoch, then never changes it.
No reset or backfill is needed, so the live turn keeps its completion signal. A draft address must not be
interpreted as a mutable selection among stored threads.

Directory session rows list user threads in creation order, with each thread's ID, parent
fork point, tag, archive marker, live/working state, interrupted state, last
position and activity time. Sibling activity does not mark a quiet thread as unseen. The gateway
namespaces the session component and preserves thread IDs and metadata.

A live thread may include `last_turn: {outcome, finished_at}`. This is the main agent's
`turn_outcome` (section 4) and its finish time on the host's clock. It is
absent during a new main-agent turn and is not stored. A client can distinguish
consecutive results even when a whole turn falls between directory updates.
The first list on connection is a baseline, not a completion event. The list
reports only the latest result, not a stream of every completion.

A session is addressed by an opaque string id. On a host this is the
store's session id (UUIDv7 for new sessions). A gateway namespaces
ids as `<host_id>:<session_id>` and treats them as opaque in its own
API. Clients may show the creation time encoded in a UUIDv7 or legacy
timestamp ID but use the full address for requests.

Opaque to clients does not mean unvalidated at the server. A host turns
session ids into store filenames and a gateway turns them into upstream
URLs, so a wire-supplied id is validated syntactically at the boundary
(the store's id grammar: non-empty, length-capped, ASCII alphanumerics
plus `-` and `_`) and rejected with 404 `unknown_session` before it
reaches any path or URL construction or store lookup, on both roles.

### 5.3 Frames

`GET /v1/events` opens the SSE stream. Each frame is one JSON object,
internally tagged with `kind`:

- `entries`: `{kind, session, thread?, epoch, start?, threads, entries}`.
  Committed entries of the session, by position. `entries` is
  `[{seq, thread, entry}]` in position order: `entry` is the entry as
  the store holds it (its id, kind, payload and timestamp), `seq` its
  epoch-local position and `thread` the id of the thread it is filed in. The
  protocol does not define what is in `entry`: the session format does
  ([session storage](session-storage.md)), and a client reads the
  entry with it. A gateway forwards an entry as it came, without
  reading it. A client that is sent an entry it cannot read cannot show
  the session (section 5.5, "A block a client cannot use"). An `env_change` entry carries its values: a client is trusted with
  them. `threads`
  is `[{id, sub_agent?, parent?}]`: every thread the entries name and
  the ones those continue from, each after the one it continues from.
  `sub_agent` is the number of the sub-agent whose run the thread is,
  absent for the main agent's. `parent` is `[thread, seq]`, the entry
  the thread continues from, absent for the session's first thread. A
  fork and a sub-agent's run are announced this way, with their first
  entry.
  `start` is `{from, usage, sub_usage?, shown_from}`, present on the first frame of
  an attach block that starts afresh (section 5.5).
- `event`: `{kind, session, thread?, epoch, event}` where `event` is a
  serialized `AgentEvent`, except that a `message_update` omits the
  in-process event's `message`: it repeats `event.partial`, so the
  receiver rebuilds it as that partial wrapped as an assistant message.
  An event frame carries what is in flight: stream deltas, tool
  progress, the start and end of a turn, retries, task starts and ends,
  notices. Nothing is rebuilt from one. The event types are `agent_start`, `agent_end`,
  `message_start`, `message_update`,
  `tool_execution_start`, `tool_execution_update`,
  `tool_execution_end`, `task_start`,
  `task_end`, `notice`, `warning`, `error`,
  `stream_retry`, `compaction_start`, `compaction_progress`,
  `queue_update`, and `compaction_end`, which says a compaction ended
  without writing: it was cancelled. The three compaction events carry
  the agent, and `compaction_progress` the phase. What is stored is never sent as an
  event and has no event type: a message, the start and the end of a
  sub-agent's run, a Code Mode write, what a response reported as
  usage, and a compaction's checkpoint or failure reach a client as
  entries, and a client shows them from those (section 5.5). A client
  skips an event of a type it does not know.
  `tool_execution_start` is `{agent_id, call_id, tool, args}`, the call
  as the response made it. `tool_execution_end` is
  `{agent_id, call_id, tool, is_error}`: it says a call ended and
  carries no result. A host sends it after the `entries` frame of the
  call's result, a client shows nothing for it, and a host counts tool
  activity by it.
  `message_start` is sent when a response's stream begins and carries
  only the agent. A stream's row is finalized by the entry of its response.
  `agent_start` and `agent_end` say the moment a turn of an agent starts and ends, and a
  client keeps no running state from them: which agents run is `state`'s
  to say. A host wakes an agent with pending work at its `agent_end`,
  unless the agent waits for the user (section 4). A
  client takes the main agent's `agent_start` as having observed that
  turn start live (see `turn_outcome`), and drops what it still shows of
  a response in flight at the agent's `agent_end`. An event names no entry:
  what an entry shows, a client shows from the entry. The envelope's semantics
  apply whether or not the nested event type is known to the receiver.
- `state`: `{kind, session, thread?, epoch, opens_block?, working, sub_agents, task_notifications?, turn_outcome?, turn_interrupted?, settings, oracle_settings?, goal?, draft_context?, credential_warning?}`.
  `opens_block: true` marks the `state` that opens an attach block
  (section 5.5), absent reads false. It is the only thing that tells a
  block's opening from an on-change `state`, so a client reads it off the
  frame and never infers it from having asked.
  `turn_outcome` optionally reports how the main agent's last driven turn ended:
  `completed`, `cancelled`, `failed`, or `waiting` (an explicit yield).
  It is null while the main agent is working, absent or null when unknown, and not
  stored. Attach openings carry the current outcome so a
  yielded goal remains distinguishable from one continuing between turns.
  A client may announce outcomes of turns it observed starting live, but must
  not announce a block or its post-`caught_up` repair as new completion. It
  observed a turn starting live when, outside a block, it was sent the main agent's
  `agent_start` or a `state` with `working` true. The event is reliable, so a
  short turn whose `working` state was coalesced away still counts.
  Tool failures alone are not failed turns, and waiting does not imply a need
  for user action.
  `turn_interrupted: true` says the host that ran the main agent's last turn ended
  before the turn did, absent reads false. It is read from the turn state
  stored on the addressed user thread, so it survives a
  host restart and holds until a turn starts there. A client shows a notice for it after a block that
  rebuilt its transcript.
  `working` says whether the thread's **main agent** has a turn in
  flight. `sub_agents` is `{running, assigned}`: the numbers of the
  sub-agents with a turn in flight and of those with an unfinished
  foreground assignment, running or between turns. Neither is an entry.
  Every `state` frame carries both, and absent reads as none. Together
  with `working` they are the one answer to which agents run: a client
  shows spinners, running counts and whether a sub-agent's run goes on
  from the latest `state` it was sent and from nothing else, so a
  client that watched and one that attached later show the same, and a
  `state` that was dropped or coalesced leaves nothing to repair.
  `task_notifications` is a list of `{agent_id, count}`: the agents of
  the addressed thread that task notifications wait for, with how many.
  A notification waits from the end of its task until a turn of its
  agent takes it, and is an entry from then on. For an agent that waits
  for the user that can be long. An agent that is not listed has none,
  and an absent field reads as none waiting. Every `state` frame says
  all of them, so a client shows the count from the latest `state` and
  from nothing else.
  `settings` is the active `AgentSettings` (`provider`,
  `model_id`, `thinking`, `thinking_display`, `speed`, `verbosity`, `context_window`),
  `oracle_settings` carries the independently staged Oracle bundle in the same
  `AgentSettings` shape.
  Both identities are staged for the next main turn, including runtime fallbacks,
  unlike the recorded facts in session-info.
  `context_window` is the capacity in tokens of the host's resolved model bundle.
  Clients use it for context occupancy and warning thresholds, never a client
  catalog lookup. Missing or zero capacity suppresses the indicator. A
  sub-agent's spawn entry carries the same metadata. Its optional
  `inherit_context` flag (absent means false) says whether its model context
  includes parent history through the thread's frozen parent anchor. Inherited
  messages are not duplicated in the child's transcript or usage. Its model and
  thinking entries change it. The main agent's footer settings come from `state`,
  not from settings entries.
  `draft_context` is the notice a session that is not stored yet opens
  with: the context it was assembled from. Every `state` frame of such a
  session carries it, and it is absent from the first commit on. A client
  shows it as one row while it holds no entry of the session (section
  5.5).
  An opening `state` may also carry `credential_warning`, a sentence
  about the host's credentials for the active provider.
  Sent at the start of every attach block, before its entries and marked
  `opens_block`, and unmarked whenever `working`, `sub_agents`,
  `task_notifications`, `settings`, `oracle_settings`, `goal`, or
  `draft_context` changes. Which agents run
  changes when a turn starts or ends, never with a stream delta or tool
  progress, so a sub-agent's turn costs two `state` frames, or three
  when its assignment ends apart from its turn. A host publishes the
  `state` for a commit that starts a sub-agent's turn before the
  commit's `entries` frame, so a client that keeps up opens the run's
  box as running. A `state` says what the host holds when it is
  published, which can be ahead of the entries a client was sent: a
  run's box can read as ended shortly before its end entry arrives. The host publishes no "restored session" notice, a
  client renders one from the first attach's `state`.
- `caught_up`: `{kind, session, thread?, epoch, last_seq, tasks, queues}`. Ends an
  attach block (section 5.5). `last_seq` is the position of the
  session's last entry when the block was read. A client must not take
  a cursor, or the tables, from a `caught_up` it did not ask for.
  `tasks` is the addressed user thread's background task table, `[{id, owner, call_id,
  kind, label, status, started_at}]` with wall-clock `started_at`,
  running and retained finished tasks alike. Match a launch by execution
  thread, agent and provider call ID. An inherited result keeps its recorded
  task number but cannot take a status from this table, even when both
  numbers and provider call IDs coincide. `queues` is the pending
  messages per agent, `[{agent_id, steering, follow_up}]`, main first,
  listing only agents that have an input. Neither is an entry, so
  the block carries them here. The client replaces its task table and
  queues with them.
- `list`: `{kind, sessions: [...], hosts?: [...]}`. The full session
  directory (section 5.8). `hosts` is present only from a gateway
  (section 6.1). Cumulative, the latest frame supersedes all earlier
  ones.
- `error`: `{kind, session, thread?, code, message}`.
  The error envelope (section 5.6) as a stream frame. When present,
  `thread` scopes the error to one thread. A resolution failure travels this way with its own
  code (`unknown_session`, `locked`, `persistence_failed`,
  `host_unreachable`, ...). Only failures of the request itself (a
  session named twice, a shut-down server, a malformed cursor) fail the
  request. `host_unreachable` comes only from a gateway: the session's
  host cannot be reached now, which says nothing about the session
  itself, and the gateway announces the host's return with `reset`
  (section 6.1).
- `reset`: `{kind, session, thread?}`. Continuity for the addressed thread or session is broken
  (a gateway lost or regained its host, or a materialization ended). The client
  re-attaches, offering its cursor (section 5.5).
- `heartbeat`: `{kind}`.

Session-scoped frames carry their session id in a top-level `session`
field, which is what lets a gateway rewrite ids in frame kinds it does
not understand. Unknown frame kinds, unknown keys, and unknown `event`
types must be ignored by clients (section 5.10).

A message entry also accepts an audit-only message variant:
`{role: "tool_activity", cell_id: string, message: Message}`. The `cell_id`
identifies the execution cell issuing the nested call. The inner message is an
ordinary assistant message containing a single tool call, or its ordinary
tool-result message. Call ids match the `ToolExecutionStart/End` events, which
render the activity without creating an assistant message. These entries are
not user-editable and never enter model context, including after a restart
or a compaction. A client derives no usage from them.

Tool calls may carry `is_raw: true` to identify verbatim source in their string
`arguments`. Absent or false means JSON arguments, including a JSON string.
Clients preserve this discriminator when storing or forwarding messages.

A completed Code Mode script can commit a `code_mode_store` entry whose
`writes` replace the named keys on its agent's thread. It is not a model
message or rendered chat activity and does not affect usage. Clients that do
not use this state can ignore it. Committed values survive a restart and a
compaction. Live JavaScript cells are not restored. Script errors retain prior
writes from that script, while cancellation before accepted completion
discards its pending writes.

Task kinds on `TaskStart` and `caught_up.tasks` include
`{"code_mode": {"cell_id": "..."}}`, alongside `bash` and `agent`.
Task notifications accept `kind: "code_mode"` alongside `"bash"` and
`"agent"`. A Code Mode task represents a yielded JavaScript cell retained
until its final output is collected or it is stopped. `Running` means the
cell is **open**, not necessarily computing: completed-but-uncollected cells
remain open. Its label is `Code Mode cell ID (open until collected)`.
Collecting or terminating a cell through `wait` emits `TaskEnd` without a
task notification. Stopping it through task controls also notifies its owner.
Clients include these cells in the task picker and footer without treating
them as sub-agents. The existing task kill endpoint stops open cells, including
ones awaiting collection. No separate cell endpoint is required.
For Code Mode, `TaskRead.report` contains append-only observed textual output,
not a guarantee of completion. The output endpoint reads those observations
even though a cell has no process spill file. Uncollected output remains in
the evaluator until `exec` or `wait` observes it.

### 5.4 Reliability classes

Every frame is in exactly one class:

- **Committed**: `entries` frames. They carry what the store holds, in
  the store's order, and a client can be given any of it again: in an
  attach block, or in a page of history. Positions are strictly
  increasing within one thread and epoch but **not contiguous** in what
  one client is given. Windows and deletion can leave gaps. Do not do
  gap detection: continuity comes from the stream being FIFO plus
  explicit `reset`.
- **Lossy** frames are the two cumulative-snapshot events,
  `MessageUpdate` (keyed by agent id) and `ToolExecutionUpdate` (keyed by
  call id), plus the `list` frame kind
  and the on-change `state` frame (each its own key). A `state` marked
  `opens_block` is part of its block and reliable-transient. They may be
  coalesced or dropped under pressure, and the newest one or a later
  `entries` frame supersedes. New frame kinds declare their class when
  introduced.
- **Reliable-transient** frames are everything else: tool start/end,
  task start/end, notices, warnings, errors, turn start/end, queue
  updates, compaction progress, `caught_up`, `reset`, and the `error`
  frame. Not replayable, and losing one wedges or corrupts client state,
  so these are delivered in order or the client is evicted (section
  5.9), never silently dropped.

An event type the receiver does not know classifies as reliable, the
safe side: a needless delivery rather than a dropped one-shot.

### 5.5 Attach and catch-up

A client reads committed state as entries, by position, and adds what
is in flight on top. It is given entries in three ways with one shape:
an attach block, a page of earlier history (section 5.7), and one
`entries` frame per commit. It turns them into what it shows itself, the
same way for all three, so a client that attaches late shows what one
that watched shows.

Positions belong to a user thread's runtime epoch:

- **seq**: an entry's position in the current epoch. A client's cursor is the
  position of the last entry it was given. An entry is applied whole,
  so the cursor is also what the client holds. A `last_seq` observed in
  a `list` frame is never a cursor.
- **epoch**: an opaque token minted for each thread runtime. Navigation
  does not change it. Epochs are never stored, so reopening a runtime
  invalidates its old cursors. Within one thread and epoch, "the entries
  after seq N" is well-defined.

Attaching is done through the stream itself. There is no separate snapshot
request. `GET /v1/events` accepts repeatable `attach` parameters, each containing
URL-encoded JSON:
`{"session":"id","thread":"019fd7b5-3ec8-7b11-9e19-3ebae553af42","cursor":"epoch:seq"}`.
The cursor is optional. Explicit attachments are closed objects: `session`
and a UUID `thread` are required. Unknown fields (including `branch`),
missing selectors and numeric thread IDs are rejected. Each thread has its own
backfill boundary, even when several share a session and connection.

The `session=<id>[@<epoch>:<seq>]` parameter can attach an unsaved draft.
For a stored session, it selects the default thread, never the most recently
used sibling. A request may name several explicit siblings but cannot mix
a session shortcut and an explicit thread of that session. The opening
state supplies the thread ID when available.
A draft publishes its ID on its first committed action without changing epoch.
The cursor splits at its last `:`, so an opaque epoch may contain colons.

Attaching nothing is legal and carries only directory frames and heartbeats.
`list=none` omits directory frames for consumers that get the directory
elsewhere. Any other `list` value is 400 `invalid_request`.

A bad target does not fail the whole stream request. Each attachment
gets either its block or an `error` frame
carrying the failure's own code (section 5.3), and the rest are served.
A `reset` for the session may supersede either at any point, and asks
for a re-attach as always. An error frame ends that attachment, and
except for `host_unreachable` the client drops its epoch and cursor with
it, which costs only a block that starts afresh later.

An attach block is, in order on the stream:

1. a `state` frame marked `opens_block`,
2. `entries` frames: the entries of the addressed thread after the
   cursor, or the recent tail when the cursor is absent, from another
   epoch, or beyond the session's last position,
3. `caught_up`.

Live frames for the session follow. A host sends a block's entries
before anything else of it.

A block that starts afresh says so with `start` on its first `entries`
frame, which it sends also when it has no entry. Such a block holds what
the client shows first and not the model context: a window of the thread
that starts a few hundred entries before its end, however long the
thread is and wherever its last compaction kept from. `start` is what a
reader of a window needs and cannot derive from it:

- `from`: the position the window starts at, a main-agent message or
  `1`. Of the thread before it the block carries the state entries
  (settings, goals, the environment, compactions) and the main agent's
  last response. A sub-agent's run that ended before the window does
  not come and is not shown. Of a run that started before the window
  and reaches into it the block carries the run's first entry, its
  state entries, and its entries from its last response before the
  window on. That is what its box and its transcript in the window are
  made from: how it was spawned, its settings, whether it ended, its
  report so far and the calls that response left open.
- `usage`: what the main agent's completed responses before `from`
  reported. A client's totals are this plus what the entries from
  `from` on report. No usage is announced beside the entries.
- `sub_usage`: the same for each sub-agent whose run reaches into the
  window, by the sub-agent's number. Absent when there is none.
- `shown_from`: the position the client shows the thread from. A host
  sends `from`. Above `1`, earlier history exists and the client
  fetches it in pages (section 5.7).

A block that continues from the cursor carries no `start`. A client that holds
nothing of the thread has nothing to continue, so for it a block without
`start` is a protocol error.

**A block a client cannot use.** A client cannot use a block that holds
an entry its build cannot read, names a thread no frame announced, or has
no `start` while the client holds nothing. It shows none of the block and
takes no cursor from it. The attach ends as it does on an `error` of a
code the client does not know: the client drops its epoch, shows that the
session cannot be shown and why, and does not attach again by itself,
because the host would answer with the same block. A commit with an entry
the client cannot read ends the attachment the same way, and what the
client showed stays.

The host serves a block from the store. A block holds nothing committed
after the position its `caught_up` names, and a commit after that
position is an `entries` frame that follows the block. So within a
connection no entry is missed and none is given twice. Once the attachment binds to its runtime, reliable-transient frames arrive
behind its block, after `caught_up`. Lossy frames during backfill are
**dropped**. Before binding, the pending attachment retains its target
and receives matching failures, but no runtime frames. Each subscription
keeps its own backfill boundary and delivery phase across the draft's first
commit. Learning a durable thread ID does not replace the subscription.

A draft's entries (an original thread or a fork before its first
durable action) are not committed and are not sent, and nothing else of
a draft is sent as an entry or as an event. What a client shows of a
draft is state: it reads the draft's settings, its goal and the context
notice a new session opens with (`draft_context`) off `state`, so a
client that attaches to a draft shows what one that watched it shows. A
settings change on a draft changes `state` and is confirmed to the
client that issued it in the command's answer (section 5.6). No other
client shows a row for it. When the draft is created its entries arrive
as one commit with the action that created it. The `Context` entry among
them shows the context notice from then on, and a client that showed the
draft's row puts the entry's notice in that row. A `state` that still
carries `draft_context` shows nothing to a client that holds an entry,
so the notice shows once in whichever order that `state` and the commit
arrive. The draft's settings entries precede the session's first message
and show no notice.

Every change of the task table and the queues is either in the tables on
`caught_up` or announced by a `TaskStart`, `TaskEnd` or `QueueUpdate`
that follows `caught_up`. Applying such an event over tables that
already reflect it changes nothing: a task event updates a known task in
place, and a `QueueUpdate` replaces its agent's queue.

A client recognizes a block by its opening frame alone and needs no
record of what it asked for: a `state` marked `opens_block` opens one,
the matching `caught_up` ends it, and an unmarked `state` never does.
Because every named session is answered, a client waits for that answer
with no deadline of its own. A block that stops arriving is a stream
failure: a host sends no `heartbeat` on a stream while any block it owes
that stream is incomplete, so a stalled block turns into stream silence
and the ordinary stream-loss recovery re-attaches.

Sessions not named in the request produce nothing on the stream except
their rows in `list` frames, so a client is never evicted over traffic
it did not ask for. Changing the attach set means reopening the stream
with new parameters.

What a client shows of entries:

- Each entry shows as its row: a message, a tool result with its
  call's name and arguments, a compaction checkpoint or failure, a
  settings notice, a sub-agent's box. A settings entry before its thread's first message shows no
  notice. A response reports usage when it completed.
- A tool call shows as one cell, after the response that makes the
  call and in the order of that response's calls, from the moment the
  client holds the response's entry. Until the call has a result the
  cell reads as running, whether the call runs, waits to run, or was
  left without an answer. Everything later updates that cell, found by
  call id: `tool_execution_update` adds what a watching client sees of
  the call in flight, and the result's entry finishes the cell. A tool
  result crosses the wire once, in that entry. So a client that
  attaches while a call runs shows the cell a watching client shows,
  without the progress it missed. The calls of a response that failed
  or was cancelled never run and show no cell. A delegation call shows
  no cell either: its sub-agent's box takes the call's place.
- A `tool_execution_start` for a call whose response the client does
  not hold opens the cell where the event arrives, and so does a result
  whose response lies before what the client shows. That cell is the call's from then
  on, and a page of history that brings the response moves it to the
  response. A call never has two cells.
- A sub-agent's run opens its box at its spawn entry and closes it at
  its end entry. A run without an end entry goes on while the host says
  so: its sub-agent is in `running` or `assigned` of the latest `state`,
  and its box then reads as running. Any other such run reads as its
  last message left it: the report is its last assistant text, and the
  conclusion follows that message's stop reason. The client decides this
  again whenever it shows entries and whenever a `state` arrives, from
  the entries it holds and that `state` alone. So a client that
  re-attaches and one that attaches afresh show the same box, and a box
  that read as ended reads as running again when the host says its
  sub-agent runs. Only the end entry closes a box for good: a sub-agent
  prompted again after it opens no box. A settings entry of a
  sub-agent opens no box either.

Client application rules:

- **Epoch adoption**: an attach block establishes the thread's current
  epoch: the client adopts the epoch of the block's opening `state`
  frame and applies the block under it.
- **Epoch filter**: outside an attach block the client drops any
  thread frame whose epoch differs from the thread's current
  one, which keeps a stale in-flight frame from an abandoned thread out
  of the new thread's transcript.
- **A block is applied whole.** The client holds a block's entries and
  shows them together. Its cursor moves to `caught_up.last_seq`.
- **An entry is shown once.** The client shows the entries it holds
  by position, each once: the host gives each entry once (above), and
  an entry at a position the client has shown shows nothing. What an
  entry shows is appended, not looked up, so nothing else makes a
  second showing harmless. An event and an entry do meet where both
  speak of one thing, and there a key decides: a tool call's cell by
  its call id, a sub-agent's box by the sub-agent, and a task by its id.
  No event speaks of a notice an entry shows.
- **A block that starts afresh replaces** what the client held and
  showed for the session, whatever cursor it offered.
  Which agent it views is the client's own. It keeps viewing that agent
  when the block is of the epoch it was in and shows the agent, and views
  the main agent otherwise.
- **Re-attach reconciliation**: before a block that continues from its
  cursor, the client quiesces what it shows of work in flight: the
  unfinalized streaming assistant entry goes, a running tool cell keeps
  its `call_id`, tool name and arguments but loses the partial result
  painted by `ToolExecutionUpdate`, a running sub-agent box keeps its
  status and child transcript but loses its activity detail, and the
  compaction-in-progress indicator is cleared. Which agents run needs
  no reconciling: the block's opening `state` says it.
- **A cut-off response leaves nothing.** A response is committed before
  anything that follows it. When a message of an agent is committed, the
  client drops what it still shows of that agent's responses that were
  streamed and not committed.
- On `caught_up` the client replaces its task table and queues with the
  ones the frame carries. This holds for every session
  in the attach set, focused or not.
- On `reset`, the client re-attaches, offering its cursor. The server
  serves the entries after it if the epoch still matches, or a block
  that starts afresh if not. A `reset` received mid-attach-block
  abandons the block. A re-attach that fails because the session no
  longer exists fails as a session-scoped `error` frame, never as the
  stream.
- A client that is given a commit of a thread it was never told of no
  longer follows its session. It drops its cursor and re-attaches, and
  the block that starts afresh tells it every thread. An attach block
  that names such a thread is one the client cannot use (see above).
- A block that starts afresh holds nothing of a sub-agent's run whose
  last entry precedes its window. A client that is later given an entry
  of such a run, in a commit or in a block that continues from its
  cursor, cannot show it: it was never told how the run started or
  whether it ended. It drops its cursor and re-attaches as above, and the
  block that starts afresh carries the run, which now reaches into the
  window. An entry that starts a run is its spawn entry, and never
  causes this.
- **Re-asking after a refusal.** An attach refusal ends the attempt, never
  starting a timer or a retry loop. Recovery depends on its code:
  - `locked`: keep the session selected and its cached transcript available,
    show that another process holds it, and offer explicit retry by selecting
    it again, including from the sidebar or thread selector. Directory updates
    and `reset` frames do not retry it. Omit it from subsequent stream opens
    until the user selects it, so reconnecting or following another session
    cannot silently acquire it in the background.
  - `unknown_session`, and any code the client does not know: re-ask when the
    session's row is absent from one folded `list` and present in the next.
    These transitions are set-wide and include the first list after a refusal
    if the client held no rows. Explicit selection also retries.
  - `persistence_failed`: for a session the client was following, re-ask
    once, immediately, when the frame folds. The host opens the session
    again from the store, so the user sees what was committed. A re-ask
    answered with `persistence_failed` again settles like any refusal and
    waits for the user to select the session.
  - `host_unreachable`: keep the epoch and the cursor, and the cached
    transcript, and show that the host is unreachable and the session
    resumes when it returns. Re-ask on the gateway's `reset` for the
    session, so the host's return costs only the entries the client
    lacks. Explicit selection also retries.

### Goals

Hosts advertise `goals`. Clients attempt the command and show an unsupported
notice if the host lacks the endpoint, including through a gateway.
`POST /v1/sessions/{id}/goal` accepts `{ "action": { "op": "get" } }`.
Every action returns HTTP 200 `{ "goal": <snapshot or null> }`.
Actions are `get`, `create` (`objective`, optional `token_budget`), `edit`
(`objective`), `set_budget` (`token_budget`), `replace` (`objective`, optional
`token_budget`), `pause`, `resume`, `clear`, `complete`, and `block`. Unknown
fields are rejected. Goals belong only to the main agent.

Requests may include `expected_goal_id` beside `action`. The host refuses a
mismatched or missing current goal with 409 `conflict` before applying the
action. Clients use this field for actions on a displayed goal, so delayed
edits cannot change a replacement. `replace` requires `expected_goal_id` and
validates the new objective and budget before replacing anything. It creates
a new identity with zero usage in one operation. `create` cannot replace an
unfinished goal. Model tools cannot replace, edit, change budgets, resume or
clear goals.

Every `state` frame carries the current thread-local `goal`, or null when
cleared. An absent field decodes as no goal for compatibility. A snapshot has
`id`, `objective`, `status`, `token_budget`, `tokens_used`, and
`time_used_seconds`. Status is `active`, `paused`, `blocked`,
`budget_limited`, `usage_limited`, or `complete`.

Goal state is stored on the main agent's thread. A change of the goal's
objective, budget or status is committed before it takes effect: before a
`state` frame shows it, before the model is told and before pursuit follows
it. A goal command whose commit is refused is refused, and the goal stays
as it was. A status the host itself decides on, after a turn that failed or
a spent budget for example, is committed the same way. If that commit is
refused, clients get one error, the goal stays as it was except that the
host starts no further goal turn, and the host tries again.

Usage is not stored with the goal. It is a sum over the entries stored while
the goal's last record said `active`, on the thread and its sub-agents' runs,
which the host computes when it opens the thread and keeps current as
entries are committed. Inherited child spend stops at the fork point. Later
activity in an inherited child's transcript remains visible but does not
consume the fork's goal budget or time. `tokens_used` is what each response and compaction
stored then spent. `time_used_seconds` is the time between the entries stored
then: each adds the time since the entry before it. That counts whatever an
agent or its tools stored, and the wait for a background task, which ends in
the task's notification. The time before a message of the user's or a goal
record is not counted: an agent waited for the user then. A settings change
and the goal context a host stores at the start of a turn count nothing and
are no entry to count from. A host that was gone adds no time, because an
open pauses the goal before it stores anything else. A goal record holds
neither number.
`state` frames carry the usage as of the last entry counted, and the host
sends one when it changes. A client may show the time running on from there
while an agent works. That is its approximation, which the host's next number
replaces. Reopening a session or
opening a thread does not automatically pursue a restored goal. Explicit
resume is required. Cancelling the main agent pauses pursuit. Reconnecting to a still
live session does not pause it. Goal commands do not cancel a turn or its tools.
Each idle-driven goal turn stores internal context with a display-only `notice`
field. The transcript renders it as a dim "Continuing goal." row, not as
editable user input. Ordinary goal-state context stays
hidden. The notice is not included in model input.
The hosted main agent can call `wait` alone to yield. In a batch with other
tool calls, all results are returned to the next inference normally. The
mixed-batch wait request is discarded, not deferred to a later step.
A standalone wait ends the turn with a transient `agent_end` carrying
`waiting: true` (an absent field means false). The agent is idle and the goal
remains active, but no synthetic goal turn starts until new input arrives.
Queued input and task notifications, including ones already queued at
yield, retain their ordinary wake paths. A new turn clears the wait. Explicit user
goal creation, replacement, objective editing or resume also releases it.
Running background processes alone do not suppress goal continuation. The wait
is not stored, and sub-agent calls to the tool are refused, even when its
declaration is retained for a shared prompt prefix.
A record that ends an active stretch closes the goal's accounting, whoever
asked for it: a pause, block, completion, spent budget or clear. What is
stored after it is outside that subtotal, the turn's closing response and
late descendant results included. Clearing a goal also stops its continuations.
Creation, replacement and resume are accepted during work. What is stored
after their record counts for the goal it names, whichever inference
produced it. A replacement is therefore charged for what the replaced goal's
turn and sub-agents still store, and a small budget can be spent by that
alone.
`edit` steers a changed active objective into the current turn at its next
inference opportunity. Editing preserves identity,
budget and usage. Active, paused, blocked and usage-limited states are preserved.
Editing a complete or budget-limited goal requests activation, but an exhausted
budget keeps it budget-limited. Tool mutations from an inference preceding a
user goal change are refused until the model has sampled current goal context.

`set_budget` accepts a positive integer, or null/omission for unlimited. It
preserves identity, objective and usage, and does not reactivate stopped work.
Lowering an active goal's budget to or below its usage makes it budget-limited.
An exhausted goal can resume after the user increases or removes its budget.
The token budget is soft: usage includes
uncached input, output, cache writes, and descendant agents, but not cache
reads. A running turn can exceed the budget, and what it stores after the goal
became budget-limited is not counted: `tokens_used` stops at the entry that
reached the budget. No time budget is supported.
Three goal turns with `bash` tool errors and no successful main-agent tool calls stop
pursuit as blocked. Any successful main-agent tool call resets that audit, including
`get_goal`. Text-only turns do not. A normally completed command with a nonzero
exit code is not a tool error. Resuming or changing the objective starts a fresh
audit.
Disabling `update_goal` prevents starting or resuming pursuit, since the model
must be able to conclude the objective. Active pursuit pauses before its next
turn if that tool becomes disabled. Usage is checkpointed and best-effort: it
counts what providers reported, and usage an interrupted turn never checkpointed
is not recovered.

The `goal` palette action opens a window over the same goal state, and the
footer shows the goal's status with its usage or elapsed time. Entering an
idle stored session with a paused, blocked or usage-limited goal offers to
resume it. Elapsed time shown between `state` frames is a display clock and
never changes stored usage.

### 5.6 Commands

Thread execution routes use `/v1/sessions/{session}/threads/{thread}/` followed
by the command name below. Prompt, steer, cancel, continue, queue, compaction,
settings, accounts, environment, goals and task control address that thread.
`tag` and `archive` at this prefix affect only that thread. The session-level
archive and export routes still act on the session group. There is no session
tag route. The original thread has its own tag like any other thread.

`POST .../threads/{thread}/fork` accepts `{at, changes?, start}`. `at` is
`{"entry": "id"}` or `{"before": "id"}`. `start` is one of:

- `{"kind": "prompt", "input": {"text": "..."}}`, also accepting typed content.
- `{"kind": "goal", "objective": "...", "token_budget": null}`.

A fork starts unnamed. Name its stored thread with the thread `tag` command
after its first prompt or goal.

The response is `{address: {session, thread}, incomplete?}`. The source keeps
running and no client is reset. Invalid targets, settings and first actions are
refused before creation. An accepted first action and its new thread commit
together. A later startup failure still returns that address, with `incomplete`
explaining what did not start. The client opens the saved thread and does not
repeat its accepted first action.
To navigate, attach the existing thread. There is no head-switch operation.
Session-only execution commands must not guess among multiple stored threads.
Session-only navigation and default reads resolve the default thread, never
the last-written thread or the first runtime opened.
Malformed explicit thread paths are rejected rather than executed against a
session default. The former `/branches/` routes return 404, with no redirects.

Commands are JSON POSTs. Effects are observable on the stream or the
corresponding read. Mutations against a specific session return 202 on
acceptance, with an optional JSON body `{incomplete?, confirmation?}`.
`incomplete` reports a change that applied but whose requested save or log
entry failed. An empty body or absent `incomplete` means complete
acceptance. The caller can report partial success without correlating an
event-stream warning with its request.

`confirmation` is the sentence that confirms a change of settings, account
or environment that stored no entry: one made on a draft, whose entries
are not stored yet, or one the session does not record (`thinking_display`).
No client is given an entry to show such a change from, so the client that
issued the command shows the confirmation, as a notice of its own that no
other client shows. Other clients follow the change through `state`. The
rule against showing a change twice is the host's and has one condition:
`confirmation` is present exactly when the change stored no entry. A
change that stored an entry answers without it, and every client, the
issuing one included, shows the change from the entry, where the entry
shows a notice (section 5.5). A settings entry that precedes its thread's
first message on a stored thread shows no notice and earns no
confirmation: the change is in `state`. An answer with `incomplete`
carries no `confirmation`.
`POST /v1/sessions`
returns 200 with the new session's id. Commands that act on "the viewed
agent" locally take an optional `agent` field (default: the main agent).

| Command | Body | Semantics |
|---|---|---|
| `POST /v1/sessions` | `{host?, settings?, prompt?, tag?, env?}` | Create a session in the host's working directory. `settings` and the initial string-to-string `env` overlay per section 7. `prompt` is `{text}` or `{content: [...]}`. Settings, prompt, tag and env are validated before the session exists, so a refusal leaves nothing behind. The tag names the original thread and is stored with its first input. The first prompt is applied afterwards under the original thread's lock: one the session refuses still answers 200 `{id}` plus an `incomplete` string carrying the host's words for what did not stick, so the client prompts again rather than creating a second session. A first prompt whose save fails is one the session refuses: nothing is stored and the session is still there to prompt. A minted session is never deleted to make an error tidier. |
| `.../{id}/prompt` | `{text}` or `{content}`, optional `agent` | The prompt is stored before the answer, and a refused write refuses the command. An idle agent starts a turn that stores it as its first message, with any image content. Behind a running turn it is saved as the agent's input and waits as a follow-up, and image content is 409 `conflict` there. A prompt to an idle agent that already has an input joins it. A sub-agent not owned by the addressed thread is 409 `conflict`, here and for `steer` and `settings`, even when its inherited history is visible. |
| `.../{id}/steer` | `{text, agent?}` | Queue steering, or promote the waiting follow-up when `text` is empty. |
| `.../{id}/cancel` | `{agent?}` | Interrupt the targeted agent's current turn. The agent is stopped: a prompt starts its next turn, and inputs queued before the cancel and task notifications wait for one (section 4). A foreground child stays assigned while its parent delegation remains pending. Its final report completes the live original call, or arrives once as a task notification if restart lost that call. A detached background child is stopped through its task, just like task kill. Cancelling a parent ends its foreground assignments, and the run of each is stored as ended, failed, before the parent's turn ends. It never stops detached background work. A turn stored as working that no turn, assignment, or task owns is 409 `conflict`. An idle or completed target is accepted. |
| `.../{id}/kill-agent` | `{agent}` | Explicitly terminate a sub-agent assignment, or a running independent continuation. The main agent is not a kill target. |
| `.../{id}/queue` | `{op: "remove", agent?}` or `{op: "clear"}` | Withdraw one agent's input, or clear the session's inputs. A withdrawal answers 200 `{text?}` with the text it took, which is what makes the dequeue-into-the-editor gesture work. An input with image content, which a restart or a failed turn can leave, is not withdrawn: 409 `conflict`. A clear discards it. One agent holds at most one input, so there is no index. A clear answers 202. |
| `.../{id}/compact` | `{instructions?}` | Manual compaction. |
| `.../{id}/continue` | `{}` | Resume all previously running (`Interrupted`) agents owned by the addressed thread without a new user message, including initial foreground and background children and later child turns. Finished and explicitly stopped children are not auto-resumed. Continue retains its explicit-resume behavior for a cancelled main-agent turn. Restart itself starts no agents and preserves unfinished child runs. Interrupted tools receive error results in their own agents. A lost foreground agent call gets a non-error outstanding-assignment placeholder. Before inference, the parent waits for preserved foreground assignments, including stopped children until the user prompts or kills them. Background assignments do not block it. The eventual child report arrives once as a task notification committed atomically with `SubAgentEnd`, not through the lost call. Open Code Mode cells remain lost. With no interrupted turn, Continue delivers the main agent's pending input and task notifications instead. 409 `conflict` while the main agent's turn is running and nothing was resumed, or when the last turn finished and nothing is pending. See [sub-agent steering](subagent-steering-spec.md), section 4. |
| `.../{id}/settings` | exactly one of `model`, `thinking`, `thinking_display`, `speed`, `verbosity`, `oracle_model`, `oracle_thinking`, `oracle_verbosity`, optional `agent`, `persist` | The host applies the change, stores a settings entry and publishes `state`. Naming zero or two axes is 400. `account` is rejected, including null, and must use the account route. `persist` defaults to `none`, or is `user`, `project_set`, or `project_clear`, and also writes the value into that host config layer. Oracle axes reject sub-agent targets. Persistence is main-agent only. |
| `.../{id}/account` | `{provider, account?}` | Select an account for this session and provider from the host-local auth store. Missing or null `account` resets to Provider default, `""` pins the unnamed account, any other string pins that exact label. Does not change the provider's auth-store default. Read the result through `accounts`. |
| `.../{id}/env` | `{key, value}` | Set one thread environment value, including the empty string. Null or an absent `value` removes the key from the map, not from the inherited process environment. Idle-only: 409 `conflict` while a turn or a task runs. Validates before it changes anything and stores the full resulting map of the thread. |
| `.../{id}/threads/{thread}/tag` | `{tag}`, empty or absent clears | Name that stored thread with one trimmed, length-capped line. |
| `.../{id}/draft/tag` | `{tag}`, empty or absent clears | Name only the unsaved original draft. Refused once stored. Does not create a durable thread. |
| `.../{id}/archive` | `{archived: bool}`, absent reads false | Set or clear the archived bit (section 5.8). Opens the session like any command, so a rival's lock refuses it. Nothing else refuses it: a session working through a turn takes it and goes on working. |
| `.../{id}/delete` | `{confirm?}` | Preview or permanently delete a stored session, including all its threads. |
| `.../{id}/threads/{thread}/delete` | `{confirm?}` | Preview or permanently delete this stored thread. Deleting the last thread deletes the session. |
| `.../{id}/tasks/{task_id}/kill` | `{}` (absent or blank is equivalent) | Kill a background task. Any field or non-object value is refused before the task is touched. |

Both delete routes return 200
`{session_deleted, threads, entries, agents, revision}`. With no confirmation,
this is a preview only. The counts cover user threads, entries and sub-agent
transcripts that would be removed. Shared ancestry and child transcripts
needed by surviving threads stay. An ancestor retained only as history is
not a directory row or an addressable thread.

To commit, post `{confirm: <preview>}` to the same route, including the
opaque revision. A stale or mismatched preview is 409 `conflict`. Running
work or recorded commands block deletion. A rival writer is 409 `locked`.
A successful commit returns the confirmed preview. The host refreshes the
directory and resets attachments to the deleted thread only. Deleting the
whole session ends its attachments with an `unknown_session` error.
Legacy files remain untouched and do not appear in the directory.

A user thread owns the child runs it spawned, not runs merely
visible through history ancestry. Forks inherit no executable child work or
pending task state. An inherited child's transcript stops at the fork point.
Unfinished runs show as historical, and control requests are refused. Reports remain addressed to the
owning user thread and cannot be redirected by client navigation.

`agent_start` marks a running turn and `agent_end` marks it idle.
The `assignment_pending` field of `agent_start` and `agent_end` is an optional
boolean, defaulting to false, that says the foreground assignment remains
unfinished, even if a restart lost its caller. It does not change
turn activity or inhibit ordinary wakes. The entry that ends a sub-agent's
run carries the final assignment conclusion. Assigned children stay in the active agents picker
between turns, without a separate interrupted state. Attach repairs ownership
and current turn activity from the host's live state.
Ctrl+C interrupts the viewed child only. Ctrl+K in the picker explicitly kills
a running or assigned sub-agent, including a foreground assignment. The
main row is not killable, and background bash task kills use the task endpoint.

Fork `changes` is a closed object with optional `settings` and `accounts`
objects. Settings may override model, thinking, speed, and verbosity
together. The host rejects `settings.account` (the accounts map owns pins) and
`thinking_display` (live-only). Accounts maps provider names to exact labels,
with null removing a pin and `""` pinning the unnamed account. Omitted fields
inherit the target baseline. A fork carries no environment change: it
has the environment at its target, and the `env` command edits it from there.
The host validates and prepares the changes before creation. These changes
never update config files or auth defaults.

The client prepares the fork. The editor combines the settings recorded
before the selected message, which the client derives from the entries it
holds, with explicit choices, leaving unrecorded axes
unspecified rather than borrowing the live thread's values. No host request is
needed to prepare a fork or stage thread-only inference settings. Saving a
staged axis into the host's config is an ordinary config edit (section 5.6).
The environment editor is not offered while preparing a fork. The
environment is edited after the fork's first message. Submission resolves
inheritance and validates the requested combination on the host.

Empty `changes` is omitted on the wire. Nonempty changes are validated by the
closed fork schema rather than silently dropping requested overrides.

The create body's `host` field names an enrolled host in the vocabulary
the directory rows' `host` field uses (section 5.8). On a gateway it is
required unless exactly one host is enrolled: ambiguity is 409
`ambiguous_host`, no host is 409 `no_host_enrolled`. On a plain host it
is absent or the host's own id. The response names the session in the
answering server's id vocabulary, namespaced through a gateway.

Request bodies are the `aj-wire` types, which are the source of truth.
Their JSON is flat: a prompt's body is `{text: ...}` with `agent` beside
it, never `{input: {text: ...}}`. A model change travels as the `{api,
url?, name}` triple that CLI and env selection use, never as a catalog
object, and the host resolves it against its own catalog and
credentials. Thinking display is a live-only axis: broadcast via
`state` and not stored, so a session that is opened again takes it from
the host's config.

Errors cross the wire as a small envelope: `{code, message, ...fields}`.
`message` is a human sentence sufficient on its own, and an unknown
`code` renders as its `message` verbatim, so codes are additive. An
error that references a session carries it in a top-level `session`
field, so a gateway rewrites error bodies without understanding the
code.

#### Host config and skills

Settings commands change a running thread. The host's config files seed
new conversations. `GET` and `POST /v1/sessions/{id}/config?thread={uuid}`
read and edit those files. A settings command can also use `persist` to
apply and save a change.

For both config and skills the session ID routes to the host. The thread
selects the working directory and project overlay. Only a draft session or
one with a single user thread may omit `thread`. A malformed, unknown or
unrelated explicit thread ID never falls back to another thread. Reading
does not open a runtime. User edits apply across overlays, project edits
only to the addressed project.

A read returns `HostConfig`: the `user` layer and the `effective` merge as
schema-keyed string maps in the editor's vocabulary (`<unset>` for absent
optionals, comma-separated name lists), `project_keys`, `has_project`, and
the host's `models`, `tools`, and `skills` catalogs. Model choices include only
providers with configured host credentials (stored credentials, environment
keys, or runtime API-key overrides). Custom models from the host's
`~/.aj/models-custom.json` are included when no authentication is required, or when
their configured `custom_auth.api_key_env` variable is nonempty. Credentials are not validated or refreshed
for this read. No credential values or arbitrary config-file keys are returned.
Connections are trusted, so complete model and catalog URLs round-trip without masking. The
standalone model and thinking selectors read the same model catalog through
`GET /v1/sessions/{id}/models`, a model array. This read
does not discover skills or read config layers. Selectors show a notice if
it fails, never the client's catalog.

A write is one `ConfigEdit`, `{key, value, persist}`, into the layer
`persist` names: `user` or `project_set` with a string value, `project_clear`
with none. Unknown keys, malformed values and presentation keys are refused
before anything changes, as is a project edit on a host without a
repository. The inference axes (`model` as `provider/id`, `thinking`,
`thinking_display`, `speed`, `verbosity`) are accepted in the editor's
vocabulary and land exactly as a persisted settings command would land them,
without touching any session. That is how an editor saves an axis while a
fork draft is open: it writes the source thread's config at once and
stages the runtime change for the new thread. The host updates the effective
config only after a successful save, so retrying the same value after a
failure writes again.

`GET /v1/sessions/{id}/skills?thread={uuid}` returns discovered `{name, description,
path, enabled, disable_model_invocation}` metadata, and `POST
/v1/sessions/{id}/skills?thread={uuid}` takes `{name, disable}`.
Discovery uses the addressed thread's directory and user skill roots. A toggle
needs a discovered name and edits `disabled_skills` in the host's user config
for new sessions. Running sessions keep their prompt's skill listing.

Theme, transcript rendering, image rendering, frame statistics, sidebar width
and keybindings belong to the client. The client reads and writes them in its
own config, also when the host cannot be reached. The editor captures the
thread and client project when it opens. Switching focus cannot redirect
a queued write. An unsupported endpoint shows a notice and never falls
back to reading or writing the client's config for a host setting.

### Target resolution

`POST /v1/sessions/{id}/open` accepts `{thread?: UUID}` and returns
`{thread: UUID|null}`. The response field is required. A missing field is
a protocol error, not confirmation of a draft. With no selector, the host
resolves the first surviving user thread. With a selector, it validates that
exact stored thread. An unknown UUID is 404 `unknown_thread`, a malformed
selector is 400 `invalid_request`, and an unknown session is 404
`unknown_session`. Invalid targets never fall back and are refused before
runtime startup or work.

A null response confirms an unsaved original draft. Resolution starts no
runtime or inference.

Clients resolve session-only navigation and startup before constructing their
directory client, including after create because a create with a prompt may
already be durable. Stored clients start bound to the returned address.
Only confirmed drafts start unbound. Known explicit sidebar addresses can be
selected immediately, then validated by attachment. Failed resolution keeps
the current view and reports the refusal. Failed post-create resolution also
reports that creation succeeded and preserves any partial-create warning.
There is no reservation or extra attachment handshake.

A gateway forwards a successful open response unchanged. It contains only the
thread ID, so the client retains its requested namespaced session ID.

### 5.7 Reads

- `GET /v1/sessions`: the same payload as a `list` frame, `{sessions,
  hosts?}`. Includes every session in the store,
  stored as well as live, with a liveness flag. Attaching to or
  commanding a session that is not live opens it (lock permitting). A
  read never does. This is the discovery surface.
- `GET /v1/sessions/{id}/threads/{thread}/tasks/{task_id}/output?offset=N`:
  Task numbers are local to the user thread and its own sub-agents.
  Neither reads nor kills search other threads. The session-only route
  `GET /v1/sessions/{id}/tasks/{task_id}/output?offset=N` requires an
  unambiguous user thread, like a session-only kill. The response is `TaskOutput` in
  `aj-wire`, `{id, status, offset, total_bytes, bytes}`. Reads the retained
  task's full interleaved spill output, or a Code Mode cell's append-only
  observed textual output, at the required unsigned byte offset.
  `bytes` is a JSON byte array preserving invalid UTF-8 and split code points,
  capped at `TASK_OUTPUT_CHUNK_BYTES` (65536). `total_bytes` is the output length
  captured before reading, and a read never crosses that captured length.
  Advance by `bytes.length` to continue. At that length the result is empty,
  and a running task may append afterward. Status is sampled before the file
  read, so it can lag completion. An offset beyond the captured length is
  400 `invalid_request`. Unknown tasks, including cold-session tasks, are
  404 `unknown_task`. Missing or unreadable spill output is 409 `unsupported`
  with a clear explanation, never a tail substituted for full output.
  Code Mode observations are read from their retained in-memory snapshot.
  File paths never come from the request. Running and finished tasks are
  readable while the live thread keeps them. A running `bash` task is
  taken up again by the next open of its owner. A finished task is not
  kept across a release or restart.
- Reads of `tree`, `info`, `history`, `export`, `env` and `accounts` do not
  open a runtime. Session shortcuts use the default thread. A draft can
  supply in-memory state before its first commit. A cold read uses only
  stored history, whoever holds the writer lock. It settles nothing: an
  interrupted turn shows its tool calls without results, and a sub-agent
  cut short has no end record until the owner settles it. An unimported
  file is not a session.
- `GET /v1/sessions/{id}/info`: the session's aggregate facts, encoded as
  `SessionInfo` in `aj-wire`: identity, the project it is stored under, the
  host-local path of the database that stores it, timestamps, the summed size of the session's
  stored entries, message and tool counts, usage and its provider/model/account/served-speed
  breakdown, compaction usage, recorded settings, and `thread_env`.
  Both session and thread statistics count model tool calls and each recorded
  nested code-mode call by name. Nested activity adds no model messages or usage.
  Session counts and usage span all threads. Settings and environment
  reflect the default thread.
- `GET /v1/sessions/{id}/threads/{thread}/stats`: same shape, scoped to the
  addressed user thread. Usage includes its own sub-agents and compactions,
  never inherited work. On forks, `predecessors` lists ancestors oldest first.
  Each reports its ID, optional tag, tokens, recorded cost and whether any
  usage was unpriced. It includes only work owned through the next fork point.
  An omitted list means no breakdown is available.
  `user_messages` counts only its own user prompts.
  Timestamps refer to this thread. Settings and environment include inherited
  state at the fork point. Environment values are unredacted, with
  `null` meaning unrecorded and `{}` meaning recorded empty. The response's
  `session_id` is the host-local session id, not a gateway routing id.
  Clients render the facts and fetch only when the info overlay opens.
  Response usage carries optional `served_speed`, canonicalized from server
  reports rather than requested settings. A missing report is unknown. Usage
  buckets carry their homogeneous reported mode in `usage.served_speed`, while
  mixed or unknown totals carry none. Clients label missing modes `unknown` and
  keep the requested settings distinct from the reported usage.
- `GET /v1/sessions/{id}/history?before=N&limit=M[&agent=K]`: `HistoryPage`
  in `aj-wire`, `{epoch, agent, start, end, usage?, sub_usage?, threads, entries}`.
  One page of one agent's history before position `before`: the main
  agent's, or sub-agent `K`'s. History is paged per agent because each
  transcript is read on its own. `end` is `before` clamped to the
  thread history and `start` is one of that agent's messages at least `limit`
  entries earlier, or `1` when it has none. The main agent's pages count
  the entries the addressed thread shows, a sub-agent's count its own.
  The host caps `limit` at 4000. `threads` and `entries` are as in an
  `entries` frame. The main agent's page is a window from `start` to
  `end`: it carries the thread's entries in that range and what a
  window that starts at `start` needs of the main agent and of the
  sub-agent runs that reach into it (section 5.5), with `usage` and
  `sub_usage` as in a block's `start`. A sub-agent's page carries its
  runs on the thread, whole, and neither.

  A fresh block shows every agent from `shown_from`, so that is where
  each agent's history starts until a page moves it. The client takes a
  page's entries in front of what it holds and puts what those at
  `start..end` show of that agent in front of the agent's
  transcript, then asks again with `before = start` until `start` is
  `1`. A sub-agent's box belongs to its parent's page, and what the
  sub-agent did to its own. It drops a page whose `epoch` is not the one
  it is attached under or whose `end` is not that agent's current
  start, so a late or repeated answer is harmless. A page changes no
  cursor, usage total, task table or lifecycle state. A session the host
  does not run has no epoch, and its page carries an empty one.
- `GET /v1/sessions/{id}/export[?thread=UUID]`: `SessionExport` in `aj-wire`, `{html}`.
  The host renders the whole session, including archived threads and
  shared history, with environment values redacted. The optional user
  thread UUID selects the initial view only. An absent or unknown id opens
  the default thread. The choice is not stored. The endpoint
  writes no file on the host. Clients save the returned document to
  `~/.aj/exports/aj-session-<id>.html` on the client, using the requested session
  id (including a gateway prefix), and report that local path in the notice.
  Clients attempt the endpoint and explain when the host does not support it.
- `GET /v1/sessions/{id}/usage`: host provider-account plan usage, not the
  session's token totals. Returns `ProviderUsageReport` in `aj-wire`, with
  `statuses` sorted by provider and exact account label, and `reset_providers`
  naming providers with a configured reset adapter. Each status contains
  `provider_id`, `provider_name`, nullable `account`, `is_default`, and `outcome`: `Usage`
  (windows, details, notes, optional reset credits), `Unsupported` (reason),
  `NotConfigured`, `NoSource`, or `Error` (message). Enums use serde's externally
  tagged representation.
  `details` is an ordered array of `{label, value}` string pairs for labeled
  facts such as credit balances. This additive field defaults to an empty array
  when absent. Labels and values render independently, without parsing display
  strings. `notes` remains freeform text.
  `provider_name` is the host display label for the credential kind: the
  registered OAuth name for subscriptions, or the friendly API-provider name
  for API keys. Unknown providers fall back to their ID. This additive field
  defaults to an empty string when absent. Clients display `provider_id` when
  it is empty, without inferring a name from human-readable status text.
  Naming alone never refreshes a token.
  `is_default` marks the exact stored account that was the provider default
  when accounts were discovered. It defaults to false when absent and is false
  for provider-level sources, including runtime overrides. Clients show it as
  `provider default`, not as a session's explicit account selection.
  A runtime credential override collapses its provider to one unlabeled row.
  The host reads credentials and performs any OAuth refresh and writeback.
- `POST /v1/sessions/{id}/usage/reset`: `{target, idempotency_key}`. The target
  is copied unchanged from a report's `reset_credits.target`, containing
  `provider_id`, nullable exact `account`, and `upstream_account_id`. It is an
  identity claim, not a bearer credential or authorization. The host resolves
  its own credentials and the provider revalidates the upstream identity before
  spending. Account selection changes cannot retarget an offer. An unknown or
  replaced account refuses as stale rather than falling back to a default.
  The nonblank idempotency key identifies one confirmed attempt and is reused
  unchanged on retries, including after an ambiguous transport failure.
  A provider response is `{"Ok":"Reset"}`, `{"Ok":"AlreadyRedeemed"}`,
  `{"Ok":"NothingToReset"}`, or `{"Ok":"NoCredit"}`. Provider failures are
  `{"Err":"StaleTarget"}` (refresh required) or `{"Err":{"Error":"message"}}`
  (retryable). These are HTTP 200 results. Session and transport refusals use
  the ordinary error envelope.
  Both endpoints validate the session before touching host credentials and do
  not open it. The session address selects exactly one host through the
  gateway's wildcard route, with no gateway-wide aggregation. No provider keys,
  bearer tokens, or credential contents travel in either request or report.
- `GET /v1/threads?attached=<id>` (optional, repeatable): the thread switcher's
  `ThreadListing` in `aj-wire`, `{directory, previews, incomplete}`. A host reads
  a fresh SQLite snapshot without opening a runtime. `directory` is a
  `SessionList` covering all projects, with current live status. `previews`
  covers stored user threads in the host's startup project, plus those of
  attached sessions in other projects. Archived rows are included. Unknown
  attachments do not limit the result. Each preview carries `session_id`,
  `thread`, `created_at`, `prompt_count` and `first_prompt`. Only that thread's
  own user prompts count. The first nonempty prompt is not truncated. If none
  exists, use its first nonempty goal objective or null. Goals do not count as
  prompts. A fork preview can also carry `fork_message`, the ID of the last
  user or assistant message on the parent through the fork point. The tree
  uses this ID to locate the cut in a paged transcript, not the parent's
  local sequence number. Activity comes from the thread's directory row.
  A gateway reads every connected host concurrently within one deadline,
  forwarding each attachment only to its owner. It namespaces session IDs in
  the directory and previews, leaving thread IDs unchanged. Hosts it cannot
  read appear in `incomplete` as `{host, message}`. Their last known directory
  rows remain visible without previews. A successful response replaces that
  host's rows, even when empty. Periodic `list` frames carry no previews.

The interactive client's Ctrl+R searches these host-side prompt histories.
Up/Ctrl+P instead recalls client-local submissions from `$AJ_HOME/history.jsonl`
(`~/.aj/history.jsonl` by default), shared across projects and destinations.
The file contains JSONL records with `session_id`, Unix-seconds `ts`, and
`text`. Submission appends are best-effort, ordered per client, and locked
across clients. Recall does not live-refresh other clients' appends. Only the
most recent editor-sized tail is read at startup. The file is not trimmed.
Attaching a thread merges its loaded user prompts into recent recall
without fetching earlier pages or writing replayed text to the file. Replay adds only text not already in recall, leaving existing browse
positions intact. Duplicate file seed text is shown once. Unsent drafts remain
private to their editor and are not written. Recall stores text, not image attachments.
None of this changes whether a host accepted a prompt.

- `GET /v1/sessions/{id}/prompt-history/stream`: submitted prompts from the
  focused session's workspace on its owning host. A gateway forwards this read
  to that host, not to the client's workspace.
- `GET /v1/prompt-history/stream`: submitted prompts from every workspace in the
  host's sessions store. A gateway reads adopted, connected hosts concurrently
  and merges their replies. Other enrolled hosts are named partial failures
  without receiving a history request. Both history endpoints produce
  `PromptHistory` values in `aj-wire`:
  `{prompts: [{text, project, timestamp}], incomplete: [{host, message}]}`.
  Text is the full trimmed prompt, joining user text blocks with newlines.
  Only prompts on user threads contribute, including those in archived
  sessions. Assistant, tool-result, sub-agent, and task-notification
  content is excluded. A session that cannot be read is skipped. History reads the requested
  projects from one SQLite snapshot, without enumerating legacy directories.
  `project` is the sessions-store workspace directory label in All scope and
  null in Workspace scope. `timestamp` is the entry's UTC timestamp,
  falling back to the user message's own timestamp, then to the creation
  time in the session id, then to the session's last update. Results are newest
  first. When resolved timestamps tie within a thread, the later entry comes
  first. Independent threads have no shared append order. Exact equality of
  trimmed text deduplicates to the newest occurrence, including its workspace label. The limit is 2000 distinct prompts globally,
  applied after ranking and deduplication.
  A gateway keeps healthy results when another host fails or lacks the endpoint
  and names failures in `incomplete`. Reads open no session and change no
  state.

  Both are finite SSE reads. Named `snapshot` events carry complete
  replacement `PromptHistory` values as the read progresses, at most about
  ten times a second after the first.
  A terminal `complete` event carries the final value, even when empty or
  unchanged. A terminal `error` event carries `{code, message}` and leaves
  earlier results available. EOF without either terminal event is a failed
  read. There is no reconnect or replay. Dropping the body cancels the read.
  Gateways forward Workspace bodies without buffering. All-scope reads merge
  each host's latest snapshot as it arrives, ordered by host label and identity
  to break equal-time ties independently of arrival order. Slow hosts do not
  block healthy results. Failed or timed-out hosts retain their last available
  prompts and contribute a named failure.
- `GET /v1/sessions/{id}/env`: a JSON object mapping strings to strings,
  the full environment map of the addressed thread. Values are
  unredacted on the trusted control port. This reads the session overlay, not the host process environment.
- `GET /v1/sessions/{id}/accounts?provider=...`: `{provider, selected,
  default, accounts, override_active, source}` from the host-local auth store.
  `provider` is URL-encoded by clients. Omitting it selects the session's
  current main-model provider, returned in `provider`. `selected` is the session
  pin, or null for Provider default. `default` is the provider's default
  account label, or null when none exists. `accounts` contains exact labels,
  including `""` for the unnamed account. `override_active` reports whether a
  credential override is active, and `source` describes the credential source
  without exposing a secret. No keys, tokens, or credential contents travel.
  For a session the host does not run, the pin and the main-model provider
  are the ones an open would restore from the stored settings of the thread
  it would land on.

### 5.8 Status model

Per-session row fields in `list` frames and `GET /v1/sessions`:

- `id`: the session id (section 5.2).
- `other_project`: true for a session outside the host’s startup project.
  Absent means false. Bare connect skips these rows. The sidebar and picker
  include them once attached. Explicit lookup checks every row, including
  hidden ones, for ambiguous abbreviations.
- `threads`: user threads in creation order, including archived ones. The
  first is the default for navigation and supplies the session display name.
  An unsaved draft has no stored threads. A live thread can report its
  actual `working_directory`, taking precedence over the host default.
- `live`: open in the host, as opposed to stored only.
- `working`: any agent turn, compaction, or background task is running in
  the session. A main agent yielding while its background work continues
  leaves this true. Unlike `state.working` and `state.sub_agents`
  (section 5.3), which say which agent has a turn in flight, this is one
  bit of session-wide activity. It does not mean user input is required
  when false.
- `last_activity`: the session's stored update timestamp, identical for live
  and cold rows. Commits that append entries update it. Opening, releasing,
  or switching the viewed thread without a commit does not. A draft uses
  its creation time until its first commit.
- `last_seq`: only on live rows. A thread row tracks activity on the
  user thread and its own sub-agents. Activity in inherited transcripts does
  not advance it. A list-observed number is never a cursor (section 5.5).
- `tag`: the default thread's optional user-set name, display metadata,
  never an id or an independent session label. A draft holds its name in memory
  until its first durable action. Stored names belong to threads.
- `archived`: user-set bit, display metadata with no lifecycle meaning:
  an archived session keeps its entries, its lock, and any turn it is
  running. Stored on the session's SQLite row. Absent reads false.
  Changed only by the archive command, deliberately with no create-time field.
- `host`: which enrolled host the row belongs to, filled by a gateway
  and absent from a plain host's rows. Clients group by it and must not
  derive it from the id.
- `unreachable`: gateway only, the owning host's connection is down.
  Absent reads false.

There is deliberately no "needs attention" bit on the server. A client
derives it from seqs, not stamps: a session is unseen when the last
position the client has evidence of (applied frames while attached,
`last_seq` on live rows while not) exceeds the seq the user had viewed.
Unseen **latches** client-side until the user views the session, so the
row going cold (losing `last_seq`) does not clear it. A session whose
entire unseen window fell inside a disconnect and went cold before
reconnect shows no glyph until opened, and a never-viewed session reads
as having nothing unseen.

`list` frames are lossy (section 5.4). A host queues an initial directory
for a new subscriber on attach, without waiting for the refresh tick.
Session creation, materialization, deletion and successful tag or archive changes
(including clearing a tag and unarchiving), request immediate publication,
even when a background refresh timer is already running. Background commit
and status updates are coalesced over a one-second window, so `last_seq`
churn never produces a frame per event. A host
recomposes the directory only when something a row shows may have
changed, which transient events such as streaming deltas never do. A
row, and with it a sidebar's working flag and unseen glyph, may trail
the host by up to a second, while an attached session's `state` frames
travel at once. A snapshot a subscriber has
already accepted (queued or delivered) is not sent to it again.

### 5.9 Flow control

The agent must never block on a slow client, and reliable frames must
never be silently dropped for a connected client.

- Per attached client, the server keeps a bounded outbound queue. The
  bound governs **live fan-out only**: an attach block (`state`,
  `entries`, `caught_up`) is producer-paced, written at the pace the
  client reads under ordinary HTTP backpressure, and never preloaded
  into the bounded queue, so a big session cannot evict its own client
  before the first frame is read. Live frames arriving during a
  block queue under the bound as usual, and overflow there evicts.
- Lossy frames are coalesced by their key: a newer snapshot for the same
  key drops the queued older frame and enqueues the new one at the tail,
  never by in-place substitution, which would reorder content across a
  queued `entries` frame. A lossy frame that meets a full queue with no
  older frame to replace is dropped.
- A host's HTTP stream paces lossy frames: after writing one it may wait
  about 50 ms before reading again, and same-key snapshots arriving
  meanwhile coalesce in the queue as above. A fast client therefore
  receives a streaming reply as a handful of snapshots rather than one
  per provider delta. Queued reliable frames suppress further pacing so
  their preceding snapshots drain in FIFO order.
  A reliable frame arriving during a wait pays at most that one pacing
  window, not one per snapshot key ahead of it. Closed queues drain without
  starting another wait. Attach blocks hold no lossy frames
  and are unaffected. A gateway's downstream inherits the pacing of its
  upstream streams.
- Committed and reliable-transient frames are never dropped. If a client's
  bounded queue overflows with them, the server disconnects that client.
  Recovery is the ordinary re-attach with cursor plus reconciliation
  (section 5.5), which is what makes eviction safe.

### 5.10 Compatibility

Both ends of every connection are aj, but versions skew. Rules:

- `GET /v1/hello` carries `protocol`, and the current protocol is 10.
  Version 10 requires hosts to honor thread selectors for settings and
  skills. An older host could silently apply an edit to the wrong project.
  Peers check it for exact equality: a client sends no create or command
  after a mismatched hello, and a gateway opens no link to a host whose
  checked hello failed. Mixed generations are unavailable rather than
  degraded. Hosts and gateways roll before clients.
- Every protocol-defined JSON command has a closed schema. The component
  that owns the command's effect rejects unknown fields recursively
  (nested settings, model selections, prompt content included) before
  any effect, as 400 `invalid_request` with a generic message that names
  no offending field. Clients do not retry after stripping a field. A
  command with no fields has an empty-object schema: an absent body,
  ASCII whitespace, and `{}` are equivalent, and any field or non-object
  value is malformed. Read and event-attachment queries keep their own
  rules.
- New command fields roll receiver first. Once every receiver knows an
  optional field, clients may send it. A stale receiver refuses it
  instead of executing a smaller command.
- Observation decoding is additive. Clients ignore unknown fields in
  hello, responses, error envelopes, reads, directory rows, frames, and
  known events. A malformed known type is an error rather than a
  downgrade to unknown, while an unknown type retains its tag and raw
  JSON. An unknown nested event is skipped before the reducer. An entry
  of a kind the client does not know fails its frame: entries are the
  store's format, and peers of one protocol share it. Unknown top-level
  frame kinds may be discarded by endpoint clients outright.
- A gateway forwards unknowns, it does not filter. Retained raw JSON is
  re-emitted structurally unchanged (key order is not significant)
  except for the session-id rewrite, which the top-level `session`
  convention (section 5.3) makes possible without understanding the
  frame. An unknown frame with no `session` field is host-scoped and
  forwarded as is.
- Strictness belongs to the effect owner, not every HTTP hop. A gateway
  keeps per-session methods, queries, and body bytes opaque and lets the
  destination host validate them. Its create route rewrites only `host`,
  a directory row merge rewrites only `id`, `host`, and `unreachable`,
  and a host's refusal travels back intact apart from the session-id
  rewrite. Gateway-owned commands such as enrollment are strict at the
  gateway.
- A peer does not advertise which endpoints it serves. A client attempts
  a feature's route and, when the peer answers 404 `unknown_endpoint`,
  shows the user a clear notice that this host lacks the feature. It
  does not hide or disable features up front. The answer comes from
  whoever owns the route, so it holds the same for a host reached
  directly and one reached through a gateway.

### 5.11 Securing the control port

An attached client can run arbitrary commands through the agent, so the
control port is remote code execution. The protocol itself is
credential-free, protection is layered around it:

- **Bind discipline.** Hosts and gateways bind loopback or a tailnet
  interface address, never a public interface. The bare `--listen`
  default is loopback.
- **Tailnet policy.** The deployment restricts the control port to the
  owner's devices with a tailnet grant, and grants the aj control
  capability to the identities that may connect.
- **Identity gate.** Configured per process with `--auth
  <local|tailscale|open>` or `AJ_AUTH` (flag wins). `local` (default)
  accepts loopback peers only, and serving a non-loopback address in
  `local` mode refuses to start rather than serving unauthenticated.
  `tailscale` verifies every connection's peer against the local
  tailscale daemon (a whois lookup on the remote address) and accepts it
  only when the lookup resolves and the peer's login is in the allowlist
  or the peer carries the capability
  `github.com/aljoscha/aj/cap/control` granted in the tailnet policy.
  The allowlist is given with repeatable `--allow <login>` or
  comma-separated `AJ_ALLOW`, where a login is the tailnet login name
  exactly as whois reports it (e.g. `alice@github`). Tagged nodes have
  no login and are accepted only via the capability. `open` accepts
  everyone and belongs only to a network that is private by
  construction. Rejections are 403 `forbidden` with a message that does
  not say why, and every accepted connection is logged with its resolved
  identity. The gate runs before routing, so an unauthorized peer cannot
  probe which endpoints exist.

### 5.12 Host credentials

`/v1/sessions/{id}/credentials` addresses the credential store of the
session's owning host, so a gateway routes it like any session request. The
session is only an address: the host checks it exists and neither opens it
nor takes its lock.

- `GET` returns `CredentialOverview`: the host's OAuth providers (id and
  display name), one safe status row per provider account (`provider_id`,
  `provider_name`, optional label, default and configured flags, summary,
  optional detail), and a `stored` map from provider id to
  `{default, accounts:[labels...]}`, where the empty label is the unnamed
  account. No keys or tokens are returned and the read never refreshes
  anything. `provider_name` follows the
  usage report naming and empty-string compatibility rules (section 5.7).
  The summary describes
  method/source without repeating the provider name. A runtime override has
  its own API-key row and does not hide stored accounts.
  Rows are sorted by provider ID and account label, with the runtime override
  before stored credentials for that provider.
- `POST` takes one `CredentialMutation`, tagged by `action`:
  `store {provider, target, credentials}`, `logout {provider,
  account_label}`, `set_default {provider, account_label}`,
  `logout_with_new_default {provider, account_label, new_default}`, or `logout_all {provider, expected_accounts}`. Unknown
  fields are refused before anything is written. The host applies the store's
  own exact-label and lock-time checks. The answer is tagged by
  `outcome`: `applied`, `removing_default {provider, account_label}` (the
  frontend offers a replacement default or removal of the whole set), or
  `failed {code, message}`.

Login is the client's work up to the last step. The browser is where the user
sits, so the client runs the provider's OAuth flow itself, exactly as a local
run does, and then sends the finished credentials as a `store` mutation. Its
`target` is `{kind:"new", label}` or `{kind:"replace", label}`. For `new`,
`null` is a provider's first login, stored as the unnamed account and refused
if the provider gained a credential meanwhile, and a string adds that account.
For `replace`, the string names the exact account, with `""` for the unnamed
account. A duplicate label is refused on the client before the browser opens. Cancelling during
authorization stores nothing anywhere. A transport failure after the store
request left is an uncertain write: the client says so and never retries on
its own.

## 6. The gateway

### 6.1 Aggregation

The gateway keeps one **control connection** per enrolled host (its
`/v1/events` stream without attachments) and maintains the merged
directory from it: namespaced ids, merged `list` frames, `unreachable`
marking. Client event streams are **spliced**: for each attached session
the gateway opens the upstream stream with the client's own cursor and
`list=none`, since its directory comes from the control connection, and
forwards frames with ids rewritten. It holds no entries and no cursors
of its own. Commands and reads are proxied to the owning host
with method, query, and body carried unread. A proxied request to an
unreachable owning host is 503 `host_unreachable`.

A client stream's response head never waits on a host. Each host's
sessions are served on their own: the gateway dials that host's
upstream, bounded by its upstream timeout, while the other hosts are
served, and every named session gets its block or an `error` frame. A
session whose host cannot be reached gets `host_unreachable`: the
gateway holds no link to the host, or the dial failed, timed out, or
was refused. One hung host therefore delays and fails nothing but its
own sessions.

`reset` is emitted for exactly the sessions a client attached on a
host, when continuity for them breaks: the upstream ended (including
one that fell silent mid-block), the gateway's link to the host came
back after being down, or the host was withdrawn. After a
`host_unreachable` the next reading of that host as reachable is its
return. The gateway writes every frame about one host's sessions on a
client stream from one place, into that stream's FIFO queue, so a
`host_unreachable` always precedes the `reset` announcing that host's
return. The gateway never re-opens an upstream attachment itself, since
only the client has a current cursor. While the link is down the host's
rows are marked `unreachable`. Removing an enrollment closes the
upstream connections, removes the host's sessions from the merged list,
and ends its splices with `reset`, including one still dialing. The
client's re-attach is then refused per session with `unknown_session`,
its stream and other hosts' sessions untouched.

Typed upstream requests share a gateway-owned HTTP connection pool. Idle
pooled connections may remain until ordinary pool eviction after withdrawal,
but do not keep a subscription or reconnect a withdrawn host. Request and
stream deadlines are unchanged by pooling. The bounded forwarding transport
is separate from the transport for long-lived event streams.

A gateway's `list` frames and `GET /v1/sessions` carry the enrolled
hosts beside the rows in `hosts`: `{id?, address?, name?,
working_directory?, unreachable}`. A host is named by exactly one of
`id` and `address`, `address` only while the gateway has never learned
the id, since it invents none. `name` and `working_directory` come from
the host's latest hello. A client renders an unreachable host it holds
no rows for as an empty group, labelled by name, else id, else address.

The gateway stores no session rows across a restart, only learned host
ids and names: a host that is down when the gateway comes back has no
rows, and its `hosts` entry is the signal. A different id at an enrolled
address is resolved per enrollment kind. A **configured** enrollment
names an address, so a new id is a withdrawal of the old identity
followed by fresh contact: `reset` for its attached sessions, its rows
leave, and the state file adopts the new id before it is published. A
**dynamic** enrollment names the host it shook hands with, so a
different id is refused and the error says to withdraw and re-enroll.

Flow control on a client stream is section 5.9's with the gateway as the
server: the attach block is paced by not reading the upstream connection
until the client reads.

Enrollment routes, strict at the gateway (section 5.10):

| Route | Body | Semantics |
|---|---|---|
| `GET /v1/hosts` | | `{hosts: [{id?, address, source, connected, sessions, error?}]}`. `source` is `config` or `dynamic`. |
| `POST /v1/hosts` | `{address}`, `<host>:<port>` or an `http(s)://` URL | Enroll a host dynamically. Completes a checked hello before adding or recording it. Answers 200 with the host's row. 409 `already_enrolled` for an address already enrolled, 409 `duplicate_host` for an id another enrollment holds, 409 `unusable_host_id` for an id that cannot namespace sessions. |
| `DELETE /v1/hosts/{id}` | | Withdraw a dynamic enrollment. 204. 404 `unknown_host`, 409 `static_host` for a configured host, which is removed from the file instead. |

Static host addresses come from the config file (`--config <file>`,
default `~/.aj/gateway.toml`, which need not exist). Dynamic enrollments
and the gateway's own id live under `~/.aj/gateway/`. An unreachable or
incompatible hello leaves a configured or remembered enrollment in place
but disconnected: nothing is marked connected, published as reachable,
or routed to until a checked hello succeeds.

### 6.2 Process supervision

Reference systemd units for `aj serve` and `aj gateway` ship in
`deploy/`, and aj does not install them. 6161 is the control-port
convention, and a host is configured entirely by `--listen`, `--auth`,
`--allow`, `--name` and their environment equivalents.

These options are available on local interactive launches, `continue`, and
`serve`. `gateway` accepts `--listen`, `--auth`, and `--allow`, but not
`--name`. `connect` accepts session-creation options (`--model-api`,
`--model-url`, `--model-name`, `--account`, `--default-account`, `--speed`,
`--thinking`, `--tag`, and `--env`), not server options. `--api-key` is
local-only. `continue` also accepts `--env` for later in-TUI creates,
but not `--tag`: it only opens an existing session. Utility commands
accept none of these options. Shared options may precede or follow the
relevant subcommand.

## 7. Session settings follow the creator

The host supplies the environment (workspace, skills, keys, catalog,
tool availability), but the model, thinking effort, thinking display,
speed, and verbosity of a session belong to whoever creates it, per
axis, where the creator stated a value through a CLI flag, an
environment variable, or an entry written in the client's config file. A
built-in fallback is not a preference and does not travel. The create
command sends only stated axes, and stated axes are strict: a value the
host's model cannot serve fails the create with an error naming the
supported values, except for speed's explicit model-specific fallback below. A stated model
must be servable by the host (present in its catalog, with credentials).
Unstated axes are the host's to default, model-aware: its own configured
default when the chosen model supports it, otherwise a supported value.
After creation the settings command mutates the axes, from any client,
as peers, with host-owned model resolution. Model edits preserve the current
effort, and the next inference validates the combination. Thinking display is an inference
setting because it changes what the provider is asked to emit.

Oracle is an advisory child with its own model, thinking effort, and verbosity.
Its `oracle_*` settings use the same vocabularies and precedence as main's
settings, with independent built-in, user, and project defaults. Speed is one
shared preference for the main agent and Oracle, not an `oracle_*` setting. An
Oracle model selection requires both `api` and `name` and may include a URL
override. There is no partial model selection or follow-main mode. Oracle
thinking accepts `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, and `max`.
For verbosity, `default` uses the selected model's catalog default, then the
server default, gated by `supports_verbosity`. Explicit verbosity overrides
the catalog default. Settings and session entries keep `default` unresolved
so model changes follow their own catalog defaults, without live catalog
discovery. Oracle uses its own model's default, not main's value.

Speed supports `standard`, `fast`, `ultrafast`, `flex`, and model-advertised
named identifiers. `default` leaves the choice to each model's advertised
catalog default. Explicit `standard` requests ordinary processing even if a
provider project or catalog defaults to a premium mode. Supported choices and
available prices travel with model metadata. A selected preference is retained
in the session's entries, while each model independently resolves unsupported
modes to standard speed. The host reports fallback notices. Catalog support
does not guarantee account eligibility, and a server rejection is surfaced
rather than retried at a different price. Flex does not trigger an automatic
fallback to standard capacity.

A speed edit targeting the main agent applies to both it and Oracle.
An edit targeting a promptable child records a thread-local override. Speed
changes apply at the next turn, not to in-flight requests. `oracle_speed` is
not accepted in create, settings, or fork requests. Historical Oracle
speed records remain readable but do not override the shared preference.

Oracle calls use the same inputs and delivery modes as the `agent` tool. Calls
block by default. With `run_in_background: true`, the tool returns the task id
immediately and the report arrives as a task notification. Background
Oracle children use ordinary task cancellation and shutdown ownership.

A creator sends only stated Oracle choices. The host resolves omitted choices
from its Oracle defaults and defaults unstated effort against the selected
Oracle model. Explicit creation and fork choices are validated together.
Both roles obtain a complete model selection from their effective configuration.
Changing only a provider or URL leaves the other components unchanged. A connected
creator sends the complete selection when any model component was stated. With
none stated, the host uses its own defaults. An unavailable configured model is
an error, never a request to pick another catalog entry. Attaching to an existing
session does not validate the client's model defaults against the host catalog.

After creation, each model or inference edit uses the same per-axis application
path as main. A model edit does not require changing the saved effort first.
The next inference validates that model/effort combination.

Oracle settings belong to the addressed thread. Opening it starts from Oracle's effective
configuration, then stored axes replace those defaults. A fork restores only
settings recorded through the fork point over the project's defaults, then
applies explicit overrides. Neither model uses later source settings. The
named entry must belong to the source history, even for a before request.
Unrecorded historical axes remain unknown in session-info and thread
metadata. Live selectors use `oracle_settings`
from state frames, while selectors for a fork draft use only historical metadata.
Each main turn captures its Oracle bundle at turn start. Edits during that turn
apply to consultations in the next main turn. Edits to the main agent's
model, effort and verbosity never change Oracle's choices. Speed edits
apply to both roles, and a retained child keeps its own bundle. Live
selectors change only the addressed thread.
Settings-window edits also save the chosen default on the host, whether the
client is local or connected. Explicit model saves record both provider and name,
including a selection equal to the built-in default. Endpoint defaults, like
main's `model_url`, take effect on host restart.

The main agent and Oracle both require resolvable model defaults. Invalid model or endpoint
configuration fails startup for either one. Both restore recorded settings over
their configured defaults using the same rules. If a recorded model is no longer
available, restoration retains that agent's current resolved model and reports
the fallback.

Credentials resolve lazily for both models. Known missing credentials for a
separate Oracle provider are reported against the host's store during attach.
Login takes effect without opening the session again. A failed
consultation returns a tool error through the ordinary child lifecycle.

A sub-agent's spawn entry carries `tool_name`, the originating tool. The transcript identifies Oracle
children as `agent(oracle) N`, as does the agent view, where the origin is
also searchable. An absent or empty origin remains an ordinary `agent N`, as
does the `agent` tool.

It also carries `call_id`, the id of the parent's tool call that spawned the
sub-agent. The field is optional, and a receiver treats an absent `call_id`
as unknown. A host that opens a session uses it to answer a spawning call
the last host left without a result: with the sub-agent's report when its
run ended, and otherwise with a non-error placeholder saying the assignment
is outstanding, must not be delegated again, and will report by task
notification. Restart queues no separate outstanding-assignment reminder and
sends no premature terminal parent notice. A run is unfinished when it has no
end record and its agent's turn is working or stopped. Recovery stores
nothing for an idle child. Repeated recovery
does not duplicate results, end records or notifications.
A call whose spawn entry names no `call_id` gets the generic interrupted
result.

Creation may also supply `settings.account: {name: ...}` for the initial
provider. An absent or null outer `account` leaves the choice unchanged.
An object with absent or null `name` explicitly resets to Provider default,
`{name: ""}` pins the unnamed account, and `{name: "label"}` pins that exact
provider-local label. Unknown nested fields are rejected. This choice is
validated by the host with the other creation settings before minting.
After creation, selection uses the account route rather than the inference
settings route. Account choices are thread-scoped and provider-local,
never changes to config or auth-store defaults. There is no account footer
field and no new config setting. Login, logout, and auth default management
change the host's store through the credentials route (section 5.12). The
account route carries selection and non-secret account metadata only.

The thread environment overlay is separate from inference settings. Any
client can read or edit it after creation through the environment routes
(section 5.6 and 5.7). An edit changes only the addressed thread,
never the host process environment or config files. Keys must be nonempty
and contain neither `=` nor NUL, and values must not contain NUL. Unknown
request fields are refused before mutation. Removal exposes any inherited
process value rather than masking it. The environment read reports only
entries remaining in the overlay.

The optional top-level `env` on `CreateSessionRequest` supplies the initial
thread environment. It is separate from inference `SettingsOverrides` and is
validated before minting. Absence records no overlay, and an explicit empty
map records an empty overlay. `--env KEY=VALUE` supplies this map to every
create the invocation performs, including connected in-TUI new sessions.
Attaching or continuing does not apply the launch map to an existing session.

A current-protocol receiver that lacks the field refuses it before minting under
the closed-schema rule (section 5.10). The client surfaces the refusal and
never retries with env removed. Mismatched protocol versions are refused at hello.
The ordinary successful create response needs no env echo or proof exchange.
Gateways forward the map to the owning host without interpreting it.

## 8. Client

### 8.1 Connect mode

`aj connect <url>` runs the TUI against a host or a gateway.

Session selection asks for one of three things:

- Bare `aj connect <url>` and local `aj continue` resume the most recently
  active user thread in the startup project. Both skip archived threads
  and archived sessions. If none qualifies, connect suggests `--new`
  and continue suggests `aj`.
- `aj connect <url> <id> [input...]` accepts a thread UUID, an unambiguous
  suffix or a session ID. Resolution uses the fresh directory returned for
  the request, including through a gateway. A session ID opens its default
  thread. Explicit selection ignores archive flags. Launch input follows the ID.
- `aj connect <url> --new [input...]` creates a session. Under `--new`
  every positional after the url is launch input.

Explicit `--model-api`, `--model-name`, `--model-url`, `--thinking`,
`--speed`, `--account`, and `--default-account` select settings for a new
session only. They require `connect --new` in remote mode and are accepted
on either side of the subcommand. Bare connect rejects these flags before
contacting the host. Environment and config values remain creation defaults,
not explicit flags, and do not change an attached session.
`--api-key` is local-only and is rejected on connect. Credentials are
configured on the host.

Local new sessions accept the same settings flags, including `--api-key`.
Explicit settings flags are rejected on `continue`, `serve`, `gateway`, and
utility subcommands.

`--tag <label>` names the original thread a run creates. `--host <id>` names the
host a create through a multi-host gateway is for (section 5.6): an id,
or a prefix only one host answers to, resolved client-side. A value that
fits none or several is refused with the candidates listed. A run that
attaches instead of creating reports that `--host` and `--tag` had nothing
to point at.

Everything the local TUI does with a session works over the wire, through
the commands and reads of sections 5.6, 5.7 and 5.12. An action the peer
does not support shows a notice (section 5.10) and never silently does
nothing. A client never falls back to its own config, credentials or
session store for something that belongs to the host. The prompt recall
ring holds this run's own submissions only.

On opening, the TUI lays out the recent history before showing it. If
collapsed activity leaves the viewport short, it shows `Loading session…`
while fetching older pages until the viewport fills or history ends. A
failed read reveals the loaded portion with a notice. Pages that add no
visible height grow the next request, bounded by the host's page limit.
Once shown, the transcript stays visible while paging, including the usual
near-top prefetch. Local and remote sessions use the same presentation.

On exit, the client prints the focused session's id and an
`aj connect <url> <session>` command using the connected endpoint and the
complete id, including its host prefix through a gateway. A URL with
userinfo, query parameters, fragments, or control characters is replaced
by `"$AJ_CONNECT_URL"`, with an instruction to set it.

Images are prepared on the client and sent as bytes in the prompt's
`content`. The host never opens a client's path. Hosts and gateways accept
request bodies up to 32 MiB, including JSON and base64 overhead.

Login runs the OAuth flow on the client and stores the result on the host
(section 5.12). A store, logout or reset request whose answer is lost is
reported as unconfirmed and is never retried automatically.

Reads that belong to a user gesture (thread listings, prompt history,
provider usage, environment values) are requested when the user opens the
view, never by directory enumeration or the sidebar.

Connection state (connected, reconnecting, catching up) is shown in the
footer.

### 8.2 The sidebar

Each session's sidebar row opens its default thread. Other user threads
appear indented below it with abbreviated UUIDs and optional tags.
As in Thread tree, each parent precedes its descendants. Siblings follow
fork position, with creation order breaking ties. Each row has its own
working and unseen-output indicators.
Renaming a row edits that thread's tag. A visible fork keeps the session
row visible for context even when that row would otherwise be archived or
capped. Fork-from-message stays in the transcript, where the user chooses
the point to diverge. The `thread fork` command instead prepares an empty
prompt after the last completed main assistant reply in loaded history.
The point is fixed when the command runs, even if another reply finishes
before submission.

- **The attach set is retention.** Attached background threads receive live
  frames over the same stream. Changing focus swaps views and never changes
  a host runtime. A listed thread need not have a loaded transcript or agent.
- **Background attachment is a bounded working set.** Least recently focused
  threads leave first. The focused thread is never detached. Each user
  thread keeps its own writer until its runtime retires.
- **Archived threads leave the set**, except the focused thread. Archiving
  one thread does not archive siblings or stop work. When an archive removes a
  background subscription, the client reopens the stream with the remaining
  threads. Revealing archived rows is client state.
- **Navigation and forking are allowed while work runs.** An environment
  change still requires its owning thread to be idle.
- **Rows stay in stable order.** Activity changes status, not the location
  of a row the user is about to select.
- **Creation through a multi-host gateway names the host explicitly.**

A host header reads its name, else its ID, else its address. Labels are never
addresses. A conflicting thread writer is reported on attachment, with holder
details when available, rather than guessed from directory state.

## 9. Testing

A client that connects mid-session or reconnects after drops must converge
on the same transcript as an uninterrupted client, for everything that is
derived from entries. This includes transcript content and identity,
sub-agent status and reports, tasks, inputs, settings, usage and lifecycle.
Wall-clock timings and client-local view choices need not agree.

Exercise that promise through the real host and HTTP client, including
seeded disconnects and cursor-based reattachment. Keep independent expected
transcript outcomes so two equally broken clients cannot satisfy a
comparison.

A disconnected client cannot recover a reliable-transient notice whose only
delivery happened while it was away (section 5.4), or unfinished streaming
text. Recovery comparisons exclude those, but keep every row an entry backs.

## 10. Accepted limits

- A background sub-agent's nested tool activity that crosses a page
  boundary can show as two cells.
- What a compaction left is estimated by the client from the entries it
  holds, which may not reach back to the first entry an older compaction
  kept.
- `list` frames are cumulative over the whole store (about 60 KB at 400
  sessions). Debouncing bounds the rate, not the size.
- Older hosts left sub-agent runs without an end record on idle threads.
  An open reads such a run as over and stores nothing for it. Current hosts
  commit the successful response, idle turn, run end, and any parent
  notification together. A late cancellation does not rewrite that outcome.
  The parent's outer tool result is separate, because a Code Mode script
  can transform the child report before returning.
