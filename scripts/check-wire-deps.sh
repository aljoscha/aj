#!/usr/bin/env bash
# Guard: aj-wire holds wire models and codecs, and nothing of a session's
# store.
#
# aj-wire is what a host, a client and a gateway share. The entry format
# and the envelope entries travel in are defined once, in aj-session-format, which
# has no store and no I/O. aj-session and aj-wire both build on it, so
# aj-wire has no need of aj-session, and a dependency on it would pull the
# SQLite store into every peer's protocol crate.
#
# We check the direct normal dependencies against an allowlist, so a new
# one is a deliberate decision, and the whole normal closure for the store.
# Dev-dependencies do not leak into a consuming binary.
set -euo pipefail

direct="$(cargo tree -p aj-wire -e normal --depth 1 --all-features --target all --prefix none)"
root="$(printf '%s\n' "$direct" | sed -n '1p')"
if [[ "$root" != "aj-wire "* ]]; then
    echo "error: could not identify aj-wire at the root of its dependency tree" >&2
    exit 1
fi

approved='aj-agent
aj-models
aj-session-format
chrono
serde
serde_json'

direct="$(printf '%s\n' "$direct" | sed '1d' | awk '{print $1}' | LC_ALL=C sort -u)"
unapproved="$(LC_ALL=C comm -23 <(printf '%s\n' "$direct") <(printf '%s\n' "$approved"))"
stale="$(LC_ALL=C comm -13 <(printf '%s\n' "$direct") <(printf '%s\n' "$approved"))"

if [ -n "$unapproved" ]; then
    echo "error: aj-wire has unapproved direct normal dependencies:" >&2
    printf '%s\n' "$unapproved" | sed 's/^/  /' >&2
    echo "aj-wire carries wire models and codecs only. Review the layering and" >&2
    echo "update the allowlist deliberately." >&2
    exit 1
fi

if [ -n "$stale" ]; then
    echo "error: aj-wire's direct dependency allowlist has stale entries:" >&2
    printf '%s\n' "$stale" | sed 's/^/  /' >&2
    exit 1
fi

banned='^(aj-session|rusqlite|libsqlite3-sys)( |$)'
closure="$(cargo tree -p aj-wire -e normal --all-features --target all --prefix none)"
violations="$(printf '%s\n' "$closure" | grep -E "$banned" | LC_ALL=C sort -u || true)"

if [ -n "$violations" ]; then
    echo "error: aj-wire must not depend on the session store, but its" >&2
    echo "dependency closure contains:" >&2
    printf '  %s\n' "$violations" >&2
    exit 1
fi

echo "ok: aj-wire depends on no session store"
