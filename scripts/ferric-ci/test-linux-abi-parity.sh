#!/usr/bin/env bash
# Compiles and executes the freestanding Linux ELF64 behavioral parity probe
# (`recipes/tests/ferric-linux-abi-test/files/parity.c`) on the native Linux CI
# host so the exact same binary assertions verified inside Ferric Oxide KVM are
# cross-tested against a real Linux kernel on every pull request.
set -euo pipefail

repo_root="$(cd "$(dirname "$0")/../.." && pwd)"
src="${repo_root}/recipes/tests/ferric-linux-abi-test/files/parity.c"

if [[ "$(uname -s)" != "Linux" ]]; then
    echo "test-linux-abi-parity: skipping execution on non-Linux host ($(uname -s))"
    exit 0
fi

tmpdir="$(mktemp -d)"
trap 'rm -rf "${tmpdir}"' EXIT

out="${tmpdir}/ferric-linux-abi-parity"
cc_bin="${CC:-clang}"
if ! command -v "${cc_bin}" >/dev/null 2>&1; then
    cc_bin="gcc"
fi

"${cc_bin}" -ffreestanding -fno-builtin -nostdlib -static -O2 -Wall -Wextra -Werror \
    -fno-stack-protector -fno-asynchronous-unwind-tables \
    "${src}" -o "${out}"

output="$("${out}")"
if [[ "${output}" != "FERRIC_LINUX_PARITY_OK" ]]; then
    echo "test-linux-abi-parity: unexpected output: ${output}" >&2
    exit 1
fi
echo "test-linux-abi-parity: PASS on $(uname -sr) ($(uname -m))"
