//! Linux ABI virtual filesystems for Ferric Oxide: `/proc` (`procfsd`),
//! `/sys` (`sysfsd`), and `/dev` (`devfsd`).
//!
//! Each daemon implements a Redox userspace scheme (`procfs`, `sysfs`, `dev`)
//! over a shared, host-testable virtual filesystem layer ([`vfs`]) so that
//! both Linux ABI processes (via the kernel's path router in
//! `crates/kernel/src/syscall/linux/fs.rs`) and native Redox tools (via
//! `/scheme/procfs`, `/scheme/sysfs`, and `/scheme/dev`) observe consistent
//! POSIX metadata, directory listings, symlinks, and capability checks.
//!
//! # Specifications
//!
//! Clean-room MIT implementation derived from the Linux Programmer's Manual:
//! `proc(5)`, `sysfs(5)`, `null(4)`, `zero(4)`, `full(4)`, `random(4)`,
//! `ptmx(4)`, and `tmpfs(5)`.
//!
//! # Examples
//!
//! ```
//! use ferric_linuxfs::devfs::{DevFs, MockDevBackend};
//! use ferric_linuxfs::vfs::{Caller, VirtualFs};
//!
//! let mut devfs = DevFs::new(MockDevBackend::default());
//! let root = Caller::root();
//! let fd = devfs.open("full", syscall::flag::O_RDWR, root).expect("open /dev/full");
//! let mut buf = [0xffu8; 8];
//! assert_eq!(devfs.read(fd, 0, &mut buf).expect("read /dev/full"), 8);
//! assert_eq!(buf, [0u8; 8]);
//! assert_eq!(
//!     devfs.write(fd, 0, b"x").expect_err("write /dev/full").errno(),
//!     syscall::error::ENOSPC
//! );
//! ```

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod devfs;
pub mod procfs;
#[cfg(target_os = "redox")]
pub mod scheme;
pub mod sysfs;
pub mod vfs;

pub use vfs::{Caller, DirRecord, FsError, HandleId, NodeKind, VirtualFs};

/// Preferred graphics driver schemes ordered ahead of generic `display.*`
/// fallbacks so `card0` consistently selects the highest-capability GPU in both
/// `/dev/dri/cardN` and `/sys/class/drm/cardN`.
const PREFERRED_DISPLAY_SCHEMES: [&str; 3] = ["display.virtio-gpu", "display.ihdg", "display.vesa"];

/// Enumerates active Redox display schemes in deterministic Linux DRM card
/// order (`card0`, `card1`, ...).
///
/// Shared by both [`devfs::DevFs`] and [`sysfs::SysFs`] so `/dev/dri/cardN` and
/// `/sys/class/drm/cardN` always agree on card count, minor numbers (`226:N`),
/// and backing driver identity.
#[must_use]
pub fn enumerate_drm_cards(schemes: &[String]) -> Vec<String> {
    let mut cards = Vec::new();
    for preferred in PREFERRED_DISPLAY_SCHEMES {
        if schemes.iter().any(|s| s == preferred) {
            cards.push(preferred.to_owned());
        }
    }
    let mut extras: Vec<String> = schemes
        .iter()
        .filter(|s| {
            (s.as_str() == "display" || s.starts_with("display.")) && !cards.iter().any(|c| c == *s)
        })
        .cloned()
        .collect();
    extras.sort();
    extras.dedup();
    cards.extend(extras);
    cards
}
