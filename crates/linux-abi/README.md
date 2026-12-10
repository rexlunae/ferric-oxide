# ferric-linux-abi

Shared `no_std`, `#![forbid(unsafe_code)]` crate holding Ferric Oxide's clean-room
Linux ABI definitions for both `x86_64` and `aarch64`.

Used by `crates/kernel` (under the `linux_abi` feature), process loaders, and
userspace Linux ABI filesystem daemons (`/proc`, `/sys`, `/dev`).

See [Linux ABI Compatibility (Tier 1)](../../docs/src/ferric-linux-compat.md)
for the overall architecture and clean-room specification references.
