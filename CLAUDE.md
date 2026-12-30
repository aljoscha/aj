# Working in aj

AJ is a software engineering agent built around a small agent loop and focused
builtin tools. Preserve that simplicity. New behavior should fit the existing
crate boundaries and avoid scaffolding that only works through coordination.

## Architecture

The workspace is split into focused crates under `src/`:

- `aj-models` owns provider adapters, unified messages, streaming types, and
  the model registry.
- `aj-agent` owns the agent runtime, event bus, tool contract, background task
  registry, and the store contract an agent writes through (`AgentStore`,
  `TaskStore`). An agent holds no queue: what waits for it is in the store.
- `aj-session-format` owns the session entry format and the envelope a host sends
  entries in. It has no store and no I/O, so the wire and the store share it.
- `aj-wire` owns remote-control models and compatibility codecs. It contains no
  HTTP or other I/O types and does not depend on `aj-session`: an entry crosses
  the wire as the JSON the store holds, in the format `aj-session-format` defines.
- `aj-session` owns the SQLite store, JSONL import and export, the thread log
  and journal, and the cache a client keeps of the entries it is given
  (`LogSnapshot`). A `ThreadLog` tracks one user thread's growing sequence
  and its frozen ancestry. `docs/principles.md` defines the words.
- `aj-tools` owns builtin tool implementations.
- `aj-app` owns frontend-independent application behavior, thread composition,
  the turn driver, state reduction, and settings. It has no TUI
  dependency or direct HTTP transport dependency.
- `aj-conf` owns configuration loading and path helpers.
- `vaxis`, `vaxis-derive`, and `vaxis-ucd` form the terminal UI framework.
- `aj` owns the binary, interactive UI, and wiring between `aj-app` and vaxis.
- `anthropic-sdk` and `openai-sdk` are thin clients used by provider adapters.

An agent stores what is durable by calling its store
(`aj_agent::store::AgentStore`, implemented by the `Journal`), and holds or
announces it only after that call returned. Its typed `AgentEvent` bus carries
announcements and stores nothing. The journal publishes each commit's entries
on one ordered stream, which also carries what is announced of work in flight.
A client's chat model has two inputs: the entries it is sent, which
`aj_app::chat::ClientView` holds and shows in the model, and the
announcements, which `aj_app::chat::reduce` folds on top. Both sit behind
`aj_app::client::ThreadClient`. `aj_app::session::ThreadCore` owns the
journal and the `ThreadLog`. The lower-level agent runtime does not own the
log. A session groups related user threads. It owns no writer or runtime.
Each user thread has a main agent and may own sub-agents. Address runtime
operations by thread ID, not by a client’s selection.

Keep behavior at its natural boundary. A library exposes a typed error when a
caller branches on failure. Render-only seams use the named opaque `BoxError`.
Frontend-independent application composition in `aj-app` may use `anyhow` when
callers only propagate or display the failure.

### Interactive actions

The command palette and help overlay share `src/aj-app/src/commands.rs`.
Actions take no text arguments: they open an overlay or perform an action.
`Ctrl+O` and `/` at an empty prompt open the palette. The `/` shortcut is not
a slash-command parser. Submitted editor text is a prompt, not a command.

### Remote control

Every component should be safe and understandable on its own. Adding a wire
field is cheap when it lets one side answer a question by itself. A mechanism
that only works when several parts act in the right order is expensive. Prefer
explicit state and tolerating slightly stale data over protocol dances.

`docs/remote-control-spec.md` describes the wire protocol. A change that alters
behaviour the spec describes updates the spec in the same branch.

Anything the user does that needs to know about the host, such as listing
sessions or reading their state, is implemented once against `Control` in
`src/aj/src/control.rs`. Whether the host is the local process or a remote one
is a detail behind that seam, so the interactive UI never reads host files
directly. Tests for backend equivalence run against the real local and remote
adapters.

Clients try a feature and show a clear notice if the server lacks it, rather
than hiding or disabling features up front. We keep every deployment current,
so that is enough.

## Principles

`docs/principles.md` states what state is durable, who owns it and what a
client sees. Read it before changing how state is stored, recovered or shown.
A change that breaks one of its rules changes that page first.

## Runtime contracts

Persistent state lives under `~/.aj/`, or under `$AJ_HOME` when that is set.
Every user-level `.aj` path derives from `aj_conf::aj_home`. AJ loads only
the user-level `.env` and preserves inherited values. Never commit secrets.
The project `.aj/config.toml` overlays the user
`~/.aj/config.toml`, which overlays builtin defaults. For model selection,
explicit CLI values override their `MODEL_*` environment bindings. Both
override the effective config. Skills are discovered from user and project
`.aj`, `.agents`, and `.claude` skill directories up to the Git root.

## Verification

Use nextest through `./scripts/check-test-scratch.sh`, which isolates HOME and
checks scratch cleanup. Install it with
`cargo install cargo-nextest --locked --version 0.9.152` (the CI version).
Normally run only fast tests, reserving slow tests for relevant changes or CI.
The script accepts `cargo nextest run` arguments, including `-p`, test filters,
and `--test-threads=1`. `.config/nextest.toml` terminates tests after two minutes
instead of letting a stuck test hold the suite indefinitely.
Nextest does not run doctests: use
`./scripts/check-test-scratch.sh --doc` for those, with Cargo arguments after
`--doc` (for example `--doc -p vaxis`).

While iterating and before each commit, run the formatter, clippy, and the
fast tests for the crates you touched (`./scripts/check-test-scratch.sh -p ...`).
Add slow tests only where the change is relevant to them.

Run the full CI gate once, when a body of work is ready to hand over or push,
not per commit:

- `cargo fmt --all -- --check`
- `cargo clippy --all-targets -- -D warnings`
- `./scripts/check-test-scratch.sh --workspace --features slow-tests` (fast and slow tests, excluding opt-in live-provider tests)
- `./scripts/check-test-scratch.sh --doc --workspace --features slow-tests`
- `cargo build --all-targets`
- `./scripts/check-no-tui-dep.sh`
- `./scripts/check-no-http-dep.sh`
- `./scripts/check-wire-deps.sh`
- `./scripts/test-check-test-scratch.sh`

Scale targeted checks while iterating, but verify the final range against the
guarantees it claims. Important behavior is exercised through the real composed
seam, not only through a helper that constructs one component. Assertions
observe the boundary where harm lands, and fixtures assert the preconditions
that make their measurement meaningful. For a guarantee whose failure would be
costly, such as durability, ordering, or recovery, break it once and confirm
that the relevant check notices. A surviving break is a finding about the test
or design. Do not repeat this for every commit or every fix.

Tests that need real elapsed time are gated behind the `slow-tests` feature
with `ignore = "slow: <what it waits for>"`, and `rg 'ignore = "slow' src`
lists them. The fast suite waits on events, not on timers. Prefer paused Tokio
time driven through the composed path, or a frame as an ordering fence. Keep a
real wait only where the wait is the behavior under test or crosses a process
or kernel boundary: process teardown, `std::time::Instant` clocks, filesystem
watchers, lock exclusion, socket timeouts.

Scratch ownership must match task lifetime. Lexical test state uses an owning
guard. Work that may outlive a test uses a process-lifetime root with per-test
subdirectories so late tasks cannot recreate residue after cleanup. Take that
root from `aj_agent::test_scratch::process_lifetime_root`, which also removes
the roots of test processes that have ended. A test that starts a background
command holds a guard that kills it when the test ends: `Reaper` or
`RecordedCommands` in `aj_tools::testing`, `RecordedTasks` in
`aj_app::test_support`.

## Commits

Subjects use `<scope>: <lowercase imperative summary>` with no trailing period.
Use the affected crate or area as the scope. A conventional-commit wrapper is
optional when it adds signal.
