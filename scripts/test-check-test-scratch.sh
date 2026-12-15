#!/usr/bin/env bash
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
fixture="$(mktemp -d)"
trap 'rm -rf "$fixture"' EXIT

mkdir "$fixture/cargo-bin" "$fixture/scan-failure-bin"
cat >"$fixture/cargo-bin/cargo" <<'EOF'
#!/usr/bin/env bash
if [[ -n ${SCRATCH_CARGO_LOG:-} ]]; then
    printf '<%s>' "$@" >>"$SCRATCH_CARGO_LOG"
    printf '\n' >>"$SCRATCH_CARGO_LOG"
fi
[[ -d $HOME && $HOME != "$original_home" && -z $AJ_HOME && -d $TMPDIR ]] || exit 74
case "${SCRATCH_FIXTURE:-clean}" in
    clean) ;;
    test-failure) exit 73 ;;
    allowed)
        mkdir "$TMPDIR/aj-task-lifetime-d4e5f6" "$HOME/.aj"
        touch "$TMPDIR/aj-task-lifetime-d4e5f6/.owner"
        ;;
    file) touch "$TMPDIR/aj-task-lifetime-abcdef" ;;
    unpublished) mkdir "$TMPDIR/aj-task-lifetime-abcdef" ;;
    home-file) touch "$HOME/.aj" ;;
    home-link) ln -s "$TMPDIR" "$HOME/.aj" ;;
    home-write) mkdir "$HOME/.aj"; touch "$HOME/.aj/config.toml" ;;
    lexical)
        mkdir -p \
            "$TMPDIR/aj-task-lifetime-collect-leak" \
            "$TMPDIR/aj-task-lifetime-test-A-leak"
        touch "$TMPDIR/aj-task-lifetime-collect-leak/.owner"
        ;;
    punctuation)
        mkdir -p "$TMPDIR/aj-task-lifetime-a1b2!3"
        touch "$TMPDIR/aj-task-lifetime-a1b2!3/.owner"
        ;;
    newline)
        dir="$TMPDIR/"$'aj-task-lifetime-a1b2c3\n'
        mkdir "$dir"
        touch "$dir/.owner"
        ;;
    *)
        echo "error: unknown scratch fixture ${SCRATCH_FIXTURE}" >&2
        exit 2
        ;;
esac
exit 0
EOF
# Emit no entries, so only the scan status can make the guard fail.
ln -s ../cargo-bin/cargo "$fixture/scan-failure-bin/cargo"
cat >"$fixture/scan-failure-bin/find" <<'EOF'
#!/usr/bin/env bash
echo "injected residue scan failure" >&2
exit 71
EOF
chmod +x "$fixture/cargo-bin/cargo" "$fixture/scan-failure-bin/find"

export original_home="$HOME"
# Assert exactly one invocation with the requested selectors. A duplicated
# status flag is an error in nextest, even when both values are identical.
check_run() {
    local expected=$1
    shift
    : >"$fixture/commands"
    SCRATCH_CARGO_LOG="$fixture/commands" PATH="$fixture/cargo-bin:$PATH" \
        "$repo/scripts/check-test-scratch.sh" "$@" >"$fixture/out"
    printf '%s\n' "$expected" | diff -u - "$fixture/commands"
}

check_run '<nextest><run><--workspace>'
check_run '<nextest><run><--workspace><--features><slow-tests>' --workspace --features slow-tests
check_run '<nextest><run><-p><aj><--test-threads=1><gateway::tests>' -p aj --test-threads=1 gateway::tests
check_run '<nextest><run><--status-level><pass>' --status-level pass
check_run '<nextest><run><-p><aj-agent><--test><code_mode>' -p aj-agent --test code_mode
check_run '<test><--quiet><--doc><--workspace>' --doc
check_run '<test><--quiet><--doc><-p><vaxis><--features><slow-tests>' --doc -p vaxis --features slow-tests

for runner in nextest docs; do
    args=()
    if [[ $runner == docs ]]; then
        args=(--doc)
    fi
    status=0
    SCRATCH_FIXTURE=test-failure PATH="$fixture/cargo-bin:$PATH" \
        "$repo/scripts/check-test-scratch.sh" "${args[@]}" >"$fixture/out" || status=$?
    if [[ $status != 73 ]] || grep -Fq "ok: the suite left no scratch residue" "$fixture/out"; then
        echo "error: scratch guard did not propagate the $runner failure" >&2
        exit 1
    fi
done

scan_stdout="$fixture/scan-stdout"
scan_stderr="$fixture/scan-stderr"
if PATH="$fixture/scan-failure-bin:$PATH" \
    "$repo/scripts/check-test-scratch.sh" >"$scan_stdout" 2>"$scan_stderr"; then
    echo "error: scratch guard accepted a failed residue scan" >&2
    exit 1
fi

if ! grep -Fqx "injected residue scan failure" "$scan_stderr"; then
    echo "error: scratch guard test did not reach the injected scan failure" >&2
    exit 1
fi
if ! grep -Fqx "error: could not scan test scratch space for residue" "$scan_stderr"; then
    echo "error: scratch guard did not name the residue scan failure" >&2
    exit 1
fi
if grep -Fq "the test suite left scratch space behind" "$scan_stderr"; then
    echo "error: scratch guard misreported a scan failure as residue" >&2
    exit 1
fi
if grep -Fq "ok: the suite left no scratch residue" "$scan_stdout" "$scan_stderr"; then
    echo "error: scratch guard reported success after a scan failure" >&2
    exit 1
fi

allowed_stdout="$fixture/allowed-stdout"
allowed_stderr="$fixture/allowed-stderr"
if ! SCRATCH_FIXTURE=allowed PATH="$fixture/cargo-bin:$PATH" \
    "$repo/scripts/check-test-scratch.sh" >"$allowed_stdout" 2>"$allowed_stderr"; then
    echo "error: scratch guard rejected a process-lifetime root" >&2
    exit 1
fi
if ! grep -Fqx "ok: the suite left no scratch residue" "$allowed_stdout"; then
    echo "error: allowed-root case did not report a clean scratch directory" >&2
    exit 1
fi

reject_residue_case() {
    local case_name=$1
    local stdout="$fixture/$case_name-stdout"
    local stderr="$fixture/$case_name-stderr"
    if SCRATCH_FIXTURE="$case_name" PATH="$fixture/cargo-bin:$PATH" \
        "$repo/scripts/check-test-scratch.sh" >"$stdout" 2>"$stderr"; then
        echo "error: scratch guard accepted $case_name residue" >&2
        exit 1
    fi
    if ! grep -Fqx "error: the test suite left scratch space behind:" "$stderr"; then
        echo "error: $case_name root was not classified as residue" >&2
        exit 1
    fi
    if grep -Fq "could not scan test scratch space" "$stderr"; then
        echo "error: $case_name residue was misreported as a scan failure" >&2
        exit 1
    fi
    if grep -Fq "ok: the suite left no scratch residue" "$stdout" "$stderr"; then
        echo "error: scratch guard reported clean after $case_name residue" >&2
        exit 1
    fi
}

for mode in home-file home-link home-write; do
    if SCRATCH_FIXTURE="$mode" PATH="$fixture/cargo-bin:$PATH" \
        "$repo/scripts/check-test-scratch.sh" >"$fixture/out" 2>"$fixture/err"; then
        echo "error: scratch guard accepted $mode" >&2
        exit 1
    fi
    grep -Fqx "error: the test suite wrote into the home directory:" "$fixture/err"
done

reject_residue_case file
reject_residue_case unpublished
reject_residue_case lexical
for name in aj-task-lifetime-collect-leak aj-task-lifetime-test-A-leak; do
    if ! grep -Fqx "  $name" "$fixture/lexical-stderr"; then
        echo "error: scratch guard did not name lexical residue $name" >&2
        exit 1
    fi
done
reject_residue_case punctuation
if ! grep -Fqx "  aj-task-lifetime-a1b2!3" "$fixture/punctuation-stderr"; then
    echo "error: scratch guard did not name same-length punctuation residue" >&2
    exit 1
fi
reject_residue_case newline
if ! grep -Fqx "  aj-task-lifetime-a1b2c3" "$fixture/newline-stderr"; then
    echo "error: scratch guard did not preserve trailing-newline residue" >&2
    exit 1
fi

echo "ok: scratch guard rejects residue scan failures"
echo "ok: scratch guard allows only named process-lifetime roots"
echo "ok: scratch guard runs the selected tests once and propagates failures"
