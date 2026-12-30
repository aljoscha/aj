# Terminal program status

The interactive UI reports live threads across the directory through
[OSC 7501](https://www.superlogical.com/rex/docs/build/program-status).
Rex and other terminals choose how to present the records.

The root (`app=aj`) is idle unless login needs input or browser authorization
(`blocked`, `kind=auth`). A draft can use the root until it has an address.
Each active thread has its own record, identified by session and thread,
with its tag as the title when available. Up to 255 child records fit beside
the root. Results take priority over running work at that limit.

- `working`: an agent, compaction, or background task is running. The focused
  thread also counts an active goal continuing between turns.
- `done`: the main agent finished successfully and the result is unseen.
- `error`: the main agent failed and the result is unseen. A tool failure alone does
  not count.

Idle threads need no record. Cancellation and explicit yield are idle unless
other work continues. AJ never infers a question from model text.

Visiting a thread or interacting with it acknowledges its result for this
client only. The focused thread uses the live stream. Background threads use
the latest result in the directory, so several turns between updates show
only the last result. Startup and reconnect snapshots are not new results.
AJ clears the records on disconnect and exit.

AJ sends changes without polling or a capability query. Under tmux, enable
`allow-passthrough` for the reports to reach the terminal. Headless hosts
send no status escapes. Known VTE versions older than 0.54 are excluded
because they cannot safely ignore unknown OSC sequences.
