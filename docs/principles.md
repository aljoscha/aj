# Principles

How AJ treats state: what survives, who owns it, and what a client sees. This
page states rules and the reasons for them. It names no functions, tables or
wire fields. A change that breaks a rule changes this page first, or is wrong.

## What is durable

State is durable when a user would be annoyed to lose it in a crash. State is
not durable when the user is still making it, when it only describes work in
flight, or when it is one client's view.

| Durable | Not durable |
|---|---|
| An accepted prompt, running or waiting | Text in the editor, attachments not yet sent |
| Responses, tool calls, each tool result as it finishes | Streamed text and thinking of a response in flight |
| A background command, before it starts | Live output of a running tool |
| The end of a task, until its agent is told | Spinners, timers, running counts |
| A goal and its status | Which branch, overlay or view a client shows |
| Settings, account and environment of a thread | A new session or branch, and settings chosen for it, before its first durable action |
| A sub-agent's thread | The running state of work that lives in the host |
| Whether a turn is open | |
| Labels and archive markers | |

A new session or a new branch is a draft until the user acts on it: sends a
prompt, sets a goal. That action creates it and is stored with it. A draft that
is left leaves nothing behind.

When a case is not in the table, apply the test. When the test is unclear, ask.

## Rules

1. **The store is the truth.** Memory is a cache of it. Any of it can be
   dropped and read again. The store assigns order and identity. Memory holds
   no second model of the session that has to be kept in step.

2. **Commit, then act.** Accepting something means committing it. The agent
   holds a message, a client is told, and an effect starts only after the
   commit. A refused commit refuses the action and leaves memory as it was. A
   store that fails ends the session, which is then opened again. There is no
   fallback.

3. **Writes are explicit, and what changes together commits together.** A
   component that wants something stored asks the store, names the thread, and
   is told where it landed. Nothing is stored as a side effect of an
   announcement. An input that waited becomes its message in one transaction,
   so it is delivered once. A status that changes with an entry is written
   with that entry.

4. **Store once, derive the rest.** No fact is stored twice. Totals are sums
   over what is stored, not counters kept beside it.

5. **Quit is a crash.** Quitting writes nothing a crash would not have
   written. Opening is a function of stored state and can be repeated. It
   settles a turn that was left open. A tool call runs at most once: one
   without a result is answered "interrupted, may or may not have run".
   Nothing continues by itself. The client offers to continue.

   A cancel is not a quit. It is the user ending a turn, so the turn is
   closed in the store: every open tool call gets a result, with the output
   it had, a sub-agent's run that a call waited for gets its end, and the
   turn is marked as stopped by the user.

6. **Work that outlives the host is recorded before it starts.** Everything
   else the host starts dies with it, by a mechanism that needs no cleanup
   code to run.

7. **Work belongs to a thread. Views belong to a client.** Inputs, turns,
   tasks and goals hang off the thread they are for. A client reads committed
   state from the store by position and adds what is in flight on top. What is
   in flight is lossy and nothing is rebuilt from it. A client that attaches
   late converges with one that watched from the start.

8. **One host per session.** A lock enforces it. Several hosts may share the
   store, and one that finds it busy waits.

## Cost

AJ carries the complexity its user experience needs and does the work its
workload needs. These are aims to weigh, not limits. A design that misses one
says why.

- One commit per entry. A prompt and its answer are two.
- Opening a session reads the model context and one screen, not the session.
- An idle session does no work. Neither does a quiet task.
- The host holds a transcript once.
- One mechanism per job. A second one needs a reason.

## Strength

A commit survives a crash of the host. The newest commits can be lost when the
machine loses power. That is enough.

Task output lives in files outside the store. They are deleted with their
session, and when they are older than 30 days.

## Not goals

- Two hosts writing one session.
- Running a tool call again after a crash.
- Continuing an interrupted turn without the user.
- Keeping a response that was cut off mid-stream, or counting its usage.
- Resuming work that lived in the host. Its owner is told it was lost.
- Limiting what a running task writes.

## Words

- **Session**: what a user opens, lists and resumes. It holds threads.
- **Thread**: one line of entries with one agent working on it: the main
  line, a line that continues from an entry of another, or a sub-agent's.
  A thread that continues from another copies nothing.
- **Branch**: a thread plus the ones it continues from. The word a user sees.
- **Entry**: one committed item of a thread. Entries are never changed or
  removed.
- **Input**: a prompt the host accepted while its agent was busy. It waits,
  then becomes a message.
- **Task**: background work with an ID.
- **Turn**: an agent working, from taking a prompt to going idle.
- **Host**: the process that runs a session's agents and writes its state.
- **Client**: what a user looks at. It may be the host's own terminal or
  another machine.
