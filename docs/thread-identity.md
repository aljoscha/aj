# Independently addressable threads

Agreed design, implementation in progress. A thread ID alone should identify a
conversation. Users can still group related conversations in a session.
The host accepts a thread ID for execution, history, environment, accounts
and forking. Clients and gateways still route by session. Validate that
pair at the boundary before dispatching by thread ID.

1. **Terminology.** A user thread is a conversation the user directs. A
   sub-agent thread belongs to the user thread that spawned it. The original
   thread is the first user thread of a session. Its default thread is the
   first surviving user thread. A fork inherits history, not execution
   ownership. Each user thread has its own main agent. The stored and wire
   value `main` does not mean the original or default thread.
2. **Identity.** Threads and entries use UUIDv7. A message shares its entry's
   ID. Provider IDs remain message data. UUIDs do not define history order.
   Use standard 16-byte UUIDs directly as SQLite keys and canonical strings
   in JSON, on the wire and in exports. SQLite row IDs stay internal. The CLI
   and UI show the last eight hex digits of thread IDs, extending them when
   needed. Accept full IDs and unambiguous suffixes. Never guess.
3. **Sessions.** Sessions also use UUIDv7 so one host can address sessions
   across projects. Keep the sidebar's UTC creation time and tag, for example
   `15-33-27 storage-audit`. Preserve the time encoded in legacy session IDs
   during migration. The label is not an address.
4. **Migration.** Assign UUIDv7 IDs to sessions, threads and entries, using
   creation times where available. Rewrite internal references, including
   ancestry, pending work and tasks. Do not retain aliases for any legacy
   IDs. External references to old session, thread and entry IDs will break.
   Only one AJ process may use the store during the identity upgrade. Normal
   writer locks still apply after migration.
5. **Interchange.** Export and import preserve session, thread and entry UUIDs.
   Generate new UUIDs for legacy imports. If any incoming thread or entry
   UUID or the session UUID already exists, reject the entire import with a
   clear error. Do not merge histories or silently create a copy.
6. **CLI addressing.** `aj continue <id>` and `aj connect <url> <id>` accept
   a user thread ID directly. Keep session IDs as a convenience that opens
   the first surviving user thread. Remove the separate `--thread` selector.
7. **Project scope.** Resolve explicit local thread IDs and check suffix
   ambiguity across the store. Keep listings and implicit continuation
   project-scoped. Finding a thread does not by itself establish which
   directory is safe to run it in.
8. **Working directory.** Each new user thread records its working directory.
   Forks inherit it. Explicit continuation restores it, even from another
   project. If the directory is missing, report the error rather than running
   elsewhere. A legacy thread without a recorded directory must first resume
   in its project. Record its working directory then.
9. **Working directories on import.** Omit the working directory from export
   metadata. Assign the destination working directory to every imported user
   thread. Paths in conversation history remain part of the history and do
   not determine where a thread runs.
10. **Host scope.** A host serves all projects in its AJ store, including
    over remote connections. Its startup directory is the default for new
    conversations. Each running thread uses its own working directory for
    tools, project configuration and skill discovery. Project filters narrow
    what clients see by default, not what they can access.
11. **Discovery.** Only SQLite sessions are listed, opened and exported.
    Legacy files and their sidecars are read only by explicit file commands.
    Remember migrated sources permanently by project and original filename
    stem, even after deletion. These records are not session aliases.
12. **Execution ownership.** A session groups related threads for discovery
    and navigation. Each user thread owns its writer, journal, runtime,
    recovery, tasks and sub-agents. Different processes may run siblings.
    Failure or shutdown of one thread does not stop another.
13. **Frozen inheritance.** Fork from committed history without opening or
    locking the source runtime. Inherit entries by reference up to the
    selected historical position, not the time of creation. This includes
    read-only sub-agent transcripts. Show unfinished inherited runs as
    historical, without inventing a conclusion. Later work, notifications
    and costs stay with the owner. Preserve the model context at the fork.
14. **Deletion.** Require exclusive ownership of the thread being deleted,
    not its siblings. Retain all history surviving threads need. Deleting a
    session requires every surviving user thread and is all or nothing.
15. **Sub-agent numbers.** Each user thread allocates numbers independently,
    starting above the highest number in its inherited history. Siblings
    may reuse numbers. UUIDs identify the sub-agent threads.
16. **Fork settings.** Start from the destination project's effective defaults,
    apply the settings recorded through the selected point, then explicit
    fork overrides. Never borrow later settings from the source. Both an
    entry and a "before" target must belong to the source history.
