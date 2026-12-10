# Windowing and Graphics

COSMIC on Wayland is the sole desktop target for Ferric Oxide, configured as
the default `desktop` image in `config/desktop.toml`. Orbital, `liborbital`,
X11, and other inherited desktop environments (GNOME, KDE, XFCE, MATE, LXDE)
have been removed from the repository.

`config/desktop.toml` builds the Redox-ported COSMIC Wayland stack
(`cosmic-comp`, `cosmic-panel`, `cosmic-app-library`, `cosmic-settings`,
`cosmic-term`, `cosmic-files`, `cosmic-edit`, `cosmic-icons`,
`cosmic-wallpapers`, and `libcosmic-wayland`) together with `libwayland`,
`wayland-protocols`, `seatd`, `libxkbcommon`, `xkeyboard-config`, `libdrm`, and
`mesa`. Unported upstream components (`cosmic-applets`, `cosmic-bg`,
`cosmic-notifications`, `cosmic-osd`) remain in `recipes/cosmic/` for future
porting work and are not yet part of the default desktop image.

`/usr/lib/init.d/20_cosmic` launches `/usr/bin/cosmic-session` directly on VT 3,
which starts `cosmic-comp wayland-session`. Loader, Rust, and Wayland protocol
diagnostics are disabled by default because they add substantial startup I/O;
set `COSMIC_DEBUG=1` in the launch environment to enable them while debugging.

See [Phase 6 of the roadmap](./ferric-roadmap.md#phase-6-graphics-and-desktop)
for the remaining DRM/KMS, Mesa acceleration, and input bring-up milestones,
and [Linux ABI Compatibility (Tier 1)](./ferric-linux-compat.md) for the
Tier 1 Linux ABI strategy enabling unmodified Linux Wayland, Mesa, and COSMIC
binaries without maintaining manual Redox ports.

## Drivers

### VESA (`vesad`)

The `vesad` path writes to the framebuffer supplied by UEFI firmware through
`driver-graphics`, providing display output without GPU acceleration.

### VirtIO GPU (`virtio-gpud`)

The `virtio-gpud` driver provides paravirtualized display output in QEMU via
the shared `driver-graphics` DRM/KMS interface.

### Intel GPUs (`ihdgd`)

The inherited `ihdgd` driver has Intel-specific modesetting code. See
[Graphics and display](./ferric-hardware.md#graphics-and-display) for the
reference machines' current driver coverage and limitations; a driver recipe
or PCI match is not evidence of an accelerated desktop.

## GPUs and Software Rendering

`userspace/base/drivers/graphics/driver-graphics` and `graphics-ipc` expose a
Linux-compatible DRM/KMS dumb-buffer interface. The `mesa` recipe builds
software rendering (`swrast`, `osmesa`, and software Vulkan/EGL in dynamic
builds) against `libdrm` and `llvm21` without `liborbital`. Hardware GPU
memory management, command submission, and registered-buffer sharing remain
part of [Phase 6](./ferric-roadmap.md#phase-6-graphics-and-desktop).

### Mesa and LLVM

Mesa uses LLVM for its software rasterizer, so building the `mesa` recipe builds
LLVM twice:

- `llvm21`, the target's LLVM, which Mesa links;
- `host:llvm21`, a host build of the same recipe, which Mesa's build queries
  through `bin/<target>-llvm-config`. That wrapper runs the host build's
  `llvm-config`, keeps only the target architecture's libraries and components,
  asks for the target's backend where Mesa asks for `native`, and rewrites the
  paths it reports to the recipe's target sysroot.

Building the same recipe keeps the two at the same LLVM version. The host build
carries every backend a Redox target uses (X86, AArch64, RISC-V and
WebAssembly), so a build for another architecture than the build machine's
still finds its target's backend. It is a build tool that always runs on the
host (`tool-runs-on = "host"`), because build systems query `llvm-config` there,
even with `build.build_tools = "guest"`. Without a host build in the recipe's
toolchain, the wrapper uses the host sysroot's `llvm-config`, which the upstream
prefix toolchain ships. `scripts/ferric-ci/test-llvm-config-wrapper.sh` checks
the wrapper with stand-in `llvm-config` programs. The host-tools workflow runs
it for changes to the wrapper, LLVM and Mesa recipes, or the fixture itself.
