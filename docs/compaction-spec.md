# Context compaction

Compaction replaces the earlier part of an agent's model context with
an LLM-generated summary. Selected original user messages and a recent tail
stay verbatim. Every entry stays stored and visible in the transcript.

There are three triggers:

- **Manual**: the `compact` palette action or the host API.
- **Threshold**: context occupancy crosses a configured fraction of the
  model's window.
- **Overflow**: a turn fails with a context-overflow error. The host
  compacts and retries once.

## 1. Scope

- A compaction is a stored checkpoint. Opening a compacted thread gives the
  model exactly the post-compaction context.
- A later compaction folds new history into the previous summary. It does
  not summarize a summary.
- User and sub-agent threads compact independently. A child's effective context
  includes its inherited parent prefix. Its checkpoint changes only that child.
- A provider's server-side compaction is not surfaced.
- The summary is generated with the agent's active model.

## 2. The checkpoint

A compaction is one `Compaction` entry on the affected thread, appended at its
end. It changes only the projection. The entry holds:

- `summary`: the text that stands in for the summarized prefix.
- `first_kept_entry_id`: the first entry of the recent suffix. It must
  exist in the session.
- `retained_user_entry_ids`: extra original user messages before the cut,
  in chronological order. Each must be a distinct original user message of
  the thread history, strictly before the cut. An append with any other ID is
  refused. Task notifications are not original user messages, even though
  the model sees them in the user role. An absent field retains none.
- `tokens_before`: estimated context tokens before the compaction. It is
  shown in the UI and not used by projection.
- `tokens_after`: estimated context tokens once the checkpoint is the
  thread's last entry. The host estimates it when it compacts, and a
  client shows the stored number. It is absent on a checkpoint written
  before it was stored. A client shows that one without it and estimates
  nothing.
- `details`: the files read and modified in the summarized range, when
  there are any (section 4.4).
- `usage`: the priced usage summed across the summarizer calls.

`retained_user_entry_ids` freezes the selection at compaction time. It holds
only user messages before the suffix. An open never recomputes the selection
under the current budget.

A failed compaction is stored as a `CompactionFailed` entry with `reason`,
`tokens_before` and `error`. It is a transcript error for display. It is not
a checkpoint and changes neither the model context nor the accounting. A
cancelled compaction stores nothing.

## 3. Projection

One projection turns the entries of a thread into the message list the model
is sent. It is the only place where compaction affects what the model sees:

1. Find the **last** `Compaction` entry `c`. Without one, project the
   message entries as they are.
2. Find the entry `K` that `c` names as `first_kept_entry_id`. If `K` is
   missing, as in a corrupt or edited session, use `c` itself and log a
   warning. The suffix then holds only the messages after the checkpoint.
3. Resolve the retained IDs against original user messages strictly before
   `K` in this history. If any resolve, emit the historical-context framing,
   then those originals in chronological order with all content blocks
   intact. An invalid reference cannot import a sibling’s messages, a task
   notification or a message of the suffix.
4. Emit the summary message, then every message entry from `K` on.
   Checkpoints themselves are skipped. A selected user message inside the
   suffix stays in place and is not repeated before the summary.

The last compaction wins. Selections of older checkpoints are not merged in.

**Framing.** When extra user messages are retained, a plain user-role
message introduces them:

```
The following user messages are retained verbatim from earlier in this session. They are historical context, not new requests. Intervening assistant and tool work is covered by the summary that follows.
```

The originals follow without deduplication or rewriting, images included.
No framing is emitted when the selection is empty.

**Summary.** The summary is a plain user-role message, so it survives
replay across models:

```
The conversation history before this point was compacted into the following summary:

<summary>
{summary}
</summary>
```

Framing and summary are outside the retention budget and count toward
occupancy.

## 4. What is kept

### 4.1 Token estimation

Two sources, in priority order:

- **Reported**: the most recent assistant message's usage
  (`input + cache_read + cache_write`), the prompt size the provider
  reported. The footer uses the same number.
- **Heuristic**, for messages without usage and for the messages after the
  last assistant message: `ceil(chars / 4)` over text, thinking and
  tool-call arguments, plus 1,200 tokens per image block.

When a checkpoint is more recent than every assistant message, the
projection is estimated by the heuristic alone. `tokens_before`,
`tokens_after` and the footer of a reopened session all use this estimate,
so they describe the context the next request sends.

### 4.2 Trigger

Automatic compaction fires when occupancy exceeds `compact_threshold` times
the model's context window. A model with no known window never triggers.

### 4.3 Retention and cut point

`compact_keep_recent` is a shared approximate budget for verbatim content,
independent of the model's window. Each compaction selects afresh:

1. At most half the budget goes to whole original user messages. They are
   scanned newest-first across the whole history, including history before
   earlier checkpoints. A message is selected only if its estimated cost
   fits what is left of that half. Otherwise it is skipped and the scan goes
   on. Task notifications are ineligible. The first prompt has no special
   status.
2. All that is left of the budget, including the unused part of that half,
   goes to the recent suffix. A selected user message inside the suffix
   costs nothing more.

For example, a 20,000-token budget allows at most 10,000 for user
selection. If the candidates cost 4,000, 8,000 and 3,000 newest-first, the
4,000 and 3,000 messages are selected and the 8,000 one is skipped. Their
7,000 leaves 13,000 for the suffix.

Selection never truncates a message or strips its images. A user message
too large for its half is represented by the summary alone when it lies
outside the suffix.

The suffix obeys these rules:

- It starts at a user message, a task notification or an assistant message.
  It never starts at a tool result, whose call would be summarized away.
- A message is never split. The last message, or the last tool call with its
  results, is the minimum suffix and may exceed the budget.
- When the suffix starts at an assistant message inside a turn, the turn's
  earlier part is summarized separately and appended to the summary under
  `**Turn context (split turn):**`.

The budget is not a hard cap on occupancy: framing, summary and the minimum
suffix can exceed it.

### 4.4 The summary

The summarizer gets a flattened text transcript: roles are labelled, tool
calls and results are inlined as text, and images are placeholders. User
messages in the summarized range are part of it even when they are also
retained verbatim.

A summary is a continuation checkpoint, not a reply. It covers active tasks
and constraints, the current state with evidence, decisions and their
reasons, and the remaining work with the exact paths, identifiers and error
messages needed to continue. The prompts are in
`src/aj-session/src/compaction.rs`. The host API can pass free-form focus
instructions.

A summarizer response must finish normally, with text and with no tool
calls. Any other response fails the compaction. The output budget is
`min(model max tokens, 8192)`.

The paths of `read_file`, `edit_file` and `write_file` calls in the
summarized range are appended to the summary text and stored in the entry's
`details`. The next compaction carries them forward.

## 5. Running a compaction

### 5.1 Outcomes

- **Compacted**: the checkpoint is committed, and the agent continues from
  the reduced context.
- **Nothing to do**: nothing to summarize, or already compacted. A manual
  run shows a notice. An automatic one shows nothing.
- **Cancelled**: nothing is stored and the context is unchanged.
- **Failed**: the summarizer or the commit failed. No checkpoint is written
  and the context is unchanged. The failure is stored for display.

The summarizer's usage is accounted in the commit of the checkpoint.

A client learns of a success or a failure from its entry. `CompactionStart`,
`CompactionProgress` and the end of a cancelled compaction are events and
are not stored.

### 5.2 Automatic compaction

- **Overflow recovery, once.** A turn that fails with a context overflow is
  followed by a compaction, and the turn continues. A second overflow in the
  same turn is not retried: the host emits a warning and returns the error.
- **After a turn.** When occupancy crossed the threshold, the host compacts.
  It starts no further turn for that.
- **During a turn.** After a completed tool batch and before the next
  inference, the host compacts when occupancy crossed the threshold, and the
  turn continues on the reduced context.

A settings change affects the next check. One cancel covers the turn and its
compactions.

A threshold compaction runs before the host wakes an agent for an input or a
task notification ([background tasks](background-tasks-spec.md), section 4),
so that work runs against the reduced context. A failed compaction leaves
the main agent stopped: the host starts no turn for it until the user
prompts it or continues, so that what waits is not taken into the context
that could not be compacted. The record of the failure stores this, so it
holds across a restart.

### 5.3 Policy

- **Main agent.** Overflow recovery and the after-turn threshold follow
  `auto_compact`. The during-turn threshold needs `auto_compact` and
  `auto_compact_during_turn`.
- **Sub-agent.** No compaction of any kind.

### 5.4 Manual compaction

The `compact` palette action takes no arguments. The host API accepts
optional focus instructions. Manual compaction targets the main agent and
is refused while it is busy, which the client shows as a notice. There is no
`aj compact` subcommand.

## 6. What a client shows

The transcript shows the full thread history with a compaction row at the boundary.
A client derives the row from the `Compaction` entry, whether it watched the
compaction or attached later. A `CompactionFailed` entry shows as an error
row.

The entry does not record the trigger. The context size after a compaction
is estimated by the client from the entries it holds, so a client that does
not hold the whole history shows an estimate for an older compaction.

## 7. Configuration

| Option | Default | Meaning |
|---|---|---|
| `auto_compact` | `true` | Compact when occupancy crosses `compact_threshold` after a turn. Also gates overflow recovery. |
| `auto_compact_during_turn` | `false` | Also compact the main agent between a tool batch and the next inference. Requires `auto_compact`. |
| `compact_threshold` | `0.85` | Fraction of the model's context window at which automatic compaction fires. Must be in `(0, 1]`. A value outside the range is rejected when the config is parsed. |
| `compact_keep_recent` | `20_000` | Shared approximate verbatim budget in tokens. At most half selects original user messages. The rest keeps a recent suffix. Summary and framing are outside it. |

## 8. Limits

- `compact_keep_recent` is a fixed budget, not a fraction of the model's
  window. The minimum suffix may exceed it.
- With `auto_compact_during_turn` off, a long tool-call chain inside one
  turn is compacted only after it overflows, which costs one failed
  request before recovery.

### Child turns

With automatic compaction enabled, children check their effective context before
inference, including their first foreground or background inference. They use
the configured threshold and retention budget. On overflow they compact and
retry at most once inside the turn, before a failure can end the assignment.
A second overflow ends the turn normally as a failure. Later user-driven child
turns follow the same policy. A storage failure is fatal, not an ordinary
summarizer failure or permission to retry.

Retained original users and the cut may refer to the frozen parent ancestry.
They cannot refer to later parent work or a sibling’s history. Reopening derives the
child's checkpoint and retained context without copying or charging inherited
history as child work.
