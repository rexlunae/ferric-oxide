# ferric-linux-abi

Shared `no_std`, `#![forbid(unsafe_code)]` crate holding Ferric Oxide's clean-room
Linux ABI definitions for both `x86_64` and `aarch64`.

Used by `crates/kernel` (under the `linux_abi` feature), process loaders, and
userspace Linux ABI filesystem daemons (`/proc`, `/sys`, `/dev`).

Endian-sensitive wire layouts—the `proc:<id>/abi` configuration headers and the
ELF64 header, program header, note header, and GNU ABI-tag descriptor—are
defined once with `simple_endian`'s `#[derive(Endianize)]` and `#[endian(le)]`
and read or written through its no_std `FromSlice` codec. The crate enables only
simple_endian's `io-core` feature, never `io-std`.

See [Linux ABI Compatibility (Tier 1)](../../docs/src/ferric-linux-compat.md)
for the overall architecture and clean-room specification references.
