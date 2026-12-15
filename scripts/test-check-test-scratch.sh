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
[[ -n $AJ_TEST_RUN_DIR && -d $AJ_TEST_RUN_DIR && -z $AJ_HOME &&
   -d $HOME && $HOME != "$original_home" && -d $TMPDIR ]] || exit 74
case "${SCRATCH_FIXTURE:-clean}" in
    clean) ;;
    test-failure) exit 73 ;;
    allowed)
        mkdir "$AJ_TEST_RUN_DIR/aj-test-processes" "$HOME/.aj"
        echo "$AJ_TEST_RUN_DIR" >"$run_log"
        ;;
    lookalike)
        mkdir "$TMPDIR/aj-task-lifetime-abcdef"
        touch "$TMPDIR/aj-task-lifetime-abcdef/.owner"
        ;;
    home-file) touch "$HOME/.aj" ;;
    home-link) ln -s "$TMPDIR" "$HOME/.aj" ;;
    home-write) mkdir "$HOME/.aj"; touch "$HOME/.aj/config.toml" ;;
    *)
        echo "error: unknown scratch fixture ${SCRATCH_FIXTURE}" >&2
        exit 2
        ;;
esac
exit 0
EOF
# Fail either scan with no output. An empty stream alone cannot mean success.
ln -s ../cargo-bin/cargo "$fixture/scan-failure-bin/cargo"
export real_find
real_find=$(command -v find)
cat >"$fixture/scan-failure-bin/find" <<'EOF'
#!/usr/bin/env bash
if [[ $1 == */"$fail_scan" ]]; then
    exit 71
fi
exec "$real_find" "$@"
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

for scan in tmp home; do
    if fail_scan=$scan PATH="$fixture/scan-failure-bin:$PATH" \
        "$repo/scripts/check-test-scratch.sh" >"$fixture/out" 2>"$fixture/err"; then
        echo "error: scratch guard accepted a failed $scan scan" >&2
        exit 1
    fi
    grep -Fq 'could not scan' "$fixture/err"
done

run_log="$fixture/run" SCRATCH_FIXTURE=allowed PATH="$fixture/cargo-bin:$PATH" \
    "$repo/scripts/check-test-scratch.sh" >"$fixture/out"
grep -Fqx "ok: the suite left no scratch residue" "$fixture/out"
read -r run <"$fixture/run"
[[ ! -e $run ]] || { echo "error: test run directory survived" >&2; exit 1; }

for mode in home-file home-link home-write lookalike; do
    if SCRATCH_FIXTURE="$mode" PATH="$fixture/cargo-bin:$PATH" \
        "$repo/scripts/check-test-scratch.sh" >"$fixture/out" 2>"$fixture/err"; then
        echo "error: scratch guard accepted $mode" >&2
        exit 1
    fi
    if [[ $mode == lookalike ]]; then
        grep -Fqx '  aj-task-lifetime-abcdef' "$fixture/err"
    else
        grep -Fqx "error: the test suite wrote into the home directory:" "$fixture/err"
    fi
done

echo "ok: scratch guard checks both directories and cleans up process fixtures"
echo "ok: scratch guard runs the selected tests once and propagates failures"
