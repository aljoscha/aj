# Principles

How AJ treats state: what survives, who owns it, and what a client sees. This
page states rules and the reasons for them. It names no functions, tables or
wire fields, and it does not record how a single case came out. The specs do
that. A change that breaks a rule changes this page first, or is wrong.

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
| A goal and its status | Which thread, overlay or view a client shows |
| Working directory, settings, account and environment of a thread | A new session or fork, and settings chosen for it, before its first durable action |
| A sub-agent's thread | The running state of work that lives in the host |
| Whether a turn is open | |
| Labels and archive markers | |
| Which legacy sources have already migrated, even after deletion | |

A new session or a new fork is a draft until the user acts on it: sends a
prompt, sets a goal. That action creates it and is stored with it. A draft that
is left leaves nothing behind.

A client may keep a best-effort recall file of submitted text. This is an
editing aid, not evidence that a host accepted a prompt. Replaying a session
does not write to that file.

When a case is not in the table, apply the test. When the test is unclear, ask.

## Rules

1. **The store is the truth.** Memory is a cache of it. Any of it can be
   dropped and read again. The store assigns order and identity. Entries are
   immutable. Only explicit user deletion removes entries, and only those
   no surviving thread needs. Reading changes nothing.

2. **Commit, then act.** Accepting something means committing it. Nothing is
   held, announced or started before the commit. A commit that fails fails
   the action and leaves memory as it was. There is no fallback that goes on
   without the store.

3. **Writes are explicit, and what changes together commits together.** A
   component that wants something stored asks the store. Nothing is stored as
   a side effect of an announcement. A change that spans several facts is one
   transaction, so neither a reader nor a crash sees half of it.

4. **Store once, derive the rest.** No fact is stored twice. A thread that
   continues from another copies nothing. Totals are sums over what is
   stored, not counters kept beside it.

5. **Quit is a crash.** Quitting writes nothing a crash would not have
   written, so there is one way back in. Opening is a function of stored
   state and can be repeated. A cancel is not a quit: it is the user's act
   and is stored as one.

6. **Only the user restarts work.** An agent whose turn was cancelled or cut
   short waits for the user. What arrives for it meanwhile is stored and
   starts nothing. An effect runs at most once: a tool call without a result
   is answered as interrupted and never run again.

7. **Work that outlives the host is recorded before it starts.** Everything
   else the host starts dies with it, by a mechanism that needs no cleanup
   code to run. It is not resumed, and its owner is told it was lost.

8. **Work belongs to a thread. Views belong to a client.** Inputs, turns,
   tasks and goals hang off the thread they are for. A client shows committed
   state plus what is in flight. What is in flight is lossy and nothing is
   rebuilt from it. A client that attaches late converges with one that
   watched from the start.

   A user thread and its sub-agents share one durable order. Independent forks
   have no durable order relative to one another. A client cursor belongs
   to one live epoch.

   The user thread owns its working directory. A fork inherits it. An import
   takes the local destination directory. A missing directory stops execution
   rather than sending work to a different project.

9. **One writer per user thread.** Siblings run independently. Several hosts may share the store. A host
   serves every project in its store. Its launch directory sets the defaults
   for creation and browsing, not the scope of an explicit address. Settings
   and tools follow the addressed thread's directory.

## Cost

AJ carries the complexity its user experience needs and does the work its
workload needs. These are aims to weigh, not limits. A design that misses one
says why.

- Cost follows activity, not size. An idle thread does no work. Neither does
  a quiet task.
- Opening a thread costs what is shown and what the model needs, not what is
  stored.
- One commit per entry. A prompt and its answer are two.

## Strength

A commit survives a crash of the host. The newest commits can be lost when the
machine loses power. That is enough.

## Words

- **Session**: a group of related threads for navigation and discovery.
- **Thread**: one conversation with one agent.
- **User thread**: a conversation the user directs. Each has a main agent
  and can own sub-agent threads.
- **Sub-agent thread**: a conversation with a sub-agent, owned by the user
  thread that spawned it.
- **Original thread**: the first user thread created in a session.
- **Default thread**: the first surviving user thread in creation order.
  Opening a session by its ID opens this thread.
- **Fork**: a user thread started from a chosen point in another thread.
  The two can work concurrently. Neither owns the other's work.
- **Fork point**: the last entry of the source history that the fork inherits.
- **Thread history**: a thread's own entries plus inherited history up to
  each fork point. Inherited sub-agent transcripts are read-only and stop at that point.
- **Entry**: one committed item of a thread.
- **Message**: an entry carrying conversational content.
- **Draft**: a new conversation or fork before its first durable action.
- **Input**: a prompt the host accepted while its agent was busy. It waits,
  then becomes a message.
- **Task**: background work with an ID.
- **Turn**: an agent working, from taking a prompt to going idle.
- **Host**: the process that runs a user thread's agents and writes its state.
- **Client**: what a user looks at. It may be the host's own terminal or
  another machine.
