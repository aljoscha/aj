# AJ Coding Agent

AJ is an educational (largely for me!) AI-driven agent for software
engineering. Initially inspired by and based on [How to Build an
Agent](https://ampcode.com/how-to-build-an-agent).

Built on the premise that better models just need better tools. We therefore
have a minimal agent loop and focus on providing the right set of builtin
tools, with otherwise minimal scaffolding around it.

## Install

Build and install from source with `cargo`:

```bash
git clone git@github.com:aljoscha/aj.git
cd aj
python3 scripts/bootstrap-codex-code-mode-v8.py
cargo install --path src/aj
```

The experimental Code Mode build requires Python 3.11+, curl, and a native
Linux GNU or macOS toolchain. The bootstrap verifies pinned V8 downloads.
See [Code Mode](docs/code-mode.md) for configuration and build details.

## Authentication

AJ talks to Anthropic and OpenAI models, and you can authenticate either way.

- **Subscription login (OAuth).** With a Claude Pro/Max or ChatGPT Plus/Pro
  plan, open the command palette (`Ctrl+O`) and choose **login**. Credentials
  are stored in `~/.aj/auth.json`. You can also provide a token directly via
  `ANTHROPIC_OAUTH_TOKEN` or `OPENAI_CODEX_OAUTH_TOKEN`.
- **API key.** Export `ANTHROPIC_API_KEY` or `OPENAI_API_KEY` in your shell
  or set it in `~/.aj/.env` (`$AJ_HOME/.env` if set). AJ does not load
  project-local `.env` files.

## Quickstart

```bash
aj                          # start an interactive session in the current project
aj "explain this codebase"  # submit a first message on launch
```

## Using AJ

Most actions live in the **command palette**, opened with
`Ctrl+O`. From there you can switch model, set the thinking effort, start a
session, switch threads, log in or out, check usage across providers, toggle skills,
set or manage a **Goal**, open settings, and more.

A handful of keys worth knowing:

| Key | Action |
| --- | --- |
| `Enter` | Send your message |
| `Ctrl+J` | Insert a newline (`Shift+Enter` also works where supported) |
| `Ctrl+O` | Open the command palette |
| `Ctrl+R` | Search your prompt history |
| `Tab` | Focus the transcript, then step through older user messages |
| `Shift+Tab` | Step back toward newer user messages |
| `b` | Fork from the focused message |
| `Ctrl+C` | Interrupt the current turn (press again when idle to quit) |

## Sessions

Listings and unnamed continuation default to the project you start AJ in:

```bash
aj list-threads        # list this project's user threads grouped by session
aj list-threads --full # include full session and thread UUIDs
aj continue            # resume the most recently active unarchived thread
aj continue <id>       # open a thread or a session’s default thread, archived or not
```

To reopen an exact user thread, use its UUID or a unique suffix of at
least eight hexadecimal digits. Sessions still open their first surviving
user thread. AJ refuses ambiguous matches rather than guessing.

```bash
aj continue f340ab12
aj connect http://host:6161 f340ab12
```

Explicit IDs work across projects in the same store. AJ runs a resumed
thread in its recorded directory. If that directory is missing, AJ refuses
to run the thread elsewhere. Exit hints include the full thread ID.

**A remote connection gives access to all projects in the host’s AJ store.**
The default project filter controls what you see, not what you can access.
Use separate `AJ_HOME` directories for separate stores.

Preview a permanent deletion:

```bash
aj delete-thread THREAD_UUID
aj delete-session SESSION_ID
```

Check the counts, then repeat the command with the printed `--confirm REVISION`.
Deleting a thread keeps history used by other threads. Deleting the last
thread deletes the session. A session deletion includes archived threads.
These commands affect the database only. Old JSONL files can still be imported.

A session groups related threads, which can work concurrently. Its sidebar
row opens the default thread: the original thread unless it was deleted,
then the first surviving user thread. Additional threads appear indented
below it, with identifiers and optional tags.

Choose **thread switch** in the command palette to find and view a thread,
or **session new** to start a new session. Switching views does not restart
work. **Thread continue** resumes an interrupted turn.

The thread picker and prompt-history search (`Ctrl+R`) match every term you
type, in any order and ignoring case. Quote a phrase to match it exactly.
The picker searches thread tags and UUIDs, the session label and the full
first prompt on each thread. If a thread has no prompt text, the picker
uses its first goal instead. A leading `#` narrows the search to tags.
Prompt counts exclude inherited history and sub-agent work. Opening the
picker refreshes the list without interrupting your search.

Press `Tab` to focus the transcript and move through earlier user messages.
Press `b` on a focused message to edit it and fork a new thread from that
point, preserving the original. Its first prompt or goal creates the thread.

**Thread tag** names the selected thread. The session row displays the
default thread's tag. Sessions have no separate name.
**Session export** saves one offline HTML file. It opens on the selected
thread. Choose another thread in the sidebar, follow a fork back to its
parent, or search across the session. The file includes archived threads
and tool output, so check the whole session before sharing it. The HTML
and its JSONL download omit provider replay signatures. They are transcripts,
not session backups.

## Features

- **Minimal system prompt.** AJ keeps its built-in prompt deliberately small.
  Replace it with `~/.agents/SYSTEM_PROMPT.md` or
  `~/.claude/SYSTEM_PROMPT.md`. Project and user guidance files are layered on
  top.
- **Skills.** AJ supports skills, discovered from the usual `skills/`
  directories under `.aj/`, `.agents/`, and `.claude/` in your project or home
  directory. Enable or disable them in the config.
- **Queue and steer.** While AJ is working, `Enter` queues a follow-up for when
  the turn finishes, and `Alt+Enter` steers by injecting your message into the
  running turn at the next step.
- **Sub-agents.** AJ can spawn sub-agents and run shell commands or sub-agents
  in the background. Open the agent view (`Alt+A`) to switch between them and
  follow or stop background work.
- **Images.** Paste an image with `Ctrl+V` or drop image files into the
  terminal. Each becomes a removable `[Image #ID]` attachment sent with the
  prompt.
- **Large text pastes.** Large pastes start collapsed. Move Left/Right into
  a paste marker to expand it into editable text.

## Configuration

Configuration lives in `~/.aj/config.toml`. Set `AJ_HOME` to keep all of AJ's
state (config, credentials, sessions, model catalog) in another directory
instead of `~/.aj`. The settings window (open it from
the command palette) covers every option and writes your changes there. You can
also edit the file by hand.

AJ compacts context between turns when it passes `compact_threshold` (default
`0.85` of the context window). Set `auto_compact_during_turn = true` to also
compact within a running turn, between tool calls. It defaults to `false`. If
a compaction fails, the run stops with the history intact.

### Keybindings

Override an action's shortcut in the `[keybindings]` table:

```toml
[keybindings]
"aj.palette.open" = "ctrl+shift+p"
```

Thread controls use `aj.thread.next`, `aj.thread.prev`, `aj.thread.tag`,
`aj.thread.archive` and `aj.thread.toggle_archived`. The fork gesture is
`aj.transcript.fork_message`, and agent view is `aj.agent.view`.
`aj.session.new` still creates a session.

An invalid or conflicting override is rejected with a startup warning.

## Contributing

AJ is a Cargo workspace. See [`CLAUDE.md`](CLAUDE.md) for build/test commands,
the crate layout, and code-style conventions.

## License

[MIT](LICENSE)
