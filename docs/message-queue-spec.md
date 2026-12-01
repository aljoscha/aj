# Queued messages: steering and follow-up

The user can type a message while an agent is working. The message is an
input: it waits, shown above the editor, then becomes a message. A follow-up
is sent when the turn ends. A steering message is injected right after the
next tool batch. An input can be pulled back into the editor and edited.

Every gesture targets the agent the chat view shows, so the main agent and a
sub-agent behave the same.

## 1. UX contract

Each agent has at most one input, of one kind: `Follow-up` or `Steering`. It
renders in a box directly above the editor, for the viewed agent only.

**Composing while the viewed agent is busy**

- **Enter** appends the editor text to the input, joined by a newline, and
  clears the editor. With no input it creates a `Follow-up`. Enter never
  changes the kind of an existing input.
- **Alt+Enter** appends the editor text and makes the input `Steering`. With
  an empty editor and a `Follow-up` it only promotes the input. With an empty
  editor and no input it does nothing.
- The kind only escalates from `Follow-up` to `Steering`. To demote, pull the
  input back and resubmit it.
- A prompt with an attachment is refused while the agent is busy, because the
  box shows text and a pull-back returns text.
- Alt+Enter is refused while a branch anchor is armed, and so is Alt+Up.

**Editing an input**

- **Up** or **Ctrl+P** with an empty, focused editor moves the input's text
  back into the editor and removes the input. The kind is forgotten: the next
  Enter queues a `Follow-up`, the next Alt+Enter a `Steering` message. With
  text in the editor, or with no input, Up keeps its normal meaning.
- **Alt+Up** pulls the input back whatever the editor holds. Its text goes in
  front of the editor text, separated by a blank line.

**Delivery**

- A `Follow-up` is sent once the turn ends. The host starts a new turn on the
  agent for it. The agent counts as busy across that turn, so the user can
  keep queueing.
- A `Steering` message is injected after the running tool batch, before the
  next inference. If the turn ends before a tool batch takes it, it is
  delivered when the turn ends.
- A delivered input is an ordinary user message. It is stored and rendered
  like any prompt.

**Idle agent.** Enter and Alt+Enter both send the editor text as a prompt,
with any attachments, and a turn starts for it at once. The prompt shows as a
transcript message and never in the box.

An idle agent can have an input: one that an open found, or one whose turn
failed before taking it. A prompt sent then joins it, and the turn delivers
one message. The rule is one input per agent in every state, so a message is
never overtaken by a later one.

**Display.** The box previews the input as a user bubble with a hint line.
The text is capped at 6 lines, followed by `+N more lines`. The key labels in
the hints follow the user's bindings.

- Follow-up: `queued • sends when the turn ends • Up to edit • Alt+Enter to steer`
- Steering: `steering • sends at the next tool call • Up to edit`

**Keybindings**

| Gesture | Default | Action ID |
|---|---|---|
| Submit or append a follow-up | `enter` | editor submit |
| Submit or append steering | `alt+enter` | `aj.message.steer` |
| Pull back (editor empty) | `up`, `ctrl+p` | fires `aj.message.dequeue` |
| Pull back (always) | `alt+up` | `aj.message.dequeue` |

`alt+enter` never inserts a newline in the prompt editor. Newlines are entered
with `ctrl+j`, with `\` then Enter, and with `shift+enter` on a terminal that
speaks an enhanced keyboard protocol. The actions can be rebound in
`config.toml`.

## 2. Delivery order

An agent takes what waits for it at two points:

- **After a tool batch**, before the next inference: steering only.
- **At the top of a turn**: task notifications, then steering, then
  follow-up.

A follow-up is delivered as a new turn, which the host starts when a turn
ends with an input waiting ([background tasks](background-tasks-spec.md),
section 4). A turn that fails with a fatal error is not followed by one, and
neither is a turn the user cancelled. The input stays, and `continue` or the
next prompt delivers it.

The store owns inputs ([principles](principles.md), "Commit, then act" and
"Writes are explicit"). A prompt, a steer or a removal takes effect once it
is committed, and a refused commit refuses the command. Clients show the box
from `QueueUpdate` events, which carry what the store holds and are not
stored themselves.

## 3. Cancellation

Cancelling the viewed agent's turn does not drop its input. The client first
pulls the input back into the editor, then cancels. An input left in place
waits with the stopped agent, and the next prompt or `continue` delivers it.
An input sent after the cancel, while the cancelled turn is still ending,
starts a turn once it has ended.

When nothing is running the cancel chord falls through to the quit sequence
and an input stays.

## 4. After a restart

An input is stored before it is acknowledged and delivered once. An open
shows each agent's input in its box and starts no turn. The `continue` action
delivers the main agent's, and a sub-agent's is delivered by its next turn. A
head switch is refused while an input waits, until it is delivered or
withdrawn.

An input with an attachment cannot be pulled back into the editor. `continue`
delivers it and clearing the queue discards it.

The first prompt of a new session and of a new branch creates the session or
the branch in the commit that stores the prompt.

## 5. Limits

- Only the user queues messages. Tools and the model cannot.
- Only plain text waits behind a running turn. Palette actions are not
  queueable.
- The box shows the viewed agent's input only.
