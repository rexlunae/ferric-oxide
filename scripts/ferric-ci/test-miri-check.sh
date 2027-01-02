#!/usr/bin/env bash
# Regression tests for scripts/ferric-ci/miri-check.sh using a disposable repo,
# linked Git worktree, and mocked `cargo` binary.
set -euo pipefail

script="$(CDPATH= cd -- "$(dirname "${BASH_SOURCE[0]}")" && pwd)/miri-check.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

fake_bin="$work/bin"
mkdir -p "$fake_bin"

cat > "$fake_bin/cargo" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
if [ "${1:-}" = "+nightly-test" ]; then
    shift
fi
if [ "${1:-}" = "miri" ] && [ "${2:-}" = "--version" ]; then
    if [ "${FAKE_MIRI_MISSING:-0}" = "1" ]; then
        echo "error: 'cargo-miri' is not installed for the toolchain" >&2
        exit 1
    fi
    echo "miri 0.1.0 (fake)"
    exit 0
fi
printf 'CARGO_TARGET_DIR=%s\n' "${CARGO_TARGET_DIR:-<unset>}" > "$FAKE_CARGO_LOG"
printf 'ARGS=%s\n' "$*" >> "$FAKE_CARGO_LOG"
SH
chmod +x "$fake_bin/cargo"

fail() {
    echo "FAIL: $*" >&2
    [ -f "$work/out" ] && cat "$work/out" >&2
    exit 1
}

# Create a real Git repo and a linked worktree to exercise worktree isolation.
main_repo="$work/main-repo"
wt_repo="$work/linked-wt"
mkdir -p "$main_repo"
git -C "$main_repo" init -q -b main
git -C "$main_repo" config user.email "test@example.com"
git -C "$main_repo" config user.name "Test"
touch "$main_repo/README.md"
git -C "$main_repo" add README.md
git -C "$main_repo" commit -q -m "init"
git -C "$main_repo" worktree add -q -b wt-branch "$wt_repo"

# 1. Missing args and --help.
if env PATH="$fake_bin:$PATH" bash "$script" > "$work/out" 2>&1; then
    fail "expected non-zero exit with no arguments"
fi
grep -q "Usage:" "$work/out" || fail "missing usage text on empty arguments"

env PATH="$fake_bin:$PATH" bash "$script" --help > "$work/out" 2>&1 || fail "--help failed"
grep -q "Usage:" "$work/out" || fail "--help did not print usage"
echo "PASS: usage and --help"

# 2. Missing cargo-miri component produces a clear, actionable message.
if (cd "$wt_repo" && env -u CARGO_TARGET_DIR PATH="$fake_bin:$PATH" FAKE_MIRI_MISSING=1 \
    FAKE_CARGO_LOG="$work/cargo.log" bash "$script" --locked -p demo) > "$work/out" 2>&1; then
    fail "expected failure when cargo miri is unavailable"
fi
grep -q "rustup component add miri" "$work/out" || fail "missing actionable rustup hint"
echo "PASS: missing miri component hint"

# 3. Default per-worktree target dir when CARGO_TARGET_DIR is unset.
(cd "$wt_repo" && env -u CARGO_TARGET_DIR -u FERRIC_MIRI_TARGET_DIR PATH="$fake_bin:$PATH" \
    FAKE_CARGO_LOG="$work/cargo.log" bash "$script" --locked -p demo --features alloc) > "$work/out" 2>&1
expected_wt_target="$(python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$wt_repo")/target/miri"
grep -q "CARGO_TARGET_DIR=$expected_wt_target" "$work/out" || fail "did not print per-worktree target dir"
grep -q "^CARGO_TARGET_DIR=$expected_wt_target$" "$work/cargo.log" || fail "did not export per-worktree target dir"
grep -q "^ARGS=miri test --locked -p demo --features alloc$" "$work/cargo.log" || fail "unexpected cargo args"
echo "PASS: default per-worktree target dir"

# 4. Linked worktree isolates from inherited shared main-repo CARGO_TARGET_DIR.
(cd "$wt_repo" && env -u FERRIC_MIRI_TARGET_DIR CARGO_TARGET_DIR="$main_repo/target" PATH="$fake_bin:$PATH" \
    FAKE_CARGO_LOG="$work/cargo.log" bash "$script" --locked -p demo) > "$work/out" 2>&1
grep -q "isolating from shared worktree" "$work/out" || fail "missing isolation notice"
grep -q "^CARGO_TARGET_DIR=$expected_wt_target$" "$work/cargo.log" || fail "did not isolate linked worktree from shared target dir"
echo "PASS: linked worktree isolates from shared main-repo CARGO_TARGET_DIR"

# 5. Explicit custom CARGO_TARGET_DIR, FERRIC_MIRI_TARGET_DIR, and --target-dir are honored.
custom_target="$work/custom-miri"
(cd "$wt_repo" && env -u FERRIC_MIRI_TARGET_DIR CARGO_TARGET_DIR="$custom_target" PATH="$fake_bin:$PATH" \
    FAKE_CARGO_LOG="$work/cargo.log" bash "$script" --locked -p demo) > "$work/out" 2>&1
grep -q "^CARGO_TARGET_DIR=$custom_target$" "$work/cargo.log" || fail "custom CARGO_TARGET_DIR not honored"

override_target="$work/override-miri"
(cd "$wt_repo" && env CARGO_TARGET_DIR="$main_repo/target" FERRIC_MIRI_TARGET_DIR="$override_target" PATH="$fake_bin:$PATH" \
    FAKE_CARGO_LOG="$work/cargo.log" bash "$script" --locked -p demo) > "$work/out" 2>&1
grep -q "^CARGO_TARGET_DIR=$override_target$" "$work/cargo.log" || fail "FERRIC_MIRI_TARGET_DIR not honored"

cli_target="$work/cli-miri"
(cd "$wt_repo" && env -u CARGO_TARGET_DIR -u FERRIC_MIRI_TARGET_DIR PATH="$fake_bin:$PATH" \
    FAKE_CARGO_LOG="$work/cargo.log" bash "$script" --target-dir "$cli_target" --locked -p demo) > "$work/out" 2>&1
grep -q "CARGO_TARGET_DIR=$cli_target" "$work/out" || fail "--target-dir not resolved"

cli_eq_target="$work/cli-eq-miri"
(cd "$wt_repo" && env -u CARGO_TARGET_DIR -u FERRIC_MIRI_TARGET_DIR PATH="$fake_bin:$PATH" \
    FAKE_CARGO_LOG="$work/cargo.log" bash "$script" "--target-dir=$cli_eq_target" --locked -p demo) > "$work/out" 2>&1
grep -q "CARGO_TARGET_DIR=$cli_eq_target" "$work/out" || fail "--target-dir= not resolved"

# `--target-dir` after `--` belongs to the test binary, not Cargo.
(cd "$wt_repo" && env -u CARGO_TARGET_DIR -u FERRIC_MIRI_TARGET_DIR PATH="$fake_bin:$PATH" \
    FAKE_CARGO_LOG="$work/cargo.log" bash "$script" --locked -p demo -- --target-dir /ignored) > "$work/out" 2>&1
grep -q "CARGO_TARGET_DIR=$expected_wt_target" "$work/out" || fail "--target-dir after -- was misinterpreted"

# Invoking from a subdirectory still defaults to `<worktree_root>/target/miri`.
mkdir -p "$wt_repo/crates/sub"
(cd "$wt_repo/crates/sub" && env -u FERRIC_MIRI_TARGET_DIR CARGO_TARGET_DIR="$main_repo/target" PATH="$fake_bin:$PATH" \
    FAKE_CARGO_LOG="$work/cargo.log" bash "$script" --locked -p demo) > "$work/out" 2>&1
grep -q "^CARGO_TARGET_DIR=$expected_wt_target$" "$work/cargo.log" || fail "subdirectory invocation did not resolve worktree root"
echo "PASS: explicit target-dir overrides and subdirectory resolution"

# 6. Stale runner JSON cleanup + preservation of valid/non-runner files + symlink safety.
outside_dir="$work/outside"
mkdir -p "$outside_dir"
stale_outside="$outside_dir/outside-stale-runner"
cat > "$stale_outside" <<'JSON'
{"RunWith":{"args":[],"env":[],"current_dir":"/nonexistent/worktree/path","stdin":[]}}
JSON

clean_target="$work/clean-miri"
deps_dir="$clean_target/miri/x86_64-unknown-linux-gnu/debug/deps"
fp_dir="$clean_target/miri/x86_64-unknown-linux-gnu/debug/.fingerprint/demo-123"
mkdir -p "$deps_dir" "$fp_dir"

# 6a. Real cargo-miri Unix-byte-array stale current_dir (extensionless).
python3 - "$deps_dir/demo_stale_unix-1111111111111111" <<'PY'
import json, sys
data = {
    "RunWith": {
        "args": ["--crate-name", "demo", "src/lib.rs"],
        "env": [],
        "current_dir": {"Unix": list(b"/nonexistent/worktree/path")},
        "stdin": [],
    }
}
with open(sys.argv[1], "w") as f:
    json.dump(data, f)
PY

# 6b. String current_dir bogus .json runner directly under resolved target dir.
cat > "$clean_target/bogus-runner.json" <<'JSON'
{"RunWith":{"args":[],"env":[],"current_dir":"/nonexistent/worktree/path","stdin":[]}}
JSON

# 6c. Valid current_dir, but stale CARGO_MANIFEST_DIR in env.
python3 - "$deps_dir/demo_stale_env-2222222222222222" "$wt_repo" <<'PY'
import json, sys
data = {
    "RunWith": {
        "args": [],
        "env": [
            [{"Unix": list(b"CARGO_MANIFEST_DIR")}, {"Unix": list(b"/nonexistent/worktree/path/crates/demo")}],
        ],
        "current_dir": {"Unix": list(sys.argv[2].encode())},
        "stdin": [],
    }
}
with open(sys.argv[1], "w") as f:
    json.dump(data, f)
PY

# 6d. Valid current_dir, but missing --extern path in args.
python3 - "$deps_dir/demo_stale_extern-3333333333333333" "$wt_repo" <<'PY'
import json, sys
data = {
    "RunWith": {
        "args": ["--extern", "dep=/nonexistent/worktree/path/libdep.rlib"],
        "env": [],
        "current_dir": {"Unix": list(sys.argv[2].encode())},
        "stdin": [],
    }
}
with open(sys.argv[1], "w") as f:
    json.dump(data, f)
PY

# 6e. Valid runner JSON referencing existing paths MUST be preserved.
touch "$wt_repo/valid_src.rs"
python3 - "$deps_dir/demo_valid-4444444444444444" "$wt_repo" <<'PY'
import json, sys
data = {
    "RunWith": {
        "args": ["--crate-name", "demo", "valid_src.rs"],
        "env": [
            [{"Unix": list(b"CARGO_MANIFEST_DIR")}, {"Unix": list(sys.argv[2].encode())}],
        ],
        "current_dir": {"Unix": list(sys.argv[2].encode())},
        "stdin": [],
    }
}
with open(sys.argv[1], "w") as f:
    json.dump(data, f)
PY

# 6f. Non-runner JSONs (.rustc_info.json, .fingerprint/*.json, unrelated JSON) MUST be preserved.
echo '{"rustc":"ok"}' > "$clean_target/miri/.rustc_info.json"
echo '{"rustc":123}' > "$fp_dir/test-lib-demo.json"
echo '{"other":"/nonexistent/worktree/path"}' > "$deps_dir/unrelated.json"

# 6g. Symlinks pointing outside target dir MUST NOT be followed or delete outside files.
ln -s "$stale_outside" "$deps_dir/symlink-to-outside-file"
ln -s "$outside_dir" "$clean_target/symlink-to-outside-dir"

(cd "$wt_repo" && env -u FERRIC_MIRI_TARGET_DIR CARGO_TARGET_DIR="$clean_target" PATH="$fake_bin:$PATH" \
    FAKE_CARGO_LOG="$work/cargo.log" bash "$script" --locked -p demo) > "$work/out" 2>&1

[ ! -e "$deps_dir/demo_stale_unix-1111111111111111" ] || fail "stale Unix runner JSON was not removed"
[ ! -e "$clean_target/bogus-runner.json" ] || fail "stale bogus .json runner was not removed"
[ ! -e "$deps_dir/demo_stale_env-2222222222222222" ] || fail "stale CARGO_MANIFEST_DIR runner JSON was not removed"
[ ! -e "$deps_dir/demo_stale_extern-3333333333333333" ] || fail "stale --extern runner JSON was not removed"

[ -f "$deps_dir/demo_valid-4444444444444444" ] || fail "valid runner JSON was removed"
[ -f "$clean_target/miri/.rustc_info.json" ] || fail ".rustc_info.json was removed"
[ -f "$fp_dir/test-lib-demo.json" ] || fail "fingerprint JSON was removed"
[ -f "$deps_dir/unrelated.json" ] || fail "unrelated JSON was removed"
[ -f "$stale_outside" ] || fail "outside file referenced through symlink was removed"
[ -L "$deps_dir/symlink-to-outside-file" ] || fail "symlink inside target dir was removed"
[ -L "$clean_target/symlink-to-outside-dir" ] || fail "directory symlink inside target dir was removed"
echo "PASS: stale runner cleanup, preservation, and symlink safety"

# 7. Refuses '/' as CARGO_TARGET_DIR.
if (cd "$wt_repo" && env -u FERRIC_MIRI_TARGET_DIR CARGO_TARGET_DIR="/" PATH="$fake_bin:$PATH" \
    FAKE_CARGO_LOG="$work/cargo.log" bash "$script" --locked -p demo) > "$work/out" 2>&1; then
    fail "expected refusal for CARGO_TARGET_DIR=/"
fi
grep -q "refusing to use '/'" "$work/out" || fail "missing '/' refusal message"
echo "PASS: refuses '/' as CARGO_TARGET_DIR"

# 8. Optional +toolchain prefix passes through cleanly.
(cd "$wt_repo" && env -u CARGO_TARGET_DIR -u FERRIC_MIRI_TARGET_DIR PATH="$fake_bin:$PATH" \
    FAKE_CARGO_LOG="$work/cargo.log" bash "$script" +nightly-test --locked -p demo) > "$work/out" 2>&1
grep -q "^ARGS=miri test --locked -p demo$" "$work/cargo.log" || fail "+toolchain pass-through failed"
echo "PASS: +toolchain pass-through"
