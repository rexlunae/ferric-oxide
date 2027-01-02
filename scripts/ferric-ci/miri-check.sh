#!/usr/bin/env bash
# Worktree-safe wrapper around `cargo miri test`.
#
# `cargo miri` writes JSON runner stubs under `<CARGO_TARGET_DIR>/miri/` that
# record the originating worktree's `current_dir`, manifest paths, and crate
# paths. Sharing a Miri target directory across Git worktrees causes
# `cargo miri test` to panic (`No such file or directory`) once an earlier
# worktree is removed.
#
# This wrapper:
#   1. Checks that `cargo miri` is installed and prints an actionable hint if
#      the `miri` rustup component is missing.
#   2. Defaults `CARGO_TARGET_DIR` to a per-worktree directory
#      (`<worktree_root>/target/miri`) when unset, and isolates linked Git
#      worktrees from an inherited shared main-checkout `CARGO_TARGET_DIR`
#      (`<main_repo_root>/target`). Explicit overrides via
#      `FERRIC_MIRI_TARGET_DIR`, a custom `CARGO_TARGET_DIR`, or `--target-dir`
#      are honored.
#   3. Scans the resolved target directory for stale Miri `RunWith` runner JSON
#      files whose referenced paths no longer exist and removes only those
#      files inside the resolved target directory.
#   4. Executes `cargo miri test "$@"`.
#
# Usage:
#   bash scripts/ferric-ci/miri-check.sh <cargo miri test args...>
#   bash scripts/ferric-ci/miri-check.sh --locked -p ferric-sched-core --features alloc
#   bash scripts/ferric-ci/miri-check.sh --locked --manifest-path crates/kernel/tests/Cargo.toml --all-features
set -euo pipefail

usage() {
    cat <<'EOF'
Usage: scripts/ferric-ci/miri-check.sh [+toolchain] <cargo miri test args...>

Run `cargo miri test` with a worktree-safe target directory and automatic
cleanup of stale Miri runner JSON files.

Examples:
  bash scripts/ferric-ci/miri-check.sh --locked -p ferric-aligned-buffer
  bash scripts/ferric-ci/miri-check.sh --locked -p ferric-sched-core --features alloc
  bash scripts/ferric-ci/miri-check.sh --locked --manifest-path crates/kernel/tests/Cargo.toml --all-features

Environment:
  CARGO_TARGET_DIR        Honored when explicitly set, except that inside a
                          linked Git worktree an inherited `<main_repo>/target`
                          shared cache is isolated to `<worktree>/target/miri`.
  FERRIC_MIRI_TARGET_DIR  Unconditionally overrides the Miri target directory
                          unless `--target-dir` is passed on the command line.
EOF
}

if [ "$#" -eq 0 ]; then
    usage >&2
    exit 2
fi

if [ "$#" -eq 1 ] && { [ "$1" = "-h" ] || [ "$1" = "--help" ]; }; then
    usage
    exit 0
fi

toolchain_arg=""
if [[ "$1" == +* ]]; then
    toolchain_arg="$1"
    shift
    if [ "$#" -eq 0 ]; then
        usage >&2
        exit 2
    fi
fi

if ! command -v cargo >/dev/null 2>&1; then
    echo "miri-check: \`cargo\` was not found in PATH." >&2
    echo "Install the declared Rust toolchain and Miri component (see rust-toolchain.toml):" >&2
    echo "  rustup component add miri" >&2
    exit 1
fi

if ! command -v python3 >/dev/null 2>&1; then
    echo "miri-check: \`python3\` is required to resolve target paths and prune stale Miri runner files." >&2
    exit 1
fi

if [ -n "$toolchain_arg" ]; then
    cargo_cmd=(cargo "$toolchain_arg")
    install_hint="rustup component add --toolchain ${toolchain_arg#+} miri"
else
    cargo_cmd=(cargo)
    install_hint="rustup component add miri"
fi

if ! "${cargo_cmd[@]}" miri --version >/dev/null 2>&1; then
    echo "miri-check: \`cargo miri\` is not available for the active toolchain." >&2
    echo "Install the Miri component for this repository's toolchain (see rust-toolchain.toml):" >&2
    echo "  $install_hint" >&2
    exit 1
fi

normalize_path() {
    python3 -c 'import os, sys; print(os.path.realpath(sys.argv[1]))' "$1"
}

# Detect an explicit `--target-dir` argument before `--` so cleanup targets the
# same directory Cargo will actually use.
cli_target_dir=""
prev_was_target_dir=0
for arg in "$@"; do
    if [ "$prev_was_target_dir" -eq 1 ]; then
        cli_target_dir="$arg"
        prev_was_target_dir=0
        continue
    fi
    case "$arg" in
        --) break ;;
        --target-dir) prev_was_target_dir=1 ;;
        --target-dir=*) cli_target_dir="${arg#--target-dir=}" ;;
    esac
done

worktree_root="$(git rev-parse --show-toplevel 2>/dev/null || pwd -P)"
worktree_root="$(normalize_path "$worktree_root")"
default_target_dir="$worktree_root/target/miri"

main_repo_root=""
git_dir="$(git rev-parse --git-dir 2>/dev/null || true)"
git_common_dir="$(git rev-parse --git-common-dir 2>/dev/null || true)"
if [ -n "$git_dir" ] && [ -n "$git_common_dir" ]; then
    git_dir_abs="$(normalize_path "$git_dir")"
    git_common_abs="$(normalize_path "$git_common_dir")"
    if [ "$git_dir_abs" != "$git_common_abs" ] && [ "$(basename "$git_common_abs")" = ".git" ]; then
        main_repo_root="$(dirname "$git_common_abs")"
    fi
fi

if [ -n "$cli_target_dir" ]; then
    resolved_target_dir="$(normalize_path "$cli_target_dir")"
elif [ -n "${FERRIC_MIRI_TARGET_DIR:-}" ]; then
    resolved_target_dir="$(normalize_path "$FERRIC_MIRI_TARGET_DIR")"
    export CARGO_TARGET_DIR="$resolved_target_dir"
elif [ -n "${CARGO_TARGET_DIR:-}" ]; then
    caller_target_dir="$(normalize_path "$CARGO_TARGET_DIR")"
    if [ -n "$main_repo_root" ] && [ "$caller_target_dir" = "$main_repo_root/target" ]; then
        echo "miri-check: isolating from shared worktree CARGO_TARGET_DIR=$caller_target_dir (set FERRIC_MIRI_TARGET_DIR to override)"
        resolved_target_dir="$default_target_dir"
        export CARGO_TARGET_DIR="$resolved_target_dir"
    else
        resolved_target_dir="$caller_target_dir"
        export CARGO_TARGET_DIR="$resolved_target_dir"
    fi
else
    resolved_target_dir="$default_target_dir"
    export CARGO_TARGET_DIR="$resolved_target_dir"
fi

if [ "$resolved_target_dir" = "/" ]; then
    echo "miri-check: refusing to use '/' as CARGO_TARGET_DIR" >&2
    exit 1
fi

echo "miri-check: CARGO_TARGET_DIR=$resolved_target_dir"

if [ -d "$resolved_target_dir" ]; then
    python3 - "$resolved_target_dir" <<'PY'
import json
import os
import stat
import sys

root = os.path.realpath(sys.argv[1])
if not root or root == os.path.sep or not os.path.isdir(root):
    sys.exit(0)

SKIP_DIRS = {".fingerprint", "incremental", "doc", "build", "tmp"}
SKIP_NAMES = {
    "CACHEDIR.TAG",
    ".rustc_info.json",
    ".rustdoc_fingerprint.json",
    ".future-incompat-report.json",
    ".cargo-lock",
    ".cargo-build-lock",
    ".cargo-artifact-lock",
}
SKIP_EXTS = {
    ".d", ".rlib", ".rmeta", ".so", ".a", ".o", ".rcgu", ".lock", ".timestamp",
    ".bc", ".ll", ".s", ".mir", ".bin", ".img", ".iso", ".elf", ".efi",
    ".pdb", ".dSYM", ".rs", ".c", ".h", ".toml", ".md", ".txt", ".html",
    ".css", ".js", ".svg", ".png", ".woff2",
}
FLAGS_WITH_VALUE = {
    "--crate-name", "--crate-type", "--edition", "--emit", "--error-format",
    "--json", "--diagnostic-width", "--target", "--cfg", "--check-cfg",
    "--cap-lints", "--remap-path-prefix", "--sysroot", "--color",
    "-C", "-L", "-l", "-o", "-A", "-W", "-D", "-F", "-Z",
}
MAX_RUNNER_BYTES = 4 * 1024 * 1024


def decode_os_string(value):
    if isinstance(value, str):
        return value
    if isinstance(value, dict):
        unix_bytes = value.get("Unix")
        if isinstance(unix_bytes, list):
            try:
                return os.fsdecode(bytes(unix_bytes))
            except (TypeError, ValueError):
                return None
    return None


def find_stale_reason(run_with):
    current_dir = decode_os_string(run_with.get("current_dir"))
    if current_dir and not os.path.exists(current_dir):
        return f"missing current_dir {current_dir}"

    env_entries = run_with.get("env")
    if isinstance(env_entries, list):
        for entry in env_entries:
            if not isinstance(entry, list) or len(entry) != 2:
                continue
            key = decode_os_string(entry[0])
            if key not in ("CARGO_MANIFEST_DIR", "CARGO_MANIFEST_PATH"):
                continue
            val = decode_os_string(entry[1])
            if val and not os.path.exists(val):
                return f"missing {key} {val}"

    args = run_with.get("args")
    if isinstance(args, list):
        i = 0
        while i < len(args):
            arg = args[i]
            if not isinstance(arg, str):
                i += 1
                continue
            if arg == "--out-dir" and i + 1 < len(args):
                path = args[i + 1]
                if isinstance(path, str) and path and not os.path.exists(path):
                    return f"missing --out-dir {path}"
                i += 2
                continue
            if arg.startswith("--out-dir="):
                path = arg.split("=", 1)[1]
                if path and not os.path.exists(path):
                    return f"missing --out-dir {path}"
                i += 1
                continue
            if arg == "--extern" and i + 1 < len(args):
                spec = args[i + 1]
                if isinstance(spec, str) and "=" in spec:
                    path = spec.split("=", 1)[1]
                    if path and not os.path.exists(path):
                        return f"missing --extern {path}"
                i += 2
                continue
            if arg.startswith("--extern="):
                spec = arg.split("=", 1)[1]
                if "=" in spec:
                    path = spec.split("=", 1)[1]
                    if path and not os.path.exists(path):
                        return f"missing --extern {path}"
                i += 1
                continue
            if arg in FLAGS_WITH_VALUE:
                i += 2
                continue
            if not arg.startswith("-") and arg.endswith(".rs"):
                if os.path.isabs(arg):
                    src = arg
                elif current_dir:
                    src = os.path.join(current_dir, arg)
                else:
                    src = None
                if src and not os.path.exists(src):
                    return f"missing source {src}"
            i += 1

    return None


for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
    dirnames[:] = [
        d for d in dirnames
        if d not in SKIP_DIRS and not os.path.islink(os.path.join(dirpath, d))
    ]
    for fn in filenames:
        if fn in SKIP_NAMES:
            continue
        _, ext = os.path.splitext(fn)
        if ext in SKIP_EXTS:
            continue
        path = os.path.join(dirpath, fn)
        if os.path.islink(path):
            continue
        try:
            st = os.lstat(path)
        except OSError:
            continue
        if not stat.S_ISREG(st.st_mode) or st.st_size == 0 or st.st_size > MAX_RUNNER_BYTES:
            continue
        try:
            with open(path, "rb") as handle:
                head = handle.read(64).lstrip()
                if not head.startswith(b"{"):
                    continue
                raw = head + handle.read()
        except OSError:
            continue
        if b'"RunWith"' not in raw:
            continue
        try:
            data = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            continue
        if not isinstance(data, dict):
            continue
        run_with = data.get("RunWith")
        if not isinstance(run_with, dict):
            continue

        reason = find_stale_reason(run_with)
        if not reason:
            continue

        real_path = os.path.realpath(path)
        if os.path.commonpath([root, real_path]) != root or real_path == root:
            continue
        try:
            os.unlink(path)
        except FileNotFoundError:
            continue
        print(f"miri-check: removed stale runner JSON: {path} ({reason})")
PY
fi

exec "${cargo_cmd[@]}" miri test "$@"
