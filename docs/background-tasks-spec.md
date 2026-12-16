# Background tasks

The model can run `bash` commands and sub-agents in the background. The tool
call returns at once with a task ID. The model can stop it with `task_stop`
and receives a task notification in its transcript when it ends. Command
output can be read from the returned file path with `read_file`. A task
notification that arrives while the owning agent is idle wakes it, unless
the agent waits for the user (section 4).

A background `bash` command is a process of its own. It outlives the host and
is found again by the next host that opens the session (section 7).

Code Mode cells use the same task IDs, but a terminal `wait` result replaces
the completion notification. See [Code Mode](code-mode.md).
The runner of `bash` commands is described in the module docs of
`src/aj-tools/src/tools/bash/detached.rs`.

## 1. Contract

1. A `run_in_background` parameter on `bash` and `agent` selects the mode.
   There are no separate background tools.
2. `task_stop` is the task-control tool. There is no task polling, list tool,
   or multi-task wait. IDs arrive in started results and task notifications.
3. A main thread and its sub-agents share one ID space for bash tasks,
   background agent runs and Code Mode cells. Forks allocate independently,
   even when they display the same historical calls. The store allocates
   and commits each ID before the task is registered or announced. IDs
   start at 1 and are shown as `#1`, `#2`. That main thread never reuses an
   ID, even across restarts. A refused allocation fails the background
   launch.
4. The tool result of the launching call is the "started" result. A command
   that dies right after launch surfaces through its task notification.
5. A task notification is always delivered, even when the model already
   read the output. It is stored like any other message. The model sees it
   as a user message wrapped in `<task-notification>`, which marks it as
   injected by the harness.
6. The output file holds the full command output. The model reads it in
   slices with `read_file`, using offsets to avoid repeating earlier output.
7. A task outlives the turn that started it. Cancelling a turn does not
   stop a task. A background `bash` command also outlives the host. A
   background agent turn stops with the host, but its unfinished run is
   preserved for Continue. A Code Mode cell is lost.
8. Sub-agents may start background `bash` tasks. Only the main agent can
   spawn agents, in the background or not.
9. A task’s completion notification goes to the agent that started it.
   The main agent may stop its own tasks and those of its sub-agents.
   Sub-agents may stop only their own tasks.
10. Task events (`TaskStart`, `TaskEnd`) are not stored. They carry the
    `call_id` of the launching tool call, so a client updates that call's
    cell in place.
11. A running task costs its host nothing ([principles](principles.md),
    "Cost"). The host waits for the task's end and reads no output until
    someone asks: `read_file`, `task_stop`, the task notification, or
    an open task viewer (section 6).

## 2. Tools

### 2.1 `bash` with `run_in_background: true`

- **Record first.** No command runs before its task record is saved
  ([principles](principles.md), "Work that outlives the host"). A refused
  record fails the call.
- **Files.** Output and exit files are named `aj-bash-XXXXXX.log` and
  `.exit` ([session storage](session-storage.md) says where). The output
  file stays for the model to read until it is 30 days old.
- **One stream.** Stdout and stderr share the output file in the order the
  command wrote them. Tails, byte totals and truncation markers are of the
  combined stream and are reported as stdout.
- **Exit status** is the shell's: a command killed by signal `N` ends with
  exit code `128 + N`.
- **Kill.** `SIGTERM` to the process group, then `SIGKILL` after 2 seconds.
- **Descendants.** The task ends when the command does. A process the
  command left behind keeps running. A double-forking daemon escapes the
  process group and therefore a kill.
- `timeout` is ignored. The task runs until it exits or is stopped.

The started result:

```
Started background task #3: cargo build --release
Output is being written to <output path>, read it with read_file
(supports offset/limit). You will be notified when it completes.
```

### 2.2 `agent` with `run_in_background: true`

The sub-agent is built and retained as in a blocking spawn, and its run
continues after the tool call returns. The tool result reads
`agent 2 started in background (task #5)` followed by the "you will be
notified" hint.

The task notification carries the sub-agent's report, or its error. A run
that completed has exit code 0 and one that failed has code 1.

`task_stop`, the picker's kill and a cancel aimed at that sub-agent stop the
run. Cancelling the parent's turn does not. The sub-agent shows as running
and the footer counts it.

### 2.3 `task_stop`

A stop may overlap a sequential tool call, so it is never blocked by the
work it controls.

**`task_stop { id }`** stops the task, waits up to 5 seconds for a terminal
status and returns the final status and output tail. Stopping a finished
task is not an error. A stopped sub-agent stays retained and can still be
prompted.

**Authorization.** A main agent can stop its own tasks and those owned
by its active or finished sub-agents. A task number from another main thread
does not identify a task here. Sub-agents can stop only their own
tasks. Ownership and notification routing do not change when
the main agent stops a task. The two refusals are error results:
`No background task with id {id}.` and
`Background task #{id} belongs to another agent.` Both append the caller's
own live task IDs so the model can correct itself. The picker lists and
kills tasks of any owner.

### 2.4 `bash` in the foreground

A foreground call waits for its command. What differs from a background
task:

- **No task.** The command has no task ID, no task events and no task
  notification, and nothing is stored for it. The tool result is its
  account: the output tail with the standard budgets and markers, and
  `Command failed with exit code: N` for a nonzero status.
- **It ends with the host**, however the host ends
  ([principles](principles.md), "Work that outlives the host"). A host
  that lets the session go signals the command and does not wait for it
  (section 5).
- **Files.** They are removed when the result is built. The output file
  stays when the result names it: as the full output of a truncated tail,
  or because a process the command left behind is still running, which the
  result says. A file that stays is deleted when it is 30 days old.
- **Timeout and cancel** stop the command: `SIGTERM` to the process group,
  then `SIGKILL` after 2 seconds.

## 3. Task notifications

For bash the body is the exit status, the final output tail and the output
path. For an agent it is the report. Bodies use the same budgets as bash
results.

```
<task-notification>
Background task #3 finished: cargo build --release — exit code 0
<output tail, if any>
Full output: <output path>
</task-notification>
```

The store and UI retain the full command. For model input, Bash recognises its
own completion header and uses the command's first line, capped at 200 UTF-8
bytes without splitting a code point, with ` …` when shortened. Status,
captured output and output-file paths stay intact. Unrecognised formats are
shown verbatim.

Presentation runs when preparing model input, including compaction and replay,
so changing the policy requires no rewrite of stored entries. The presenter is
independent of the executable tool catalog: disabling Bash does not change how
its stored notifications are presented. Spawned and resumed children inherit
their host's presenter.

Only the end of the output file is read, its last 100 KB, whatever the
command wrote. Lines before that part are not counted, so the truncation
marker of a longer output counts bytes:
`[Showing last 48.0KB of 2048.0MB of stdout. Full output at <path>]`.
A shorter output is read whole and its marker counts lines, as a
foreground call's always does.

A bash task whose process is gone without an exit status is reported lost,
with the output its file holds:

```
Background task #3 lost: cargo build --release — status unknown. Its process
is gone and left no exit status: it was killed, or the machine restarted.
```

The owning agent takes its task notifications at two points, in arrival
order:

1. **At the top of a turn**, before a new prompt is appended.
2. **After a tool batch**, before the next inference.

A task notification is never delivered between a tool call and its result.
A foreground tool call can run for any length of time, so the delay has no
bound. This is why the tool descriptions tell the model not to sleep in the
foreground.

## 4. Wake

An agent cannot start its own turns. The host starts a turn on an idle agent
that has a task notification or an input, at three points:

1. When a task ends, for the task's owner.
2. When a turn completes. A turn that failed with a fatal error is the
   exception: the work waits for `continue` or the next prompt.
3. When a sub-agent's run ends.

A busy owner is left alone. Its running turn takes the notification after
the next tool batch, or point 2 picks it up.

A wake turn is an ordinary turn. The user can cancel it, and it shows in the
spinner and footer. A sub-agent is woken in its own view, also after its run
ended. Nothing is passed on to the main agent.

An agent that waits for the user is not woken at any of these points. It
waits when the user cancelled its turn, when a host that ended cut its turn
short, when a compaction of its context failed
([compaction](compaction-spec.md), section 5), and, for a sub-agent, when its
run ended failed. Its task notifications and inputs are stored and wait. The
user's next prompt to it starts a turn that takes them. Session `continue`
resumes all interrupted agents on the selected branch, including initial
child runs, but does not resume finished or explicitly stopped children.
It also retains its explicit-resume behavior for a cancelled main-agent turn. The
wait is stored, so a task that ends after the session was opened again does
not wake such an agent either
([session storage](session-storage.md), "Turn state").

Forking does not transfer task or sub-agent ownership. A fork may show their
historical tool calls, but it does not resume their work or receive their
notifications. Those stay with the originating thread. Opening an existing
branch restores its own pending work. Selecting another branch does not stop
the owner or its tasks.

## 5. Cancellation and shutdown

A user's cancel (Ctrl+C on a turn, `task_stop`, the picker's kill) writes
its results: the aborted message, the cancelled tool results, the `killed`
task notification. Cancelling a turn leaves background tasks running. It
cancels a sub-agent that one of the turn's
tool calls waits for, which writes its own results first
([sub-agent steering](subagent-steering-spec.md), section 2). A background
sub-agent is a task and runs on.

Shutdown is not a cancel. It writes nothing, so it leaves what a host that
died leaves. At the end of a session, by a shutdown, an idle release or a
storage failure, the host closes the session for writing, cancels the task
tree and drops the task drivers, in that order. It waits for none of the
work it stops, and the session's lock is free as soon as that is done.
Nothing the stopped work still does is stored, because the session is
closed.

- A background `bash` task keeps running under its record. The next open
  takes it up (section 7).
- A foreground `bash` command is signalled: `SIGTERM` to the process
  group, then `SIGKILL` after 2 seconds. It may outlive the session's lock
  by that delay. Its call stays without a result, and the next open
  answers it as interrupted.
- A Code Mode cell ends. The next open delivers its loss (section 7).
- A background agent turn stops without a task notification. The next open
  preserves its unfinished run for Continue
  ([sub-agent steering](subagent-steering-spec.md), section 4).

The quit hint counts running work
([sub-agent steering](subagent-steering-spec.md), section 3.3). The bash
tasks among it keep running after the quit.

## 6. Client

- **Footer.** `2 agents, 1 task (Alt+A)`, each part shown only when nonzero.
  An agent-backed task counts as an agent, not as a task.
- **Picker.** The agent picker lists tasks below the agents. Confirming a
  task row opens a viewer with the command, a live status line and the
  scrollable output. `Ctrl+K` kills the selected running task in both.
- **Launch cell.** The bash cell of the launching call shows what the call
  returned and a badge with the task's status, which changes when the task
  ends. It shows no output.
- **Live output.** The viewer is the live view. While it is open it reads
  what the output file gained twice a second. Nothing reads the file for
  a client that has no viewer open.

A remote client behaves the same.

## 7. What an open does with tasks

An open starts no turn ([session storage](session-storage.md), "What an open
settles").

A `bash` call without a result that launched a recorded task is answered
`The command is still running, as background task #3: ...`. Other interrupted
tools receive error results in their own agents,
including foreground `bash`, whose command ended with the host. A lost
foreground agent call instead gets a non-error outstanding-assignment
placeholder ([sub-agent steering](subagent-steering-spec.md), section 4).

A recorded `bash` task, by its command:

| The command | The task |
|---|---|
| left an exit status | finished unwatched: its task notification is saved, the record removed |
| is still running | runs under its ID again, as if started by this host |
| neither | is lost: a task notification saying so is saved, the record removed |

A task notification saved at the open is delivered once, at the next turn
or by the `continue` action.

A task found at an open is read and reported like one this host started
(section 3).

A background agent's end record and parent notification commit together.
A refused commit stores neither and announces no completion. Restored
foreground assignments use the same atomic delivery: their reports arrive
once as task notifications rather than through lost tool calls.

An unfinished child run is preserved without a terminal parent notification.
Session Continue resumes its interrupted turn, whether it began in the
foreground or background. Finished and explicitly stopped children are not
auto-resumed. Preserved background runs do not block parent inference.
A run is unfinished when it has no end record and its agent's turn is
working or stopped. Recovery stores nothing for an idle child. Repeated recovery
does not duplicate an end record or a notification
([sub-agent steering](subagent-steering-spec.md), section 4).

Nothing is stored for a Code Mode cell that yielded and was open when the
host ended. A `wait` for it in a later host fails and says so:

```
cell not found in this live agent session. A cell that was open when its
session ended is lost: its state is gone, with any result that was not
collected. Tool calls it had made may or may not have run.
```

A cell that never yielded belongs to its `exec` call, which the open answers
as interrupted.

Selecting another branch does not stop or move a cell, task or pending
notification. Notifications stay with their threads and are delivered when a
turn next runs there. Forks inherit history, not those owners' live work.
