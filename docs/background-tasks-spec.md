# Background tasks

The model can run `bash` commands and sub-agents in the background. The tool
call returns at once with a task ID. The model observes the task with
`task_output` and `task_stop`, and receives a task notification in its
transcript when the task ends. A task notification that arrives while the
owning agent is idle wakes it, unless the agent waits for the user
(section 4).

A background `bash` command is a process of its own. It outlives the host and
is found again by the next host that opens the session (section 7).

Code Mode cells use the same task IDs. See [Code Mode](code-mode.md).
The runner of `bash` commands is described in the module docs of
`src/aj-tools/src/tools/bash/detached.rs`.

## 1. Contract

1. A `run_in_background` parameter on `bash` and `agent` selects the mode.
   There are no separate background tools.
2. `task_output` and `task_stop` are the rest of the model-facing surface.
   There is no list tool and no multi-task wait. IDs arrive in started
   results and in task notifications.
3. One ID space covers bash tasks, background agent runs and Code Mode
   cells. IDs are minted per session from 1 and shown as `#1`, `#2`. An ID
   is not used twice, also across restarts.
4. The tool result of the launching call is the "started" result. A command
   that dies right after launch surfaces through its task notification.
5. A task notification is always delivered, even when the model already
   read the output. It is stored like any other message. The model sees it
   as a user message wrapped in `<task-notification>`, which marks it as
   injected by the harness.
6. `task_output` is stateless. It returns the status and the end of the
   output as it is at the call, so repeated calls return overlapping
   content. The output file is the full output, and the model reads it in
   slices with `read_file`.
7. A task outlives the turn that started it. Cancelling a turn does not
   stop a task. A background `bash` command also outlives the host. A
   background agent run and a Code Mode cell end with the host.
8. Sub-agents may start background `bash` tasks. Only the main agent can
   spawn agents, in the background or not.
9. A task belongs to the agent that started it. The task notification goes
   to that agent, and only that agent can read or stop the task with the
   tools.
10. Task events (`TaskStart`, `TaskEnd`) are not stored. They carry the
    `call_id` of the launching tool call, so a client updates that call's
    cell in place.
11. A running task costs its host nothing ([principles](principles.md),
    "Cost"). The host waits for the task's end and reads no output until
    someone asks: `task_output`, `task_stop`, the task notification, or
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

### 2.3 `task_output` and `task_stop`

Both may overlap a sequential tool call, so a read or a stop is never
blocked by the work it controls.

**`task_output { id, block = true, timeout = 30 }`**. With `block`, the call
returns when the task reaches a terminal status or the timeout passes. A
timeout is not an error. It is a normal "still running" report. Cancelling
the turn cancels the wait, not the task. With `block: false` the call reports
at once.

For a bash task the result is the status, the end of the output file as it
is at the call with the standard bash truncation budgets and markers, and
the output path. For an agent task it is the status while the run is live
and the final report once it is done.

**`task_stop { id }`** stops the task, waits up to 5 seconds for a terminal
status and returns the final status and output tail. Stopping a finished
task is not an error. A stopped sub-agent stays retained and can still be
prompted.

**Authorization.** IDs are session-wide, so an agent can name a task it did
not start. The main agent can read and stop any task in the session, including
tasks owned by active or finished sub-agents. Sub-agents can read and stop
only their own tasks. Ownership and notification routing do not change when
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
  ([principles](principles.md), "Work that outlives the host").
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
user's next prompt to it, or `continue` for the main agent, starts a turn
that takes them. The wait is stored, so a task that ends after the session
was opened again does not wake such an agent either
([session storage](session-storage.md), "Turn state").

## 5. Cancellation and shutdown

A user's cancel (Ctrl+C on a turn, `task_stop`, the picker's kill) writes
its results: the aborted message, the cancelled tool results, the `killed`
task notification. Cancelling a turn cancels a blocking `task_output` and
leaves the task running. It also cancels a sub-agent that one of the turn's
tool calls waits for, which writes its own results first
([sub-agent steering](subagent-steering-spec.md), section 2). A background
sub-agent is a task and runs on.

Shutdown is not a cancel. It writes nothing, so it leaves what a host that
died leaves:

- A background `bash` task keeps running. The next open takes it up
  (section 7).
- A foreground `bash` command ends. Its call stays without a result, and
  the next open answers it as interrupted.
- A Code Mode cell ends. The next open delivers its loss (section 7).
- A background agent run stops without a task notification. The next open
  closes it as interrupted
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
`The command is still running, as background task #3: ...`. Every other call
without a result gets the generic "interrupted" result. That includes a
foreground `bash` call, whose command ended with the host.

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
A refused commit stores neither and announces no completion. Recovery closes
an unfinished run using the same atomic write.

A background agent run that was cut short is closed
([sub-agent steering](subagent-steering-spec.md), section 4). Its parent
gets a task notification that says the run was interrupted and that the
user can continue it by sending the sub-agent a message.

A Code Mode cell that yielded and was open when the host ended is reported
to its owner once:

```
Code Mode cell <id> was lost: the session ended while it was open. Its
state is gone, with any result that was not collected. Tool calls it had
made may or may not have run.
```

A cell that never yielded belongs to its `exec` call, which the open answers
as interrupted.

A head switch is refused while any task runs
([remote control](remote-control-spec.md), section 4). A task notification
that waits does not refuse it. The notification stays with its thread and is
delivered when a turn next runs there.
