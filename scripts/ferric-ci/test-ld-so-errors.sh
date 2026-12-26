#!/usr/bin/env bash
# Compile the actual loader, linker and dlfcn code without linking relibc over the host libc.
# The ELF image module needs the `object` crate, built for the host from relibc's
# own workspace and lockfile, so it is the version and features relibc uses. relibc's
# profile aborts on panic; the test harness needs unwinding, so this build unwinds.
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
cargo build --locked --quiet --manifest-path "$root/crates/relibc/Cargo.toml" -p object -p log -p spin -p bitflags \
    --config 'profile.dev.panic="unwind"' --target-dir "$work/object"
# Keep the loader's `_r_debug` from binding to the host dynamic linker's symbol.
cat >"$work/hidden.map" <<'EOF'
{
    local: _r_debug; _dl_debug_state;
};
EOF
rustc --edition=2024 --test -D warnings "$root/scripts/ferric-ci/test-ld-so-errors.rs" \
    --extern object="$work/object/debug/libobject.rlib" \
    --extern log="$work/object/debug/liblog.rlib" \
    --extern spin="$work/object/debug/libspin.rlib" \
    --extern bitflags="$work/object/debug/libbitflags.rlib" \
    -L dependency="$work/object/debug/deps" \
    -C link-arg=-Wl,--version-script="$work/hidden.map" -o "$work/test"
"$work/test"
