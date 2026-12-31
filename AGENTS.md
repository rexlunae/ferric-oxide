# AGENTS.md

Guidance for AI coding agents (and humans) working in the Ferric Oxide repository. Read this before making changes. It sits beside [CONTRIBUTING.md](CONTRIBUTING.md) and the [AI Contribution Policy](AI_POLICY.md); where they overlap, all three apply.

## What this project is

Ferric Oxide is a fork of [Redox OS](https://www.redox-os.org/): a microkernel operating system written in Rust, aimed at high performance on modern hardware. This repository started as the Redox build system and is becoming a monorepo that holds the kernel, bootloader, relibc, user space and build tools together.

## Documentation: where to look

Start with the [implemented-system guide](docs/src/ferric-oxide.md) for the current architecture, integration status and known limitations. The Ferric chapters live in `docs/src/` and are part of the book's [table of contents](docs/src/SUMMARY.md). The inherited Redox chapters provide background, but can contain historical paths and outdated implementation descriptions; verify them against this checkout before relying on them.

| Task | Documents and implementation references |
| --- | --- |
| Understand the system, boot sequence, services or workspace boundaries | [Architecture](docs/src/ferric-architecture.md), then [schemes](docs/src/schemes-resources.md) and [scheme operation](docs/src/scheme-operation.md) |
| Build an image, change feature options or add a recipe | [Native Cargo entry point](tools/ferric-build/README.md), [Build and configuration](docs/src/ferric-build.md), [ferric-config usage](tools/ferric-config/README.md), [feature catalog](features.toml), [build-system reference](docs/src/build-system-reference.md) and [application porting](docs/src/porting-applications.md) |
| Work on device-tree parsing or MMIO translation | [Architecture](docs/src/ferric-architecture.md), [shared adapter](crates/devicetree/README.md) and [parser checks](docs/src/ferric-testing.md#device-tree-parser-checks) |
| Change address spaces, CPU state or kernel hardening | [Memory and CPU protection](docs/src/ferric-memory.md), relevant Rustdoc in `crates/kernel/`, signal entry in `crates/relibc/redox-rt/src/arch/`, and the shared crates under `crates/` (aligned CPU-state storage in `crates/aligned-buffer/`, TLSF heap regions in `crates/heap/`) |
| Work on PCI drivers, DMA, IOMMU domains or registered buffers | [Registered buffers and IOMMUs](docs/src/ferric-io.md), ABI/module docs in `crates/{regbuf,iommu,vtd,amdvi}/src/`, and `userspace/base/drivers/pcid/` |
| Work on graphics, boot display, Wayland, X11 or GPU driver integration | [Windowing and graphics](docs/src/graphics-windowing.md), [hardware coverage](docs/src/ferric-hardware.md#graphics-and-display) and [Phase 6](docs/src/ferric-roadmap.md#phase-6-graphics-and-desktop); the native compositor, acceleration and driver compatibility runtimes are planned |
| Work on Linux ABI, Linux syscalls, ELF loading, Linux-compatible `/proc`/`/sys`/`/dev` or shared runtime mechanisms with relibc | [Linux ABI specification (Tier 1)](docs/src/ferric-linux-compat.md), `crates/linux-abi/`, `crates/kernel/src/syscall/linux/`, [architecture](docs/src/ferric-architecture.md) and [Phase L](docs/src/ferric-roadmap.md#phase-l-linux-userspace-compatibility) |
| Work on timers, tickless scheduling or kernel async | [Architecture](docs/src/ferric-architecture.md), [kernel async](docs/src/ferric-async.md), [Phase S completion order](docs/src/ferric-roadmap.md#completion-priority-and-order) and [validation](docs/src/ferric-testing.md); the ordered timeout registry, continuous clock and portable executor are foundations; measured scheduler accounting is active in `crates/sched-core`, with event-driven scheduling and async kernel integration still in progress |
| Boot an image under test, script console/screen/input, collect boot milestones and benchmark records, or compare runs A/B | [Test harness](docs/src/ferric-harness.md), [tools/ferric-harness/README.md](tools/ferric-harness/README.md) and Rustdoc in `tools/ferric-harness/src/`; trace mode (`ferric-trace follow` on the trace-mode kernel's host rings) and the fw_cfg boot environment are implemented and need images built with `kernel.trace_mode` and `bootloader.fw_cfg_env` |
| Add tracepoints or read kernel traces | [Kernel tracing](docs/src/ferric-tracing.md), ABI and format docs in `crates/trace/src/`, `crates/kernel/src/trace/` and `tools/ferric-trace/`; host-visible rings and `ferric-trace follow` also in `crates/trace/src/host.rs` and `crates/guest-ram/`; the trace-mode kernel and boot environment keys in its [Trace mode](docs/src/ferric-tracing.md#trace-mode) section, `recipes/core/kernel-trace/`, `ferric_abi::boot_env` (`crates/abi`) and the fw_cfg reader in `crates/fwcfg/` and `crates/bootloader/src/fw_cfg.rs` |
| Change package verification, installation, manifests, SBOMs, attestations, hermetic builds, git sources, the trust store, install policy, package registries, the registry client, advisories, VEX and `fox audit`, system SBOMs, or package sets, `fox sync` and `fox.lock` | [Package tooling](docs/src/ferric-packaging.md), Rustdoc and tests in `crates/fox-{core,store,sbom,git,build,index}/`, `tools/fox/`, `tools/cargo-fox/` and `tools/fox-registry/`; manifest packing in `tools/cookbook/src/cook/fox_manifest.rs`; the boot check in `config/ferric-smoke.toml` |
| Work on batched asynchronous system calls (planned: more ring opcodes, kernel service points, the `async` runtime, relibc AIO) | [Batched asynchronous system calls](docs/src/ferric-async-syscalls.md), [rings](docs/src/ferric-io.md#submissioncompletion-rings), `crates/ring/` and [kernel async executor](docs/src/ferric-async.md) |
| Work on the wasm import ABI or code-cache formats (prepared interfaces; no runtime yet) | [WebAssembly interfaces](docs/src/ferric-wasm.md) and module docs in `crates/{wasm-abi,codecache}/src/` |
| Select checks, debug a failure, reproduce a boot or run fuzzing | [Validation and debugging](docs/src/ferric-testing.md), [CI workflows](.github/workflows/), [CI scripts](scripts/ferric-ci/) and [kernel lint baseline](ci/kernel-lints.json) |
| Work on host image installation or component execution | [Installer README](tools/installer/README.md), [Redoxer README](tools/redoxer/README.md) and their in-tree public API docs; check examples against the current CLI |
| Report hardware results | [HARDWARE.md](HARDWARE.md); inherited reports are not proof of current Ferric support |
| See what is planned, which phase a change belongs to, or what is in progress | [Roadmap chapter](docs/src/ferric-roadmap.md) for the plan and exit criteria; [ROADMAP.md](ROADMAP.md) for per-phase status and pull requests |
| Contribute or review | [CONTRIBUTING.md](CONTRIBUTING.md), [AI_POLICY.md](AI_POLICY.md), [PR template](.github/pull_request_template.md) |
| Check licensing or user-facing names | [LICENSE](LICENSE), [NOTICE.md](NOTICE.md) and [TRADEMARK.md](TRADEMARK.md) |
| Add or render book pages | [Book README](docs/README.md), [writing docs](docs/src/writing-docs-correctly.md) and [documentation checks](docs/src/ferric-testing.md#documentation-checks) |

Source and tests establish what is implemented; `features.toml` establishes configuration choices and defaults; workflows establish required CI commands. Some source comments refer to design files such as `io/iommu-design.md`, `io/registered-buffers-design.md` and `packaging/packaging-design.md` that are not tracked here. Do not assume those files are available or treat their phase labels as completed behavior. Use the local system chapters and code, and request the design only if the task needs information they do not contain.

### Keep system documentation current

- **Update documentation in the same change as the implementation.** Changes to behavior, architecture, public interfaces, feature defaults, build/configuration commands, package formats or validation requirements must update the relevant system chapter in `docs/src/` and any affected component README or Rustdoc. Documentation updates are part of completing the task.
- Document the implemented behavior, enabling configuration, constraints and relevant checks. Distinguish prepared interfaces or planned work from active enforcement; do not claim a successful test, boot, benchmark or hardware result without evidence.
- Keep the [system status table](docs/src/ferric-oxide.md#implementation-status) and this document map accurate when adding components or completing previously unfinished work. Prefer links to authoritative catalog/API/workflow details over copying lists that will diverge.
- Put system documentation in `docs/` and list new pages in `docs/src/SUMMARY.md`. The book was imported from the Redox book and is maintained here; revise inherited chapters when they are out of date, and keep credit to Redox where a page describes components that came from it.
- When you land work that belongs to a roadmap phase, update the status table in [ROADMAP.md](ROADMAP.md) in the same pull request: add the pull request to its phase and move finished items. Change the [Roadmap chapter](docs/src/ferric-roadmap.md) only when the plan itself changes.
- Run the book checks described in [Validation and debugging](docs/src/ferric-testing.md#documentation-checks) when changing its pages. Report unavailable tooling and validation limits. Never commit generated `docs/book/` output.

## Repository layout

The implemented layout is below. Put new code in the appropriate component directory, not at the repository root; planned components must be labelled as such until they exist.

| Path | What it is | Cargo workspace |
| --- | --- | --- |
| `Cargo.toml` (root) | Host workspace: build tools that run on the developer machine | host |
| `tools/cookbook/` | The recipe engine and `repo` binary | host |
| `tools/ferric-build/` | Native Cargo setup, image build and QEMU entry point (`cargo xtask`) | host |
| `tools/ferric-config/` | `make menuconfig` / TOML feature tool | host |
| `tools/installer/`, `tools/redoxer/` | Image installer and component build/execution tools | host; installer also has a target recipe |
| `tools/fox/` | Package verification, installation (from archives, signed git sources or registries), trust store, adoption, audit, SBOM and sync CLI; also built for the target by `recipes/core/fox` | host, and `x86_64-unknown-redox` through the recipe |
| `tools/ferric-harness/` | QEMU test harness: supervisor with serial, QMP screen and input, boot environment, trace mode, measurements, `report.json` and A/B comparison | host |
| `tools/ferric-trace/` | Kernel trace tool: capture on the target (recipe `recipes/tools/ferric-trace`), live following of a VM's host-visible rings from a Linux host (`follow`), text view and Perfetto/Chrome JSON export | host, and `x86_64-unknown-redox` through the recipe |
| `tools/cargo-fox/` | `cargo fox`: hermetic builds, signed archives, build attestations and signed release tags for package authors | host |
| `tools/fox-registry/` | `fox-registry`: package registry creation, admission, release checks, registry CI builds and rebuilds, advisories, VEX documents, recipe import and metadata signing | host |
| `crates/kernel/` | Kernel and memory manager, `no_std`, custom target. Imported from Redox | kernel |
| `crates/bootloader/` | UEFI bootloader. Imported from Redox | bootloader |
| `crates/relibc/` | C library. Imported from Redox | relibc |
| `crates/` (others) | Shared protection, relocation, registered-buffer, IOMMU, fox and wasm interface libraries, `no_std` where possible | host-tested members, consumed by path across targets |
| `userspace/` | Daemons, drivers and file system. `base/` and `redoxfs/` were imported from Redox; RedoxFS also supplies host tools | separate base workspace and standalone RedoxFS/bootstrap builds |
| `recipes/`, `config/`, `mk/` | Package recipes, image configs, Makefile fragments | — |
| `features.toml` | Catalog of build-time feature options | — |
| `docs/` | The book: Ferric system chapters, plus chapters revised from the Redox book it was imported from | — |

Host, kernel, UEFI and Redox user-space builds retain separate workspace or standalone-package boundaries so their targets, lockfiles and profiles remain independent. Code shared between workspaces goes in `crates/` and is depended on by path (from `crates/kernel/` a shared crate is `../<name>`). Host RedoxFS tools currently build from `userspace/redoxfs/`; `tools/redoxfs-host/` does not exist yet. `ferric-abi` (`crates/abi`) holds interface constants shared by relibc and daemons, so far the `futimens` sentinels; relibc keeps literal copies for its cbindgen headers and asserts at build time that they match. Keep Rust crates out of the repository root: new crates go in `crates/`, `tools/` or `userspace/`. Do not merge the workspaces into one.

## Non-negotiable project rules

- **Licensing.** All code is MIT. Keep existing copyright notices, including `Copyright (c) 2016 Redox OS Developers` in [LICENSE](LICENSE). Only add dependencies under MIT-compatible licenses (MIT, Apache-2.0, BSD, Zlib, ISC, Unicode). No GPL, LGPL or AGPL code or crates.
- **Clean-room Linux compatibility.** Linux file systems (ext4, XFS, LVM, LUKS) and other Linux-compatible features are written from published format specifications and documentation, never ported or translated from GPL source. Do not read Linux kernel source while implementing them, and say which specification you used in the module docs.
- **Keep internal Redox names.** The `redox` target triple, `relibc`, `RedoxFS`, `redox_syscall`, scheme names and existing paths stay as they are, because the Rust targets, existing tools, binaries and imported code depend on them. The rebrand is user-facing only. Do not use the Redox name or logo for the fork itself (see [TRADEMARK.md](TRADEMARK.md)).
- **Never send AI-generated work upstream.** Redox bans LLM-generated contributions. Do not open merge requests, issues or comments on gitlab.redox-os.org or the redox-os GitHub mirrors with AI-written content.
- **Optional behaviour is a feature toggle.** Anything a user might want on or off (a driver tier, tracing, a CPU level, a file system) is an option in `features.toml`, chosen in `ferric.toml` through `tools/ferric-config`. Prefer adding an entry there over custom Makefile or environment-variable logic. Without a `ferric.toml` the build must behave like upstream.
- **CPU baseline.** User space targets x86-64-v3 by default; x86-64-v4 is an optional build. Do not add code paths for older CPUs, i586 or BIOS boot. Runtime-detected faster paths (AVX-512 and the like) are welcome behind feature detection.
- **Fix crashes; do not route around them.** When something crashes, hangs or traps (a kernel panic, a daemon abort, a QEMU accelerator exit, a failing boot test), find and fix the root cause. Turning off the feature, accelerator or code path that exposes it, catching or ignoring the failure, adding a retry, or defaulting to a slower path to avoid it is not a fix. If the root cause cannot be fixed in the same change, open an issue that describes it, and keep any temporary workaround visible: an opt-in with a comment and documentation that link the issue, never a silent default.

## Rust conventions

### Don't repeat yourself; build reusable modules

- Before writing a helper, search the repository (`crates/`, the workspace you are in, and the upstream trees) for one that already exists. Extend it rather than writing a second copy.
- When the same logic appears in a second place, extract it. If it is needed by more than one workspace, it belongs in a crate under `crates/`.
- Design modules around one responsibility with a small public surface. Expose types and functions that other crates can use without knowing the internals, and keep everything else private (`pub(crate)` by default, `pub` only when needed).
- Shared crates should be `no_std` (with an optional `std` or `alloc` feature) whenever the code does not need the operating system, so the kernel, drivers and host tools can all use them.
- Prefer generic code over copy-pasted variants. Use traits for real abstraction points, not one-implementation interfaces.
- Use one definition for each ABI type, constant or table. Kernel/user-space interfaces live in `redox_syscall` or `ferric-abi`, never duplicated in each consumer.
- We can use non-MIT dependencies by reference. What makes our project subject to a different license is if we distribute it with non-MIT code integrated.
- Follow modern best practices for Rust as aggressively as you can. Refactor code using old styles, avoid comments that are redundant with the code.
- Write tests aggressively, especially around critical code paths. We want to eliminate bugs as quickly as we can. Notify me if you find a bug that might also apply to Redox, as we may still want to manually submit a report.

### Use existing crates

- Use a well-maintained crate from crates.io instead of hand-writing what it already does: parsing (`serde`, `toml`, `nom`), CLI (`clap`), errors (`thiserror`), bit flags (`bitflags`), zero-copy layouts (`zerocopy` or `bytemuck`), synchronization (`spin`, `parking_lot`), logging (`log`, `tracing`), and so on.
- Check that a crate is maintained, widely used, license-compatible and, for kernel or driver code, usable in `no_std` without pulling in `std`.
- Prefer crates.io releases to git dependencies. Redox components that must be git dependencies belong to the Ferric-maintained mirrors under `github.com/rexlunae` (see [Dependency sources](docs/src/ferric-build.md#dependency-sources)); do not add git dependencies on `gitlab.redox-os.org` or the `redox-os` GitHub mirrors.
- Declare versions shared across a workspace in `[workspace.dependencies]` and use `dep.workspace = true` in member crates.
- Turn off default features you do not need (`default-features = false`), especially in `no_std` code.
- Do not add a dependency for a few lines of trivial code, and do not add two crates that do the same job.

### Endian-sensitive data uses `simple_endian`

Any structure with a fixed byte order is defined with [`simple_endian`](https://crates.io/crates/simple_endian) and `#[derive(Endianize)]`. That covers on-disk formats (ext4, jbd2, XFS, LVM, LUKS, RedoxFS, partition tables, initfs), network and protocol headers, firmware tables, SCSI/ATA/NVMe commands, and device registers and DMA descriptors whose layout a specification fixes.

- Write the layout once as a native struct with `#[derive(Endianize)]`, `#[endian(le)]` or `#[endian(be)]` as the specification says, and `#[repr(C)]` (or `#[repr(C, packed)]` when the format is packed). The macro generates the `*Wire` type with endian-wrapped fields. Use the native type in program logic and the `*Wire` type at the I/O boundary; convert with `From`/`TryFrom`, or the `read_native`/`write_native` helpers where `std` I/O is available.
- Nest native types inside native types and `*Wire` types inside `*Wire` types. When a format mixes byte orders, mark each part explicitly rather than relying on the outer struct.
- For a single value outside a struct, use the crate's `LittleEndian<T>`/`BigEndian<T>` wrappers (or their `u32le`/`u16be`-style aliases), not a bare integer.
- Do not hand-roll conversions: no `to_le`/`from_be`/`swap_bytes`, no `u32::from_le_bytes(buf[at..at + 4])`, and no per-crate `le32`/`be32` helpers for format fields. Do not add `byteorder`, `endian-num`, `scroll` or zerocopy's byte-order types for this job. Native-endian `to_ne_bytes` for in-memory, same-machine ABIs is fine.
- In `no_std` crates, depend on it with `default-features = false` and only the features you need, for example `features = ["derive", "integer_impls", "both_endian", "byte_impls"]`, plus `io-core` for slice-based reads. Declare the version once in each workspace's `[workspace.dependencies]`.
- `zerocopy` or `bytemuck` may still cast byte buffers to and from `*Wire` types; they do not decide byte order.
- Existing code that converts by hand predates this rule. Move a format to `Endianize` types when you change it, with a byte-fixture test showing the encoding is unchanged.

### Document all public APIs

- Every public item (crate, module, type, trait, function, method, constant, macro, feature flag) has a doc comment. New crates start with `#![deny(missing_docs)]`; existing crates use at least `#![warn(missing_docs)]` once they are cleaned up.
- Each crate and each non-trivial module begins with a `//!` overview: what it is for, how its pieces fit together, and for ABI or format code, which specification it implements.
- Function docs say what the function does and include these sections when they apply:
  - `# Errors`: which errors are returned and when.
  - `# Panics`: every way the function can panic.
  - `# Safety`: for every `unsafe fn` and `unsafe trait`, the exact invariants the caller must uphold.
- Add an example (`# Examples`) for the main entry points of a crate. Examples are doctests and must compile and pass.
- Document why, not what, in comments inside function bodies. Do not leave commented-out code.

### Errors stay typed

- Never convert an error into a `String` except to show it to a person. `map_err(|e| e.to_string())`, `format!` into an error, `Result<T, String>` and `Box<dyn Error>` built from strings are not allowed in library or daemon code.
- Each library crate or module defines its own error enum with one variant per failure the caller might handle differently. Use `thiserror` where it is available (it supports `no_std`); otherwise implement `core::fmt::Display` and `core::error::Error` by hand.
- Keep the underlying error as the source (`#[source]` or `#[from]` with `thiserror`) so the chain is never lost.
- Carry context as typed fields, not formatted text: `Io { path: PathBuf, #[source] source: io::Error }` rather than `format!("{}: {e}", path.display())`.
- Map an error into a different type only at a real boundary (for example, a scheme handler turning an internal error into `syscall::Error` with the right errno), and do the mapping in one place, with `From` or a dedicated function.
- Turning errors into text is the job of the outermost layer of a binary: `main`, a TUI status line, a log statement. Even there, print the full source chain.
- Do not use `unwrap()` or `expect()` on fallible operations in library, kernel or daemon code. They are fine in tests, and `expect("reason")` is acceptable for invariants that cannot fail, with the reason saying why.
- Existing code that returns string errors (for example `tools/ferric-config`) predates this rule. Convert it to typed errors when you touch it.
- If possible, fix all warnings before shipping code. We want our builds clean.

### Remove dead code

- When a change leaves code unused (a function, type, field, variant, constant, import, module, feature flag or dependency), delete it in the same change. Version control keeps the history; the tree does not need to.
- Do not silence `dead_code`, `unused_*` or Clippy's unused lints to keep code around: no new `#[allow(dead_code)]`, no `_`-prefixed names for things nothing reads, and no `let _ = x;` to consume a value only to quiet the compiler. A `_` prefix stays fine for parameters a trait or callback signature requires, and for guards whose `Drop` does the work.
- Code that is only used on some targets, architectures or features is not dead. Gate it with the matching `#[cfg(...)]` so each build only compiles what it uses, rather than allowing the warning. Check `x86_64` and `aarch64`, `no_std` builds and feature combinations before deleting anything that looks unused.
- Public API of a library crate meant for other crates is not dead because this repository does not call it yet. Keep it documented and tested; remove it only when the design no longer needs it.
- Fields kept only to hold a layout or ABI (`#[repr(C)]` hardware or wire structures) stay, but say why in a comment and prefer a `reserved`/`_padding` name over an `allow`.
- When you find dead code already in the tree, remove it, or open an issue if removal needs a design decision. Do not lower a lint baseline by adding `allow`s.

### Unsafe code

- Keep `unsafe` blocks as small as possible and put a `// SAFETY:` comment on each one explaining why the invariants hold.
- Wrap unsafe operations in safe abstractions inside a dedicated module, so the rest of the code stays safe.
- Enable `#![deny(unsafe_op_in_unsafe_fn)]` in new crates. Crates that need no unsafe code declare `#![forbid(unsafe_code)]`.
- Drivers that run in the kernel address space (the colocated driver tier) are safe Rust only: no `unsafe` in the driver crate itself.

### Style and structure

- Use the Rust 2024 edition for new crates, the toolchain in [rust-toolchain.toml](rust-toolchain.toml), and standard naming (`snake_case` functions and modules, `CamelCase` types, `SCREAMING_SNAKE_CASE` constants).
- Make invalid states unrepresentable: newtypes for IDs, addresses and units (`PhysAddr`, `Pid`), enums instead of boolean flags or magic integers, `#[non_exhaustive]` on public enums that may grow.
- Prefer borrowing and zero-copy over cloning on hot paths, and avoid allocation in interrupt handlers, the scheduler and I/O fast paths.
- Gate optional code with Cargo features that match the `features.toml` option, not with ad-hoc `cfg` flags or environment variables.
- Use `log` or `tracing` macros, not `println!`, for diagnostics outside of CLI output.
- Keep functions short enough to read in one screen. Split long `match` arms and deeply nested logic into named helpers.

### Tests

- Every change with behaviour comes with tests. Unit tests sit in a `#[cfg(test)] mod tests` beside the code; cross-crate behaviour goes in `tests/`.
- Put logic that can run on the host (parsers, allocators, format code, ring-buffer protocols) in host-testable crates so `cargo test` covers it without booting the OS.
- Tests for file system and format code include known-good images or byte fixtures.
- Performance changes include before-and-after benchmark numbers in the PR, as CONTRIBUTING.md asks.
- Never skip, ignore or delete a failing test to get CI green. Fix the cause, or explain in the PR why the test is wrong.

## Before you open a pull request

Run, in every workspace you changed:

```sh
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test
cargo doc --no-deps   # must build without warnings
```

For the host workspace, CI ([host-tools.yml](.github/workflows/host-tools.yml)) runs `cargo fmt --all --check`, `cargo test --locked --workspace`, feature-enabled shared-crate checks, strict Rustdoc and Clippy for Ferric tools/libraries, and separate host RedoxFS tests. Imported host tools have existing upstream lint warnings, so Clippy is not yet denied for all of them. Use the workflow for the exact package/feature combinations and [Validation and debugging](docs/src/ferric-testing.md) for how the checks fit together. The cookbook's git dependencies come from the Ferric-maintained mirrors under `github.com/rexlunae` (see [Dependency sources](docs/src/ferric-build.md#dependency-sources)), so the host workspace does not need upstream Redox access. For the kernel, CI ([kernel-lints.yml](.github/workflows/kernel-lints.yml)) runs `scripts/ferric-ci/kernel-lint-ratchet.sh`, which fails if any Clippy warning count or the number of `unsafe` uses goes above the baseline in `ci/kernel-lints.json`, and checks kernel relocations and IBT entry points. Fix new warnings instead of raising the baseline, and when you remove some, run the script with `--update` and commit the lower baseline. Changes that affect the image (kernel, drivers, recipes, config) also need `make all` and a boot with `make qemu` where your environment allows it; say in the PR if you could not.

Before pushing host-workspace changes, run `bash scripts/ferric-ci/pre-push-check.sh` (add `--full` for the workspace test run; see [Local pre-push gate](docs/src/ferric-testing.md#local-pre-push-gate)).

Then:

- Keep each PR focused on one change, and fill in the [pull request template](.github/pull_request_template.md), including the AI assistance section.
- Include the documentation updates required above and check that new book pages appear in `docs/src/SUMMARY.md`.
- Sign off each commit (`git commit -s`).
- Do not commit `ferric.toml`, `build/` or other generated output.
- Do not mix formatting-only changes to imported code with real changes; they bury the real change in review.
