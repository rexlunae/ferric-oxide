#!/usr/bin/env bash
# Fast local pre-push quality gate for the host workspace.
#
# Mirrors the Ferric tools/libraries invocations in .github/workflows/host-tools.yml:
# formatting, strict Clippy, strict Rustdoc and package tests. It never builds an
# image, boots QEMU or reaches for network services beyond Cargo's normal fetch.
#
# Usage: scripts/ferric-ci/pre-push-check.sh [--full]
set -euo pipefail

usage() {
    cat <<'EOF'
Usage: scripts/ferric-ci/pre-push-check.sh [--full]

Run the host workspace quality gate from the repository root.

  (default)  cargo fmt (including the kernel helper check matching
             kernel-lints.yml), strict Clippy/Rustdoc, and tests for the
             Ferric tools/libraries packages listed in host-tools.yml
  --full     also run cargo test --locked --workspace
  -h, --help show this help

Stops at the first failure and prints a per-step PASS/FAIL summary.
EOF
}

full=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --full) full=1 ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "pre-push-check: unknown argument: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
    shift
done

repo_root="$(CDPATH= cd -- "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$repo_root"

# Same packages as the strict Clippy step in .github/workflows/host-tools.yml.
packages=(
    ferric-build ferric-config ferric-harness ferric-abi ferric-acpi-prt ferric-fwcfg
    ferric-aligned-buffer ferric-boot-time ferric-heap ferric-sched-core
    ferric-exec-core ferric-devicetree ferric-amdvi ferric-cet ferric-codecache
    ferric-hwrand ferric-irq ferric-netq ferric-nospec ferric-proc-creds
    ferric-procinfo ferric-svm ferric-timed ferric-trace ferric-trace-cli
    ferric-trace-map ferric-guest-ram ferric-vm ferric-vmx ferric-vtd
    fox-core fox-git fox-build fox-sbom fox-store fox-index fox
    cargo-fox fox-registry
)

package_args=()
for package in "${packages[@]}"; do
    package_args+=(-p "$package")
done

step_names=()
step_results=()

print_summary() {
    echo
    echo "pre-push-check summary:"
    local i
    for i in "${!step_names[@]}"; do
        printf '  %s  %s\n' "${step_results[$i]}" "${step_names[$i]}"
    done
    echo
}

run_step() {
    local name="$1"
    shift
    echo
    echo "==> $name"
    if "$@"; then
        step_names+=("$name")
        step_results+=("PASS")
    else
        local status=$?
        step_names+=("$name")
        step_results+=("FAIL")
        print_summary
        echo "pre-push-check: failed: $name" >&2
        exit "$status"
    fi
}

if [ "$full" -eq 1 ]; then
    mode="full"
else
    mode="default"
fi
echo "pre-push-check: host gate in $repo_root (mode: $mode)"

run_step "cargo fmt --all --check" \
    cargo fmt --all --check

# Mirrors the "Kernel helper format" step in .github/workflows/kernel-lints.yml.
# crates/kernel/rustfmt.toml sets style_edition = 2015, so the root cargo fmt
# check above does not cover the kernel's helper crate.
run_step "cargo fmt (kernel helper, crates/kernel/rustfmt.toml)" \
    cargo fmt --manifest-path crates/kernel/tests/Cargo.toml -p ferric-kernel-tests --check

run_step "cargo clippy (strict, Ferric tools/libraries)" \
    cargo clippy --locked --no-deps --all-targets "${package_args[@]}" -- -D warnings

run_step "cargo clippy (strict, ferric-exec-core placement)" \
    cargo clippy --locked --no-deps --all-targets -p ferric-exec-core --features placement -- -D warnings

run_step "cargo doc (strict, Ferric tools/libraries)" \
    env RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps "${package_args[@]}" -p ferric-iommu

run_step "cargo doc (strict, all-features: ferric-iommu, ferric-trace)" \
    env RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps --all-features -p ferric-iommu -p ferric-trace

run_step "cargo doc (strict, all-features: fox-core)" \
    env RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps --all-features -p fox-core

run_step "cargo doc (strict, ferric-exec-core placement)" \
    env RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps -p ferric-exec-core --features placement

run_step "cargo test (Ferric tools/libraries)" \
    cargo test --locked "${package_args[@]}"

run_step "cargo test (ferric-exec-core placement)" \
    cargo test --locked -p ferric-exec-core --features placement

if [ "$full" -eq 1 ]; then
    run_step "cargo test --locked --workspace" \
        cargo test --locked --workspace
fi

print_summary
echo "pre-push-check: all steps passed"
