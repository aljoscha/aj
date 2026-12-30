# Sub-agent steering

A sub-agent's view is interactive on its owning user thread. When the chat view
shows an owned sub-agent, a submitted prompt goes to that sub-agent and its turn runs concurrently with
the main agent and with other sub-agents. The view behaves like the main view
in every respect except which agent it is wired to.

## 1. Contract

1. **Each agent runs at most one turn at a time. Different agents run
   concurrently.**
2. **Sub-agents are retained.** A sub-agent outlives the tool call that
   spawned it, in both spawn modes, and the host that ran it. Its thread
   UUID identifies it across the store.
   The number in `Sub(n)` is local to the owning user thread. A fork starts
   numbering above the highest number in its inherited history. Sibling
   threads can independently allocate the same number.
3. **A continuation appends to the sub-agent's thread.** It starts no new
   sub-agent run.
4. **The parent hears from a sub-agent once.** A blocking `agent` call
   returns one report, and a background spawn delivers one task notification.
   After a restart, a preserved run delivers its report as a task notification
   instead of returning through the lost call.
   Turns the sub-agent runs after that are a side exchange with the user.
   Nothing they produce reaches the parent model.
5. **A sub-agent is its thread.** Its spawning user thread owns its work,
   whichever host runs it. Inherited history is readable on a fork, but does
   not give the fork control of the child. See section 4.
6. **Sub-agents do not nest.** The runtime refuses child calls to `agent` and
   `oracle`, even when inherited tool declarations include them.

### Conversation inheritance

The `agent` tool accepts `fork_turns: "all" | "none"`. Its default comes from
the calling model's `inherit_parent_context` property: true selects `"all"`,
otherwise `"none"`. The parameter schema advertises the effective default.
Explicit arguments override it. See [model defaults](models-spec.md#14-sub-agent-context-defaults).
With `"all"`, a child inherits the parent's model context through the assistant response that
requested the spawn, including compatible provider metadata and existing
compaction. It then receives a child-role boundary and its assignment.
`"none"` starts with only the assignment and the usual system instructions.
Oracle always starts fresh. Old spawn records retain their fresh-context behavior.

The snapshot is fixed for the entire spawning response. Sibling results and
later parent messages cannot enter it. A Code Mode cell keeps the endpoint of
its original `exec` response even if it yields and spawns after later turns.
Inherited unresolved tool calls are historical records. Provider request
normalization supplies missing outputs without executing them or writing
synthetic results into the parent's or child's history.

The child owns only its new entries, usage and work. Inheritance grants no live
processes, task handles, pending input, goals, Code Mode values or extra tool
permissions. Existing shared-filesystem behavior is unchanged.

The spawn transaction stores an inheritance flag and the thread's parent anchor.
Initial creation and reopening derive the same model context from that ancestry.
Parent continuation and compaction do not change it. Child compaction records a
checkpoint on the child's own thread and leaves the parent unchanged.

### Shared declarations and cache routing

Inherited ordinary children retain the parent's tool declarations, including
Code Mode's generated `exec` description and direct controls. The base system
prompt is unchanged. Child-role instructions follow the inherited prefix.
The boundary uses Codex's preserved-prefix paragraph verbatim, followed by AJ's
clarifications about pending calls, task handles, Code Mode values and execution
restrictions.

Declarations do not grant authority. The common tool dispatcher refuses child
calls to delegation, Oracle, goal controls and parent input-wait (`wait` outside
Code Mode, `yield` inside it). The spawn capability also refuses child callers.
Code Mode's own `exec` and cell-collection `wait` remain permitted. Fresh children
and Oracle continue to receive restricted declarations.

Agent/session identity remains child-specific. A separate `prompt_cache_key`
can share the parent's routing hint when the frozen parent endpoint was produced
by the child's provider/API/model. Fresh children, Oracle and incompatible
model selections route independently. A child model override drops the shared
routing hint. Reopening derives eligibility from the existing ancestry, without
storing tool schemas or copying prompts. Current tools are rebuilt under the
host's configuration, so upgrades or changed settings can cause cache misses.

The Responses API receives that hint in `prompt_cache_key`. The Codex backend
also uses it for its `session_id` affinity header, while `x-client-request-id`
retains the child's correlation identity. Neither hint changes ownership or
restores server-side conversation state. Cache reuse remains a provider choice,
not a correctness guarantee.

## 2. Foreground assignments

A blocking spawn creates a foreground assignment: the parent's tool call
waits for one terminal report from the child.

- The assignment outlives an interrupted turn. If the child's initial turn is
  cancelled, the parent keeps waiting, and the user can continue the child
  with ordinary prompts. The first turn that ends without being cancelled
  delivers the report, or the error, to the parent.
- Killing the assignment ends it. The parent's live tool call fails with
  `sub-agent assignment cancelled by user`. A restored assignment delivers
  its failure as a task notification instead.
- Cancelling the parent's turn ends the assignment and reaches the child:
  its initial turn, or a continuation the host is driving. The child ends as
  any cancelled agent does. Its running tools are stopped, each of its open
  tool calls gets a cancelled result, an aborted response is stored, and it
  is stopped. The run's end is then stored as failed, with the report
  `sub-agent failed: sub-agent assignment cancelled by user`, after the
  child's own entries. Only then does the parent's call get its cancelled
  result, so every client reads the same conclusion. The child's tools are
  stopped as the parent's are, so this takes no longer than the parent's
  own cancel.
- The child's own turn stores the run's end: with its final response, or
  when the turn fails or is cancelled with its assignment. Whoever started
  the run stores the end only when no turn is left to, as for a kill while
  the child is idle or a turn that panicked. Either way the failed end
  reports `sub-agent failed:` and the reason. A run that recovery closes
  at open, or the host closes after its call was dropped, says so in its
  own words.
- A successful final response commits with the run's end and, when needed,
  the parent notification. The caller consumes that committed outcome.
  A kill or parent cancel after this commit cannot replace the child's success.
  The parent itself can still be cancelled.
- The call owns the unfinished foreground assignment. A call inside a
  Code Mode cell can outlive the turn that opened the cell, and the run goes
  on with it. Ending the cell cancels the call, which ends the child as a
  cancel of the parent's turn does.
- A call that ends without storing the run's end, by a panic or with a turn
  that panicked for example, drops the child where it stands. The host
  closes an unfinished run once the call is gone, regardless of whether its
  turn is working, stopped, or idle. A run already completed by its child is
  left unchanged. The sub-agent is built from the store when next used. It
  looks when it joins a turn and when a task ends. A child whose call lives
  is never dropped by the host. This differs from host shutdown, which
  preserves unfinished runs (section 4).
- A run has one end record. The store refuses a second.
- A store that refuses the start or the end of a run fails the parent's
  turn. It is not a tool error.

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
agent's pending fork draft when a fork point is selected. Session actions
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

**What stays assigned.** Unfinished foreground assignments and background
runs survive. An open starts no agent and does not fail a run or send its
parent a terminal notice merely because the host ended. Open Code Mode cells
are lost, even when a child they spawned remains assigned.

**Continue.** Thread continue resumes agents owned by the selected user thread
whose turns were left running (`Interrupted`), including initial foreground
and background child runs and later user-started turns. It does not resume
finished or explicitly stopped children. Continue still explicitly resumes
an unfinished or cancelled main-agent turn. A prompt to a child also starts its
next turn. The first client of the open gets a notice naming interrupted
children. Interrupted agents wait for user action, not queued inputs or task
notifications.

**Open calls.** Interrupted tools, including foreground bash, receive error
results in their own agent's thread. A lost foreground spawning call for an
unfinished run receives a non-error placeholder saying the assignment is
outstanding and must not be delegated again. Its eventual report arrives
once as a task notification, committed atomically with `SubAgentEnd`, not
as a return through the lost call.

**Parent waiting.** Before inference, a resumed parent waits for every
preserved foreground assignment to end. This includes a child explicitly
stopped between turns: Continue leaves it stopped and the parent waits until
the user prompts or kills it. Cancelling the child's turn parks it without
ending its foreground assignment. Killing it ends the assignment.
Cancelling the parent ends its foreground assignments. Background runs
never block parent inference.

**Completion and repeated recovery.** If the child finished its turn but
its end record was not saved, recovery delivers its saved final response
or terminal error without rerunning the child. An unfinished run with no
terminal response remains available to Continue. Recovery is idempotent: reopening never
duplicates an end record, tool result or parent notification.

A sub-agent whose run ended failed, or whose turn the user cancelled, is
stopped. A prompt to it starts a turn that takes what waited
([background tasks](background-tasks-spec.md), section 4). After a run ends,
later turns remain side exchanges with the user.

A live background run stopped by `task_stop`, the picker's kill or a cancel
aimed at that sub-agent ends failed with `turn aborted by client`, and its
parent gets a `killed` task notification.

A sub-agent that cannot be settled does not fail the open. It is left as
stored, and the first client of the open gets a notice naming it.

**Switching threads.** A user thread restores only the runs it spawned.
A new fork inherits history, not unfinished assignments, tasks or
pending inputs. Prompt, steer, settings, cancel and kill requests for an
inherited child are refused with 409 `conflict`, naming the ownership
restriction. Switch to its owning user thread to control it. The fork shows
the child's transcript only up to the fork point. A child unfinished there
is marked `at fork`, not running, interrupted or failed.

Reports are delivered only to the spawning user thread. Selecting a fork
cannot redirect them or make the fork's main agent wait for them. The
owning user thread receives queued reports when continued.
