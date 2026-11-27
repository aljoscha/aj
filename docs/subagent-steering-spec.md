# Sub-agent steering

A sub-agent's view is interactive. When the chat view shows a sub-agent, a
submitted prompt goes to that sub-agent and its turn runs concurrently with
the main agent and with other sub-agents. The view behaves like the main view
in every respect except which agent it is wired to.

## 1. Contract

1. **Each agent runs at most one turn at a time. Different agents run
   concurrently.**
2. **Sub-agents are retained.** A sub-agent outlives the tool call that
   spawned it, in both spawn modes, and the host that ran it. Its `Sub(n)`
   ID is minted once per session and never reused.
3. **A continuation appends to the sub-agent's thread.** It starts no new
   sub-agent run.
4. **The parent hears from a sub-agent once.** A blocking `agent` call
   returns one report, and a background spawn delivers one task notification.
   Turns the sub-agent runs after that are a side exchange with the user.
   Nothing they produce reaches the parent model.
5. **A sub-agent is its thread.** Any sub-agent whose run the selected
   branch shows can be prompted, whichever host spawned it. See section 4.
6. **Sub-agents do not nest.** A sub-agent has no `agent` tool.

## 2. Foreground assignments

A blocking spawn creates a foreground assignment: the parent's tool call
waits for one terminal report from the child.

- The assignment outlives an interrupted turn. If the child's initial turn is
  cancelled, the parent keeps waiting, and the user can continue the child
  with ordinary prompts. The first turn that ends without being cancelled
  delivers the report, or the error, to the parent.
- Killing the assignment ends it. The parent's tool call fails with
  `sub-agent assignment cancelled by user`.
- Dropping the parent's tool call, as when the parent's turn is cancelled,
  ends the assignment and any continuation of the child the host is driving.
  The parent stores the run's end, as failed, before its own turn ends, so
  every client reads the same conclusion.

A `state` frame names the sub-agents with an unfinished assignment
(`sub_agents.assigned`), so a client knows whether the parent still waits
and keeps the run's box open between the child's turns
([remote control](remote-control-spec.md), section 5.3).

A background spawn has no assignment. Its run belongs to a background task.
See [background tasks](background-tasks-spec.md).

## 3. Client behaviour

### 3.1 Submit routing

A submitted prompt is addressed to the viewed agent and stored in that
agent's thread. If the agent is idle a turn starts for it, and if it is busy
the text waits as an input
([queued messages](message-queue-spec.md), section 1).

Palette actions are not submitted text, and their scope depends on the
action. Model and thinking selectors act on the viewed agent, or on the main
agent's pending branch draft when a branch anchor is armed. Session actions
such as compaction keep their session scope.

### 3.2 Editor while busy

The editor stays available while the viewed agent is busy. Submitted text
appears in the box above the editor. See
[queued messages](message-queue-spec.md) for steering and queue editing.

### 3.3 Ctrl+C

Ctrl+C acts on the viewed agent.

1. An overlay is open: close it.
2. The viewed agent is busy: pull its input back into the editor,
   then cancel that agent. The host routes the cancel to
   whatever owns the turn:
   - a turn the host drives: that turn's token.
   - a foreground sub-agent in its initial run: only that turn is
     interrupted. The assignment stays, and the parent keeps waiting.
   - a detached background sub-agent: its background task is killed.
3. The viewed agent is idle: the first Ctrl+C arms the quit sequence and
   shows a hint, and a second Ctrl+C quits. When other agents or tasks are
   running the hint names them: `N agents / M tasks still running`. Nothing
   is cancelled by arming. A turn that starts while the sequence is armed
   disarms it.

An agent in another view is never cancelled by Ctrl+C. To cancel it, switch
to its view. The agent picker's `Ctrl+K` kills a running or pending sub-agent
assignment outright.

### 3.4 Spinner, footer and box status

**Spinner.** The spinner shows the viewed agent's activity: it runs when the
viewed agent is in the running set or is compacting. Switching views updates
it at once.

**Footer.** The footer counts running sub-agents across all views, so the
user sees background activity while viewing an idle agent.

**Box.** The box in the parent's transcript stands for the delegated run. It
shows `Running` until the run ends and then shows the report. The end is
stored, so every client shows the same conclusion. Turns the sub-agent runs
after that do not change the box. The sub-agent's own view and the footer
count still show it busy.

## 4. After a restart and head switches

A host that holds no live agent for a sub-agent builds one from its thread
when a prompt, a steer or a settings change names it. So a sub-agent is
prompted after a restart as before it.

**What is restored.** The transcript, and the model, thinking effort, speed
and verbosity the sub-agent last had. A model the host cannot resolve falls
back to the current one of the tool that spawned it (`agent` or `oracle`).
Its tools are the ones that tool gives a new sub-agent under the current
configuration.

**What is not.** The foreground assignment: the restored sub-agent reports
to nobody. Open Code Mode cells.

**An interrupted turn.** A sub-agent's turn that the user had started after
its run, and that the last host left unfinished, waits for `continue` like
the main agent's. The first client of the open gets a notice naming it. A
message to the sub-agent continues it as well.

**A run cut short.** A sub-agent's run, its first turn, is not resumed. The
next open closes it as failed with the report
`sub-agent interrupted: the session ended while it ran. Send it a message to continue.`
and answers its open tool calls. The parent is told once: a foreground run's
`agent` call is answered with that news, and a background run's parent gets
a task notification ([background tasks](background-tasks-spec.md),
section 7).

A sub-agent whose run ended failed, by a cancel, a kill, a cut or an error,
is stopped, and so is one whose turn the user cancelled. Nothing starts a
turn for it by itself, not a command of its own that ends later. A message
sent to it starts a turn that takes what waited
([background tasks](background-tasks-spec.md), section 4).

A run that the user or its parent stops while the host lives (`task_stop`,
the picker's kill, a cancel aimed at the sub-agent) is closed as failed with
`turn aborted by client`, and a background run's parent gets a `killed` task
notification.

A sub-agent that cannot be settled does not fail the open. It is left as
stored, and the first client of the open gets a notice naming it.

**Head switches.** A sub-agent the new branch shows can be prompted there. A
prompt to one it does not show is refused with
`sub-agent N has no run on this branch`. A sub-agent spawned before a fork
point is shown by both branches and is the same thread on both.

Quitting with turns running is covered in
[background tasks](background-tasks-spec.md), section 5.
