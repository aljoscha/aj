#!/usr/bin/env bash
# Guard: the test suite must not leave scratch files behind.
#
# Run the whole suite with `TMPDIR` pointed at an empty directory and fail if
# anything is still in it afterwards. Scratch space belongs to an owning guard
# (`TempDir`), so residue means some test handed out a bare path, or dropped its
# guard while something was still writing. Both have bitten this project, and
# both are invisible until /tmp fills up.
#
# The tests also run with `HOME` pointed at an empty directory, so they cannot
# depend on the developer's own `~/.aj`.
#
# The suite is built first, under the ambient temp directory, so that rustc's
# own scratch files are not mistaken for a test's.
# Arguments are passed to cargo nextest run. With no arguments, the guard runs
# the fast workspace suite with nextest's default parallelism.
# Pass --workspace --features slow-tests to include the slow tier, without
# enabling opt-in tests that need live credentials or external infrastructure.
# Pass --doc as the first argument to run doctests with cargo test instead,
# since nextest does not run them. Remaining arguments then go to cargo test.
set -euo pipefail

run="$(mktemp -d)"
trap 'rm -rf "$run"' EXIT
scratch="$run/tmp"
home="$run/home"
scan="$run/scan"
mkdir "$scratch" "$home"

# The tests run with an empty home directory. Code under test reads user state
# from `~/.aj`, such as the model catalog, custom models, and skills, and a
# test that reaches it would otherwise pass or fail by what the developer
# happens to keep there. A test must also write nothing there: under a plain
# test invocation the home is the developer's own, with their sessions and the
# output of their background tasks. So the home must hold nothing afterwards
# but an empty `~/.aj`, which resolving a config path creates. `AJ_HOME` is
# emptied so that state stays under this home. The toolchain is
# found through the real home, so its locations are pinned before `HOME` moves.
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
runner=(cargo nextest run)
if [[ ${1:-} == --doc ]]; then
    shift
    runner=(cargo test --quiet)
fi
if (( $# == 0 )); then
    set -- --workspace
fi
"${runner[@]}" --no-run "$@"
if [[ ${runner[1]} == test ]]; then
    runner+=(--doc)
else
    runner+=(--status-level fail)
fi
HOME="$home" AJ_HOME="" TMPDIR="$scratch" "${runner[@]}" "$@"

# Bash does not propagate a process substitution's status through its reader,
# so materialize the NUL stream before accepting an empty scan as clean.
if ! find "$scratch" -mindepth 1 -maxdepth 1 -print0 >"$scan"; then
    echo "error: could not scan test scratch space for residue" >&2
    exit 1
fi

residue=()
while IFS= read -r -d '' entry; do
    # Detached fixtures can write until process exit. Only real roots
    # published by aj_agent::test_scratch may survive the suite.
    name="${entry##*/}"
    if [[ $name =~ ^aj-task-lifetime-[0123456789abcdef]{6}$ &&
          -d $entry && ! -L $entry && -f $entry/.owner && ! -L $entry/.owner ]]; then
        continue
    fi
    residue+=("$name")
done <"$scan"

if [ ${#residue[@]} -ne 0 ]; then
    echo "error: the test suite left scratch space behind:" >&2
    printf '  %s\n' "${residue[@]}" >&2
    echo >&2
    echo "A test helper must return an owning guard (tempfile::TempDir), not a" >&2
    echo "bare path, and the guard has to outlive every use of the directory." >&2
    echo "Manual teardown is not cleanup: a failing assertion skips it." >&2
    exit 1
fi

if ! find "$home" -mindepth 1 -print0 >"$scan"; then
    echo "error: could not scan test home for residue" >&2
    exit 1
fi

written=()
while IFS= read -r -d '' entry; do
    # Resolving a config path may create ~/.aj. Its contents still count.
    if [[ $entry == "$home/.aj" && -d $entry && ! -L $entry ]]; then
        continue
    fi
    written+=("~${entry#"$home"}")
done <"$scan"

if [ "${#written[@]}" -ne 0 ]; then
    echo "error: the test suite wrote into the home directory:" >&2
    printf '  %s\n' "${written[@]:0:20}" >&2
    echo >&2
    echo "A test's state belongs under a directory the test owns. A host under" >&2
    echo "test takes every path from its store or its config, never from HOME." >&2
    exit 1
fi

echo "ok: the suite left no scratch residue"
