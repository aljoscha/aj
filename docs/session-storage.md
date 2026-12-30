# Session storage

[Principles](principles.md) states the rules. This page says where sessions
are stored and what an operator needs to know.

Sessions live in one SQLite database, `~/.aj/sessions.sqlite3`. Project
listings and implicit resume stay local to the startup project. A host
resolves explicit IDs across the store and takes the addressed thread’s
writer lock before recovery or mutation.

Sessions, threads and entries use canonical UUIDv7 strings outside SQLite. A pending input or
message carries the ID of the entry it becomes. Provider response IDs are
separate. UUID timestamps give new sessions their UTC sidebar time. Neither
timestamps nor UUID order determine conversation history.

## JSONL import and export

Only sessions in SQLite appear in listings and can be resumed or exported.
An old JSONL file in `~/.aj/sessions/` is a migration source, not a session.
Use `aj migrate-session --all --dry-run` to check every project before
migrating. Migration leaves the files and their sidecars untouched.

Outside explicit exports, AJ never writes a session file or its sidecars.
Thread labels and session/thread archive markers live in the database.
Editing stored metadata requires no thread runtime. The session display label
is the default thread's label, not a separate stored name. The one exception is
`aj compact-sessions --write`, which rewrites legacy entry-only files before
they are imported. It does not rewrite versioned exports.
Do not continue an imported session's file with an older AJ binary.

```sh
aj migrate-session SESSION_ID [--dry-run]   # import without opening
aj migrate-session --all [--dry-run]        # every project
aj export-session SESSION_ID exported/
aj import-session exported/SESSION_ID.jsonl
```

`migrate-session` takes the session lock, then checks the project and filename
stem. A migration record or a session under that name means already imported.
It does not compare contents. The same stem in another project is independent.
A renamed file is a new source. Dry runs use the same check without claiming a
lock or upgrading the database.
`--all` continues past failures and exits nonzero if there was one.

Migration accepts a complete final entry without a newline and ignores an
incomplete final entry. For duplicate entry IDs it keeps the first. A
malformed line, a parent link that names no earlier entry or an unreadable
sidecar refuses the import. `import-session` also refuses an interrupted
final line and an ID the project already uses.

`export-session` accepts a session UUID from any project in the store.
It writes one self-contained `ID.jsonl` and refuses to replace an existing
file. It reads a consistent SQLite snapshot. The first line is a JSON header
with `format: "aj-session"`, `version: 4`, `session`, `entry_count`,
`annotations: {archived}` and `threads`. The entry count detects a file
cut short between complete records. Threads are listed in creation order, each with its UUID as `id`,
`kind` (`main` or `sub`), optional `agent`, optional `parent` pair
`[thread_id, entry_position]`, `tag` and `archived`. Entry positions are
one-based positions in the file's entry records, even if deletion left gaps
in the database sequence numbers. Each following line is
`{"thread": thread_id, "entry": LogEntry}` in causal order. Every record ends
with a newline. No sidecars are needed.

Version 4 preserves session, thread and entry identities. Renaming a file
does not create a copy. Import rejects an identity already present in the
destination store and commits no partial history. Threads with
`history_only: true` remain ancestors, not selectable conversations.
Version 3 already preserved thread UUIDs but could contain older session and
entry IDs. Import replaces those older IDs and rewrites references.
Versions 1 and 2 have file-local integer thread IDs. AJ assigns new UUIDs
to those threads on import. In every version, a user thread can fork only
from another user thread, never from a sub-agent.

Import preserves entry IDs, order within each user thread and its sub-agents, exact
thread ownership, ancestry, empty threads, labels and archive flags. Invalid or unsupported new-format files fail atomically, without
falling back to legacy thread reconstruction. Plain entry JSONL files with
optional `meta/ID.tag` and `meta/ID.archived` sidecars still import. The legacy
and versioned formats both require a user thread. Sub-agent-only histories
are refused without storing the session. An empty entry-only file has nothing to import. The legacy
tag becomes the original thread's tag. Older versioned files may contain
`annotations.tag`: it becomes the original thread's tag, taking precedence
over a conflicting hidden thread name. Without it, that thread keeps its
own tag. The source file remains unchanged.

This is history interchange, not a backup or queue transfer. Pending prompts,
undelivered notifications, live execution state and task records are silently
omitted, even when work is waiting. Their threads are retained. Imported
threads start idle. Import never replays tools. External tool-output files
are not copied. Entry contents, including recorded environment values, are
preserved as this build reads them.

## Search

The database holds a full-text index, the FTS5 table `entry_text`, over the
text of user and assistant messages on every thread. Reasoning, tool calls and
tool output are not in it. An entry is indexed in the commit that stores it.

AJ itself does not read the index. It is there for tools and agents that open
the database read-only and query it:

```sql
SELECT hex(s.id), hex(e.thread), e.seq, snippet(entry_text, 0, '[', ']', '…', 32)
FROM entry_text t
JOIN entries e ON e.thread = t.thread AND e.seq = t.seq
JOIN threads th ON th.id = e.thread
JOIN sessions s ON s.id = th.session
WHERE entry_text MATCH 'atomic completion' ORDER BY t.rank LIMIT 20;
```

The index is not searched by the session picker or prompt history, and a
JSONL session that is not imported yet is not in it.

## Schema changes

The schema version is counted in `PRAGMA user_version`. The first process to
open the database applies the migrations it lacks.

Schema 015 stores the working directory on each user thread. A new root
records its directory with its first durable action. Forks inherit the
directory of the user thread they continue. Sub-agents run in the directory
of their owning user thread. Resuming a thread whose directory is missing
fails before starting an agent. Older threads adopt the local directory on
first resume in their project. Legacy migration does not assign the
invoking directory to migrated threads. A read does not set it.

The directory is local execution state. Export omits it and import sets the
destination directory for every user thread. Absolute paths in historical
messages and frozen prompts remain unchanged.

Run only one AJ process during the identity upgrade. Stop other hosts first.
Schema 014 stores all UUID keys as standard 16-byte blobs. It rewrites
entry links within each conversation, including compaction references,
without changing message bodies, provider IDs or task records. It preserves
the row IDs used by the search index and the order of pending inputs. The
session identity is now the primary key. There is no separate session name.

Schema 013 replaces old session names with UUIDv7s. It keeps existing unique
UUIDv7s and the creation time encoded in old timestamp names. Thread ownership
and migration records stay intact. The upgrade does not hand off locks or
check for old processes. Afterward the usual writer lock uses the new ID.

Schema 012 uses 16-byte UUIDv7 keys for threads. It rewrites parent links,
entry ownership, the search index, pending work and task owners together.
The first dated entry supplies the time when available. Threads keep their
creation order in a separate ordinal. A UUID never selects the original
thread by sorting first.

Schema 011 records each legacy migration by project and original filename
stem in the same transaction as the import. The record survives deletion and
cannot resolve a session. Older stores had no separate record, so the upgrade
records every session name present at upgrade time. It cannot infer names of
sessions deleted before the upgrade.

Schema 010 removes the publication positions used in schema 009. Each
user thread and its sub-agents share a sequence. A fork starts its own sequence.
An entry is addressed by `(thread, seq)`. The fork point is the parent's
address. A thread with no entries has a zero tip, even if it has a parent.
The index and fork anchors use these native sequences, not wire cursors.
The session directory derives activity from the threads.

An addressed thread's timeline contains the frozen ancestor prefixes and
the thread's own growing sequence. Opening it does not load sibling history
or pending work. Schema 016 indexes sub-agent edges for this lookup. Each
journal publishes only its own writer's commits. All subscribers receive
the same entries and announcements.

Schema 017 indexes user prompts by thread and sequence. The switcher
counts each thread's own prompts from that index and reads only as far
as its first nonempty prompt, falling back to a goal. One SQLite snapshot
supplies the directory and previews. Periodic status updates use the
cached directory and live runtimes, without reading or sending prompts.

A session export reads a separate snapshot of all threads. No export or
reader can rely on the relative order of independent forks. Export keeps
parents before children and translates anchors to file positions. Entry
IDs are unique across the store.

Schema 008 moves task allocation to the owning user thread and records commands
on their originating threads. Migration seeds existing user threads from
the former session counter, including IDs of tasks that already ended.

Schema 007 keys pending inputs and notifications by their destination
thread and entry ID. Migration preserves queue order. Editing, withdrawing
or delivering an item affects only its destination thread.

Schema 005 transfers the old session label to its original thread, then
removes the session label column. The previously visible session name takes
precedence over a conflicting hidden original-thread name. Without a session
name, the original thread keeps its own. Other thread labels and all archive
flags are retained. Imports of older exports use the same precedence rule.
Legacy sub-agent
roots keep their labels on the original root. A tagged session without any
thread receives an empty user thread to carry its name.

These databases are refused:

- One from a newer build.
- One whose applied migrations differ in text from this build's. A build of
  another branch, or a development build of this one, wrote it.
- A `-wal` or `-shm` file without its database, because SQLite would replay
  it into a new one.

To recover, stop every `aj` process, then move the database aside together
with its `-wal` and `-shm` files. `aj doctor` reports these conditions,
`integrity_check` findings and foreign-key violations, and lists every
task record with whether its process still runs. It changes nothing.

## Turn state

Each thread stores the state of its agent's turn. It is one of three:

- **Idle.** No turn runs.
- **Working.** A turn runs. The turn's first entry stores this.
- **Stopped.** No turn runs and the agent waits for the user. The user
  cancelled its turn, a compaction of its context failed, or its run as a
  sub-agent ended failed. A host ending does not itself fail a child run.

The state changes in the commit of the entry that changes it, where there is
one: a prompt, the last message of a turn, the aborted message of a
cancelled turn, the record of a failed compaction, the end of a sub-agent's
run. A successful sub-agent's final response, idle turn, run-end record, and
parent notification (when used) commit together. Later turns on that child
store their responses without ending or reporting the run again. A late kill
cannot replace a committed successful outcome. A run that fails ends in one
commit too: its end record, the stopped turn and the parent notification. So
an idle sub-agent has no open run. Older sessions hold runs without an end
record on idle threads, and those are over. A turn that
ends without such an entry, one cancelled while a tool ran for example,
has its end stored by its agent in a commit of its own.

A thread found working while no host runs its turn was cut short by a host
that ended. An open reads it as interrupted and leaves it stored as working,
so every later open reads the same until a turn starts there. The thread
directory derives `has_open_turn` from the main agent's stored working turn
or a working child it owns. The host can list threads across projects without
opening runtimes or settling unfinished work. A live host must distinguish
its active turns from interruption. A stopped turn is not an open turn.

A cancelled turn that waits for a sub-agent cancels it first, so the
sub-agent's thread is closed by its own cancelled turn. A turn of a living
host that ends without cancelling it, by a panic for example, leaves the
sub-agent's run unfinished. The live host closes that abandoned call's run
once its caller is gone. Host shutdown instead preserves unfinished runs
([sub-agent steering](subagent-steering-spec.md), sections 2 and 4).

An agent that is stopped or interrupted waits for the user. Inputs and task
notifications for it are accepted and stored as always, and nothing starts a
turn for it by itself: not a task that ends, not an input that waits, not a
goal. The user ends the wait with a prompt, with `continue`, or by resuming
the goal. Thread continue resumes every interrupted agent on the selected
user thread, including initial foreground and background child runs, but not
finished or explicitly stopped children. Continue still explicitly resumes
a cancelled main-agent turn. A prompt can start a stopped child.
The turn that starts then takes everything that waited. The wait is stored
with the thread, so it holds across hosts.

## Permanent deletion

Archive hides a thread. Delete removes its continuation. Deleting a session
or its last thread removes the whole session from SQLite. Neither operation
touches JSONL files or their sidecars. Repeating migration of a recorded
source will not restore it. Use `import-session` to restore a file deliberately.

Deletion previews count threads, entries and child transcripts that will
disappear. Confirmation names the same target and revision. The host holds
the target writer lock, or all surviving thread locks for session deletion.
It checks that the targets are idle and have no recorded background commands. It checks the preview
again inside the write transaction. Confirmed deletion includes pending
inputs and the search index. It does not erase backups, editor recall or
free pages in SQLite.

Every surviving user thread, archived or not, keeps its ancestors up to its
fork points. A deleted ancestor supplies only history. It cannot be selected,
run or named. A surviving spawn anchor keeps the child’s transcript up to the fork,
not its pending work if its owner was deleted. Deleting the last dependent
reclaims that history too. Reopen defaults to the first surviving user thread in
creation order. Stored sequence numbers may have gaps. New entries advance
their owning user thread’s clock, and new threads never reuse deleted addresses.

## Thread ownership

History ancestry and execution ownership are separate. A sub-agent's stored
thread points to the user thread that spawned it. Only that user thread owns
its execution, pending inputs and unfinished assignments. A fork shares
entries by reference through the fork point. It neither controls the child
nor sees anything the child does later.

A child's final report is queued for its owning user thread in the same
transaction as the run's end, even if a client is viewing a different thread.
Recorded commands likewise deliver to the thread in their task row.
Continuing the owner delivers what waited there. A report cannot create a
fork draft or turn it into a stored thread.

A `SubAgentSpawn` with `inherit_context: true` also uses its immutable parent
anchor as the model-context endpoint. An absent or false flag starts fresh.
The model projection combines that frozen parent context with the child's own
messages. Owned-history reads, task recovery and accounting remain child-only.
Parent entries are not copied. Child compaction can retain original user entries
from that ancestry and records its checkpoint on the child's thread.

## Commit strength

SQLite runs in WAL mode with `synchronous=NORMAL`. A commit survives a crash
of the host. The newest commits can be lost when the machine loses power.

A write that finds the database locked by another connection has changed
nothing. It waits for the lock inside SQLite, on the thread that makes the
write, for up to five seconds: an entry, an input, a label change, a turn's
end, a task record, a task's end. A write still refused then fails the action
it was for: the turn ends
with an error, and the thread goes on. A turn's end is the exception: when
it is still refused, the thread runtime ends. Any other failed write of an
entry ends that runtime too. Reopen the thread to run it again. A failed
write that would have created the session ends nothing: it fails its action,
and the draft remains available for another prompt.

A task whose end is not saved is left to the next open.

An import and what an open settles wait the same five seconds and then
fail with nothing changed.

## Task output

Output files are not in the database. They live in `spill_dir` when it is
configured, and otherwise in `tasks` beside the database, which is
`~/.aj/tasks`. A host on another database uses the directory beside that one.

A task's output file stays when the task ends, because the task notification
tells the model to read it. Its exit file is removed once the end is saved.

Every open and every create of a session deletes the output and exit files
in that directory that were last written more than 30 days ago. The files of
a task that still has a record, in any session of the database, stay
whatever their age. Only files named `aj-bash-XXXXXX.log`, `.exit` and
`.exit.tmp` are deleted, so anything else kept in `spill_dir` is safe. The
sweep runs beside the open, which does not wait for it. A failed sweep is
logged and changes nothing else.

Deleting a session leaves its output files to the same sweep.
The directory has no size cap, and what a running task writes is not limited.

## What a host holds and reads

A host keeps no copy of a session's entries. Each agent holds its transcript.
Everything else is read from the store when it is wanted.

An open reads the main agent's model context and the settings, goal and
environment in force at the tip. If the thread has never been compacted,
its model context includes its full conversation history.

A client that attaches is sent what it shows, not the model context: a few
hundred recent entries and the state in force where that window starts.
It fetches older history in pages
([remote control](remote-control-spec.md), section 5).

Reading history, settings, environment or accounts does not start a runtime.
The session shortcut selects the default thread. Session totals and exports
read all threads in a separate snapshot. These reads take no writer lock and
settle no unfinished work. An interactive attachment or a command that
needs to run an agent opens the addressed thread.

A host caches the store’s session directory in memory. It reads the list
from the store when it starts, when a client asks for it, and when a client
opens a stream that carries it. That is one snapshot of all stored sessions,
with their labels and archive markers. A change another process made shows
at the next of those reads.

A client chooses the thread it displays. A runtime store handle is bound
to one user thread and never moves. Pending inputs, notifications and turn
state belong to that thread and its agents. A fork is a new user thread,
even at an existing thread's tip. Its first prompt or goal commits with it.
A fork starts unnamed and can be named after creation. Naming an original
thread draft creates nothing in the store.

Each user thread owns its writer and advisory lock. The original thread
keeps the lock claimed by its draft. Forks use their own UUIDs. An idle,
unattached stored thread can retire without closing a sibling. A later
open reconstructs it from storage. An unsaved draft cannot retire this way.

## What an open settles

Every exit of a host looks the same to the store, so there is one way back
in. A host that lets a thread go closes it for writing, cancels the
thread's tasks and releases its lock, without waiting for what it stops.
The closed thread refuses whatever that work still tries to write, so
nothing is written once another host can take the lock.

Opening a thread settles its own state, in this order:

1. A goal that was being pursued is paused. It is the first write, so
   nothing the open stores counts towards the goal's usage.
2. Unanswered tools receive interrupted error results in their own agents.
   Recorded background bash launches retain their task results. A lost
   foreground agent call for an unfinished run instead gets a non-error
   outstanding-assignment placeholder, not a terminal report. If the
   delegation belongs to an ancestor, the fork gets an error result instead.
   Settling the fork never changes the source thread.
3. Unfinished child runs and foreground assignments are preserved. No child
   is failed merely because its host ended. A run is unfinished when it
   has no end record and its agent's turn is working or stopped. The open
   stores nothing for an idle agent's run
   ([sub-agent steering](subagent-steering-spec.md), section 4).
4. A recorded task whose command ended unwatched has its task notification
   saved and its record removed
   ([background tasks](background-tasks-spec.md), section 7).

Each write is safe to repeat and to stop after, so a host that dies during
an open leaves a thread the next open settles to the same result. An open
starts no turn. Inputs and undelivered task notifications stay stored, and
their agent takes them at its next turn. Thread continue resumes all
interrupted agents owned by the selected user thread. Before inference, the parent
waits for preserved foreground assignments, including stopped children
that need a prompt or kill. Background assignments do not block it. Eventual
child reports are delivered once as task notifications committed atomically
with `SubAgentEnd`, not through lost calls. Code Mode cells remain lost.

A recorded task that is still running is watched again. When it ends, its
task notification is saved. It wakes its agent only if that agent is idle. An
agent whose turn was interrupted or that is stopped is not woken: the
notification waits with it for the user ("Turn state").

Task notifications store their full `body`, label and outcome. Model text is
derived at presentation time, never saved as another copy. The UI displays the
stored body. See [background tasks](background-tasks-spec.md), section 3, for
model presentation.
