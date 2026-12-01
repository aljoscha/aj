# Session environment

A session environment is a map of variables laid over the environment its
tool processes inherit. It can be supplied when a session is created and
edited afterwards. It belongs to the branch, like the inference settings.

## Editing

The `env` command in the command palette opens **Session environment**, a
list of key and value rows:

- Enter on a variable opens its value editor. Enter confirms, Escape cancels.
- **Add variable** asks for a name and then a value. An existing name is
  edited through its row.
- The settings clear binding (Ctrl+X by default) removes the selected
  variable. Saving an empty value keeps the variable with an empty value.
- Each confirmed edit applies by itself, once the host accepts it. A refusal
  is shown. Escape closes the list.

The one-line field editors use JSON string escapes without enclosing quotes.
Ordinary text and spaces are literal. A newline is `\n`, a tab is `\t`, a
backslash is `\\`, and a quote is `\"`. Non-ASCII text is displayed as
Unicode escapes. An invalid escape or entry leaves the field open to correct.

An edit is refused while any agent or task is running. An unchanged value or
the removal of an absent key stores nothing.

While a branch is being drafted from an earlier message, the command shows a
notice and opens nothing. The new branch starts with the map at its fork
point, and the command edits it after the branch's first message.

## Branches

Each change stores the complete resulting map, and the last change on the
branch wins. An empty map clears the overlay. A branch inherits the map at
its fork point, and later changes on one branch do not reach another. A head
switch restores the map of the branch it moves to. Opening a session
restores the map of the branch it lands on, not the `--env` values of the
launching process.

## Layering

In a tool process, later layers win:

1. The environment the host process inherited, including loaded `.env`
   files.
2. The branch's session map.
3. The tool's fixed overrides, such as `TERM=dumb`, `NO_COLOR=1` and
   `AGENT=aj`.

Removing a session key exposes any inherited value. It does not unset a
variable of the host process. An accepted edit applies to the tool calls the
main agent and its sub-agents start afterwards. It cannot change a process
that is already running. The system prompt's `<env>` block is unrelated to
this map.

## Validation

Keys are case-sensitive. A key must be non-empty and contain neither `=` nor
NUL. A value may be empty and must not contain NUL. The same rules apply at
create, at edit and when a session is opened or imported. A session with an
invalid stored map is refused.

## `--env`

`--env KEY=VALUE` is a repeatable launch flag on local runs, `continue` and
`connect`. It splits at the first equals sign and refuses duplicate keys, a
missing equals sign and invalid entries. It has no environment variable
binding and no `config.toml` equivalent.

The map applies to the sessions the invocation creates, including new
sessions created later in the TUI. Sessions that other clients create on the
same host do not get it. A session that is continued or attached keeps its
own map, and a notice says the flag did not edit it. `serve`, `gateway` and
the utility commands refuse `--env`.

## Who sees values

A client is trusted with environment values. An environment entry reaches it
as stored, and the environment routes of the
[remote-control spec](remote-control-spec.md), sections 5.6 and 5.7, read and
edit the map. A host that does not serve them produces a notice, not an empty
map. Notices name keys only.

The HTML export replaces every value with `[redacted]`, because the page is
made to be shared. The JSONL export keeps the values.

