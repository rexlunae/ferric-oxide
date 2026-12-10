//! Clean-room Linux ABI DRM/KMS (`/dev/dri/card*`) and `evdev`
//! (`/dev/input/event*`) `ioctl` and wire-layout definitions for `x86_64` and
//! `aarch64`.
//!
//! Derived from Linux `man-pages` and published UAPI documentation:
//! `ioctl(2)`, `drm(7)`, `drm-kms(7)`, `evdev(4)`, and Linux input event codes.
//! The DRM flat-buffer marshaling descriptors match Ferric's in-tree
//! `redox-ioctl` / `driver-graphics` `call()` wire format.

/// Standard Linux generic `_IOC` direction and bit-field helpers
/// (identical on `x86_64` and `aarch64`).
pub mod ioc {
    /// No data transfer (`_IOC_NONE`).
    pub const NONE: u32 = 0;
    /// Userspace writes to driver (`_IOC_WRITE`).
    pub const WRITE: u32 = 1;
    /// Driver writes to userspace (`_IOC_READ`).
    pub const READ: u32 = 2;
    /// Bidirectional transfer (`_IOC_READ | _IOC_WRITE`).
    pub const READ_WRITE: u32 = READ | WRITE;

    /// Encodes a Linux `_IOC(dir, ty, nr, size)` request number.
    #[must_use]
    pub const fn encode(dir: u32, ty: u8, nr: u8, size: usize) -> u32 {
        ((dir & 0x3) << 30) | (((size as u32) & 0x3fff) << 16) | ((ty as u32) << 8) | (nr as u32)
    }

    /// Extracts the transfer direction bits (`_IOC_DIR`).
    #[must_use]
    pub const fn dir(req: usize) -> u32 {
        ((req >> 30) & 0x3) as u32
    }

    /// Extracts the argument struct byte size (`_IOC_SIZE`).
    #[must_use]
    pub const fn size(req: usize) -> usize {
        (req >> 16) & 0x3fff
    }

    /// Extracts the magic subsystem type byte (`_IOC_TYPE`).
    #[must_use]
    pub const fn ty(req: usize) -> u8 {
        ((req >> 8) & 0xff) as u8
    }

    /// Extracts the command number (`_IOC_NR`).
    #[must_use]
    pub const fn nr(req: usize) -> u8 {
        (req & 0xff) as u8
    }
}

/// Clean-room Linux DRM/KMS (`_IOC_TYPE == b'd'`) ioctl marshaling descriptors
/// matching Ferric's `driver-graphics` (`redox-ioctl::drm`) wire format.
pub mod drm {
    /// Linux DRM `ioctl` magic type byte (`'d'`, `0x64`).
    pub const IOCTL_BASE: u8 = b'd';
    /// Linux DRM character device major number (`226`).
    pub const MAJOR: u64 = 226;

    /// Maximum total byte size accepted for all nested pointer arrays in a
    /// single DRM ioctl call (1 MiB) to bound kernel buffer allocation.
    pub const MAX_ARRAY_BYTES: usize = 1024 * 1024;

    /// `DRM_IOCTL_VERSION` command number.
    pub const NR_VERSION: u8 = 0x00;
    /// `DRM_IOCTL_GET_UNIQUE` command number.
    pub const NR_GET_UNIQUE: u8 = 0x01;
    /// `DRM_IOCTL_SET_VERSION` command number.
    pub const NR_SET_VERSION: u8 = 0x07;
    /// `DRM_IOCTL_GET_CAP` command number.
    pub const NR_GET_CAP: u8 = 0x0C;
    /// `DRM_IOCTL_SET_CLIENT_CAP` command number.
    pub const NR_SET_CLIENT_CAP: u8 = 0x0D;
    /// `DRM_IOCTL_MODE_GETRESOURCES` command number.
    pub const NR_MODE_CARD_RES: u8 = 0xA0;
    /// `DRM_IOCTL_MODE_GETCRTC` command number.
    pub const NR_MODE_GET_CRTC: u8 = 0xA1;
    /// `DRM_IOCTL_MODE_SETCRTC` command number.
    pub const NR_MODE_SET_CRTC: u8 = 0xA2;
    /// `DRM_IOCTL_MODE_CURSOR` command number.
    pub const NR_MODE_CURSOR: u8 = 0xA3;
    /// `DRM_IOCTL_MODE_GETGAMMA` command number.
    pub const NR_MODE_GETGAMMA: u8 = 0xA4;
    /// `DRM_IOCTL_MODE_SETGAMMA` command number.
    pub const NR_MODE_SETGAMMA: u8 = 0xA5;
    /// `DRM_IOCTL_MODE_GETENCODER` command number.
    pub const NR_MODE_GET_ENCODER: u8 = 0xA6;
    /// `DRM_IOCTL_MODE_GETCONNECTOR` command number.
    pub const NR_MODE_GET_CONNECTOR: u8 = 0xA7;
    /// `DRM_IOCTL_MODE_GETPROPERTY` command number.
    pub const NR_MODE_GET_PROPERTY: u8 = 0xAA;
    /// `DRM_IOCTL_MODE_SETPROPERTY` command number.
    pub const NR_MODE_SET_PROPERTY: u8 = 0xAB;
    /// `DRM_IOCTL_MODE_GETPROPBLOB` command number.
    pub const NR_MODE_GET_PROP_BLOB: u8 = 0xAC;
    /// `DRM_IOCTL_MODE_GETFB` command number.
    pub const NR_MODE_GET_FB: u8 = 0xAD;
    /// `DRM_IOCTL_MODE_ADDFB` command number.
    pub const NR_MODE_ADD_FB: u8 = 0xAE;
    /// `DRM_IOCTL_MODE_RMFB` command number.
    pub const NR_MODE_RM_FB: u8 = 0xAF;
    /// `DRM_IOCTL_MODE_PAGE_FLIP` command number.
    pub const NR_MODE_PAGE_FLIP: u8 = 0xB0;
    /// `DRM_IOCTL_MODE_DIRTYFB` command number.
    pub const NR_MODE_DIRTYFB: u8 = 0xB1;
    /// `DRM_IOCTL_MODE_CREATE_DUMB` command number.
    pub const NR_MODE_CREATE_DUMB: u8 = 0xB2;
    /// `DRM_IOCTL_MODE_MAP_DUMB` command number.
    pub const NR_MODE_MAP_DUMB: u8 = 0xB3;
    /// `DRM_IOCTL_MODE_DESTROY_DUMB` command number.
    pub const NR_MODE_DESTROY_DUMB: u8 = 0xB4;
    /// `DRM_IOCTL_MODE_GETPLANERESOURCES` command number.
    pub const NR_MODE_GET_PLANE_RES: u8 = 0xB5;
    /// `DRM_IOCTL_MODE_GETPLANE` command number.
    pub const NR_MODE_GET_PLANE: u8 = 0xB6;
    /// `DRM_IOCTL_MODE_SETPLANE` command number.
    pub const NR_MODE_SET_PLANE: u8 = 0xB7;
    /// `DRM_IOCTL_MODE_ADDFB2` command number.
    pub const NR_MODE_ADD_FB2: u8 = 0xB8;
    /// `DRM_IOCTL_MODE_OBJ_GETPROPERTIES` command number.
    pub const NR_MODE_OBJ_GET_PROPERTIES: u8 = 0xB9;
    /// `DRM_IOCTL_MODE_CURSOR2` command number.
    pub const NR_MODE_CURSOR2: u8 = 0xBB;
    /// `DRM_IOCTL_MODE_GETFB2` command number.
    pub const NR_MODE_GET_FB2: u8 = 0xCE;
    /// `DRM_IOCTL_MODE_CLOSEFB` command number.
    pub const NR_MODE_CLOSE_FB: u8 = 0xD0;
    /// `DRM_IOCTL_SET_CLIENT_NAME` command number.
    pub const NR_SET_CLIENT_NAME: u8 = 0xD1;

    /// One contiguous non-pointer field slice copied between the Linux user
    /// struct (`user_off`) and the `redox-ioctl` noncounted header (`wire_off`).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct FieldSpan {
        /// Byte offset inside the 64-bit Linux UAPI struct.
        pub user_off: usize,
        /// Byte offset inside the `redox-ioctl` noncounted header.
        pub wire_off: usize,
        /// Number of bytes to copy.
        pub len: usize,
    }

    /// Width of the element-count field associated with a nested user pointer.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum CountWidth {
        /// 32-bit unsigned element count (`u32`).
        U32,
        /// 64-bit unsigned element count (`u64` / `__kernel_size_t`).
        U64,
    }

    /// One nested user pointer array serialized immediately after the
    /// `redox-ioctl` noncounted header.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct ArrayField {
        /// Byte offset of the 64-bit user pointer inside the Linux UAPI struct.
        pub ptr_user_off: usize,
        /// Byte offset of the element-count field inside the Linux UAPI struct.
        pub count_user_off: usize,
        /// Integer width of the element-count field.
        pub count_width: CountWidth,
        /// Element size in bytes (`size_of::<El>()`).
        pub elem_size: usize,
    }

    /// Declarative marshaling specification for one 64-bit Linux DRM ioctl.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct DrmIoctlSpec {
        /// DRM command number (`_IOC_NR`), which also equals the
        /// `redox_ioctl::drm` metadata opcode.
        pub nr: u8,
        /// Byte size of the 64-bit Linux UAPI struct (`x86_64` and `aarch64`).
        pub user_size: usize,
        /// Byte size of the `redox_ioctl::drm` noncounted wire header.
        pub wire_header_size: usize,
        /// Whether the updated struct and arrays are written back to userspace.
        pub writes_back: bool,
        /// Field spans copied between user struct and wire header.
        pub spans: &'static [FieldSpan],
        /// Nested user-pointer arrays in wire declaration order.
        pub arrays: &'static [ArrayField],
    }

    impl DrmIoctlSpec {
        /// Packs scalar fields from `user_struct` into `wire_header`
        /// (which must be `self.wire_header_size` zeroed bytes).
        #[must_use]
        pub fn pack_header(&self, user_struct: &[u8], wire_header: &mut [u8]) -> bool {
            if user_struct.len() < self.user_size || wire_header.len() < self.wire_header_size {
                return false;
            }
            for span in self.spans {
                let Some(src) =
                    user_struct.get(span.user_off..span.user_off.saturating_add(span.len))
                else {
                    return false;
                };
                let Some(dst) =
                    wire_header.get_mut(span.wire_off..span.wire_off.saturating_add(span.len))
                else {
                    return false;
                };
                dst.copy_from_slice(src);
            }
            true
        }

        /// Unpacks updated scalar fields from `wire_header` back into
        /// `user_struct` (preserving user pointer fields untouched).
        #[must_use]
        pub fn unpack_header(&self, wire_header: &[u8], user_struct: &mut [u8]) -> bool {
            if user_struct.len() < self.user_size || wire_header.len() < self.wire_header_size {
                return false;
            }
            for span in self.spans {
                let Some(src) =
                    wire_header.get(span.wire_off..span.wire_off.saturating_add(span.len))
                else {
                    return false;
                };
                let Some(dst) =
                    user_struct.get_mut(span.user_off..span.user_off.saturating_add(span.len))
                else {
                    return false;
                };
                dst.copy_from_slice(src);
            }
            true
        }

        /// Reads `(user_ptr, byte_len)` for nested array `arr` from `user_struct`,
        /// returning `None` on overflow or if `byte_len > MAX_ARRAY_BYTES`.
        #[must_use]
        pub fn read_array_desc(
            &self,
            user_struct: &[u8],
            arr: &ArrayField,
        ) -> Option<(usize, usize)> {
            let ptr_bytes: [u8; 8] = user_struct
                .get(arr.ptr_user_off..arr.ptr_user_off.saturating_add(8))?
                .try_into()
                .ok()?;
            let ptr = u64::from_ne_bytes(ptr_bytes) as usize;
            let count: usize = match arr.count_width {
                CountWidth::U32 => {
                    let b: [u8; 4] = user_struct
                        .get(arr.count_user_off..arr.count_user_off.saturating_add(4))?
                        .try_into()
                        .ok()?;
                    u32::from_ne_bytes(b) as usize
                }
                CountWidth::U64 => {
                    let b: [u8; 8] = user_struct
                        .get(arr.count_user_off..arr.count_user_off.saturating_add(8))?
                        .try_into()
                        .ok()?;
                    usize::try_from(u64::from_ne_bytes(b)).ok()?
                }
            };
            let byte_len = count.checked_mul(arr.elem_size)?;
            if byte_len > MAX_ARRAY_BYTES {
                return None;
            }
            Some((ptr, byte_len))
        }
    }

    const fn plain(nr: u8, size: usize, writes_back: bool) -> DrmIoctlSpec {
        // Static 1-element spans cannot reference a runtime `size`, so callers
        // use `plain_spec!` below.
        let _ = (nr, size, writes_back);
        DrmIoctlSpec {
            nr: 0,
            user_size: 0,
            wire_header_size: 0,
            writes_back: false,
            spans: &[],
            arrays: &[],
        }
    }

    macro_rules! plain_spec {
        ($nr:expr, $size:expr, $wb:expr) => {
            DrmIoctlSpec {
                nr: $nr,
                user_size: $size,
                wire_header_size: $size,
                writes_back: $wb,
                spans: &[FieldSpan {
                    user_off: 0,
                    wire_off: 0,
                    len: $size,
                }],
                arrays: &[],
            }
        };
    }

    /// Looks up the marshaling specification for a Linux DRM ioctl command
    /// number (`_IOC_NR`). Returns `None` for unsupported DRM ioctls.
    #[must_use]
    pub const fn spec_for_nr(nr: u8) -> Option<DrmIoctlSpec> {
        let _ = plain;
        Some(match nr {
            // drm_version: major(0), minor(4), patch(8), pad(12),
            // name_len(16), name(24), date_len(32), date(40), desc_len(48), desc(56)
            NR_VERSION => DrmIoctlSpec {
                nr: NR_VERSION,
                user_size: 64,
                wire_header_size: 40,
                writes_back: true,
                spans: &[
                    FieldSpan {
                        user_off: 0,
                        wire_off: 0,
                        len: 12,
                    },
                    FieldSpan {
                        user_off: 16,
                        wire_off: 16,
                        len: 8,
                    },
                    FieldSpan {
                        user_off: 32,
                        wire_off: 24,
                        len: 8,
                    },
                    FieldSpan {
                        user_off: 48,
                        wire_off: 32,
                        len: 8,
                    },
                ],
                arrays: &[
                    ArrayField {
                        ptr_user_off: 24,
                        count_user_off: 16,
                        count_width: CountWidth::U64,
                        elem_size: 1,
                    },
                    ArrayField {
                        ptr_user_off: 40,
                        count_user_off: 32,
                        count_width: CountWidth::U64,
                        elem_size: 1,
                    },
                    ArrayField {
                        ptr_user_off: 56,
                        count_user_off: 48,
                        count_width: CountWidth::U64,
                        elem_size: 1,
                    },
                ],
            },
            // drm_unique: unique_len(0), unique(8)
            NR_GET_UNIQUE => DrmIoctlSpec {
                nr: NR_GET_UNIQUE,
                user_size: 16,
                wire_header_size: 8,
                writes_back: true,
                spans: &[FieldSpan {
                    user_off: 0,
                    wire_off: 0,
                    len: 8,
                }],
                arrays: &[ArrayField {
                    ptr_user_off: 8,
                    count_user_off: 0,
                    count_width: CountWidth::U64,
                    elem_size: 1,
                }],
            },
            NR_SET_VERSION => plain_spec!(NR_SET_VERSION, 16, true),
            NR_GET_CAP => plain_spec!(NR_GET_CAP, 16, true),
            NR_SET_CLIENT_CAP => plain_spec!(NR_SET_CLIENT_CAP, 16, false),
            // drm_mode_card_res: 4 ptrs(0..32), 8 u32s(32..64)
            NR_MODE_CARD_RES => DrmIoctlSpec {
                nr: NR_MODE_CARD_RES,
                user_size: 64,
                wire_header_size: 32,
                writes_back: true,
                spans: &[FieldSpan {
                    user_off: 32,
                    wire_off: 0,
                    len: 32,
                }],
                arrays: &[
                    ArrayField {
                        ptr_user_off: 0,
                        count_user_off: 32,
                        count_width: CountWidth::U32,
                        elem_size: 4,
                    },
                    ArrayField {
                        ptr_user_off: 8,
                        count_user_off: 36,
                        count_width: CountWidth::U32,
                        elem_size: 4,
                    },
                    ArrayField {
                        ptr_user_off: 16,
                        count_user_off: 40,
                        count_width: CountWidth::U32,
                        elem_size: 4,
                    },
                    ArrayField {
                        ptr_user_off: 24,
                        count_user_off: 44,
                        count_width: CountWidth::U32,
                        elem_size: 4,
                    },
                ],
            },
            // drm_mode_crtc: set_connectors_ptr(0), count_connectors..mode(8..104)
            NR_MODE_GET_CRTC => DrmIoctlSpec {
                nr: NR_MODE_GET_CRTC,
                user_size: 104,
                wire_header_size: 96,
                writes_back: true,
                spans: &[FieldSpan {
                    user_off: 8,
                    wire_off: 0,
                    len: 96,
                }],
                arrays: &[ArrayField {
                    ptr_user_off: 0,
                    count_user_off: 8,
                    count_width: CountWidth::U32,
                    elem_size: 4,
                }],
            },
            NR_MODE_SET_CRTC => DrmIoctlSpec {
                nr: NR_MODE_SET_CRTC,
                user_size: 104,
                wire_header_size: 96,
                writes_back: true,
                spans: &[FieldSpan {
                    user_off: 8,
                    wire_off: 0,
                    len: 96,
                }],
                arrays: &[ArrayField {
                    ptr_user_off: 0,
                    count_user_off: 8,
                    count_width: CountWidth::U32,
                    elem_size: 4,
                }],
            },
            NR_MODE_CURSOR => plain_spec!(NR_MODE_CURSOR, 28, false),
            // drm_mode_crtc_lut: crtc_id(0), gamma_size(4), red(8), green(16), blue(24)
            NR_MODE_GETGAMMA => DrmIoctlSpec {
                nr: NR_MODE_GETGAMMA,
                user_size: 32,
                wire_header_size: 8,
                writes_back: true,
                spans: &[FieldSpan {
                    user_off: 0,
                    wire_off: 0,
                    len: 8,
                }],
                arrays: &[
                    ArrayField {
                        ptr_user_off: 8,
                        count_user_off: 4,
                        count_width: CountWidth::U32,
                        elem_size: 2,
                    },
                    ArrayField {
                        ptr_user_off: 16,
                        count_user_off: 4,
                        count_width: CountWidth::U32,
                        elem_size: 2,
                    },
                    ArrayField {
                        ptr_user_off: 24,
                        count_user_off: 4,
                        count_width: CountWidth::U32,
                        elem_size: 2,
                    },
                ],
            },
            NR_MODE_SETGAMMA => DrmIoctlSpec {
                nr: NR_MODE_SETGAMMA,
                user_size: 32,
                wire_header_size: 8,
                writes_back: false,
                spans: &[FieldSpan {
                    user_off: 0,
                    wire_off: 0,
                    len: 8,
                }],
                arrays: &[
                    ArrayField {
                        ptr_user_off: 8,
                        count_user_off: 4,
                        count_width: CountWidth::U32,
                        elem_size: 2,
                    },
                    ArrayField {
                        ptr_user_off: 16,
                        count_user_off: 4,
                        count_width: CountWidth::U32,
                        elem_size: 2,
                    },
                    ArrayField {
                        ptr_user_off: 24,
                        count_user_off: 4,
                        count_width: CountWidth::U32,
                        elem_size: 2,
                    },
                ],
            },
            NR_MODE_GET_ENCODER => plain_spec!(NR_MODE_GET_ENCODER, 20, true),
            // drm_mode_get_connector: 4 ptrs(0..32), 12 u32s(32..80)
            NR_MODE_GET_CONNECTOR => DrmIoctlSpec {
                nr: NR_MODE_GET_CONNECTOR,
                user_size: 80,
                wire_header_size: 48,
                writes_back: true,
                spans: &[FieldSpan {
                    user_off: 32,
                    wire_off: 0,
                    len: 48,
                }],
                arrays: &[
                    ArrayField {
                        ptr_user_off: 0,
                        count_user_off: 40,
                        count_width: CountWidth::U32,
                        elem_size: 4,
                    },
                    ArrayField {
                        ptr_user_off: 8,
                        count_user_off: 32,
                        count_width: CountWidth::U32,
                        elem_size: 68,
                    },
                    ArrayField {
                        ptr_user_off: 16,
                        count_user_off: 36,
                        count_width: CountWidth::U32,
                        elem_size: 4,
                    },
                    ArrayField {
                        ptr_user_off: 24,
                        count_user_off: 36,
                        count_width: CountWidth::U32,
                        elem_size: 8,
                    },
                ],
            },
            // drm_mode_get_property: values_ptr(0), enum_blob_ptr(8), scalar fields(16..64)
            NR_MODE_GET_PROPERTY => DrmIoctlSpec {
                nr: NR_MODE_GET_PROPERTY,
                user_size: 64,
                wire_header_size: 48,
                writes_back: true,
                spans: &[FieldSpan {
                    user_off: 16,
                    wire_off: 0,
                    len: 48,
                }],
                arrays: &[
                    ArrayField {
                        ptr_user_off: 0,
                        count_user_off: 56,
                        count_width: CountWidth::U32,
                        elem_size: 8,
                    },
                    ArrayField {
                        ptr_user_off: 8,
                        count_user_off: 60,
                        count_width: CountWidth::U32,
                        elem_size: 40,
                    },
                ],
            },
            // Note: `NR_MODE_SET_PROPERTY` (0xAB) is intentionally omitted until
            // `driver-graphics` implements mutable connector property writes, so
            // `spec_for_nr` stays strictly 1:1 with `driver-graphics::ioctl::call_ioctl`.
            // drm_mode_get_blob: blob_id(0), length(4), data_ptr(8)
            NR_MODE_GET_PROP_BLOB => DrmIoctlSpec {
                nr: NR_MODE_GET_PROP_BLOB,
                user_size: 16,
                wire_header_size: 8,
                writes_back: true,
                spans: &[FieldSpan {
                    user_off: 0,
                    wire_off: 0,
                    len: 8,
                }],
                arrays: &[ArrayField {
                    ptr_user_off: 8,
                    count_user_off: 4,
                    count_width: CountWidth::U32,
                    elem_size: 1,
                }],
            },
            NR_MODE_GET_FB => plain_spec!(NR_MODE_GET_FB, 28, true),
            NR_MODE_ADD_FB => plain_spec!(NR_MODE_ADD_FB, 28, true),
            NR_MODE_RM_FB => plain_spec!(NR_MODE_RM_FB, 4, true),
            NR_MODE_PAGE_FLIP => plain_spec!(NR_MODE_PAGE_FLIP, 24, true),
            // drm_mode_fb_dirty_cmd: 4 u32s(0..16), clips_ptr(16)
            NR_MODE_DIRTYFB => DrmIoctlSpec {
                nr: NR_MODE_DIRTYFB,
                user_size: 24,
                wire_header_size: 16,
                writes_back: true,
                spans: &[FieldSpan {
                    user_off: 0,
                    wire_off: 0,
                    len: 16,
                }],
                arrays: &[ArrayField {
                    ptr_user_off: 16,
                    count_user_off: 12,
                    count_width: CountWidth::U32,
                    elem_size: 8,
                }],
            },
            NR_MODE_CREATE_DUMB => plain_spec!(NR_MODE_CREATE_DUMB, 32, true),
            NR_MODE_MAP_DUMB => plain_spec!(NR_MODE_MAP_DUMB, 16, true),
            NR_MODE_DESTROY_DUMB => plain_spec!(NR_MODE_DESTROY_DUMB, 4, true),
            // drm_mode_get_plane_res: plane_id_ptr(0), count_planes(8), pad(12)
            NR_MODE_GET_PLANE_RES => DrmIoctlSpec {
                nr: NR_MODE_GET_PLANE_RES,
                user_size: 16,
                wire_header_size: 4,
                writes_back: true,
                spans: &[FieldSpan {
                    user_off: 8,
                    wire_off: 0,
                    len: 4,
                }],
                arrays: &[ArrayField {
                    ptr_user_off: 0,
                    count_user_off: 8,
                    count_width: CountWidth::U32,
                    elem_size: 4,
                }],
            },
            // drm_mode_get_plane: 6 u32s(0..24), format_type_ptr(24)
            NR_MODE_GET_PLANE => DrmIoctlSpec {
                nr: NR_MODE_GET_PLANE,
                user_size: 32,
                wire_header_size: 24,
                writes_back: true,
                spans: &[FieldSpan {
                    user_off: 0,
                    wire_off: 0,
                    len: 24,
                }],
                arrays: &[ArrayField {
                    ptr_user_off: 24,
                    count_user_off: 20,
                    count_width: CountWidth::U32,
                    elem_size: 4,
                }],
            },
            NR_MODE_SET_PLANE => plain_spec!(NR_MODE_SET_PLANE, 48, true),
            NR_MODE_ADD_FB2 => plain_spec!(NR_MODE_ADD_FB2, 104, true),
            // drm_mode_obj_get_properties: props_ptr(0), prop_values_ptr(8), 3 u32s(16..28), pad(28)
            NR_MODE_OBJ_GET_PROPERTIES => DrmIoctlSpec {
                nr: NR_MODE_OBJ_GET_PROPERTIES,
                user_size: 32,
                wire_header_size: 12,
                writes_back: true,
                spans: &[FieldSpan {
                    user_off: 16,
                    wire_off: 0,
                    len: 12,
                }],
                arrays: &[
                    ArrayField {
                        ptr_user_off: 0,
                        count_user_off: 16,
                        count_width: CountWidth::U32,
                        elem_size: 4,
                    },
                    ArrayField {
                        ptr_user_off: 8,
                        count_user_off: 16,
                        count_width: CountWidth::U32,
                        elem_size: 8,
                    },
                ],
            },
            NR_MODE_CURSOR2 => plain_spec!(NR_MODE_CURSOR2, 36, false),
            NR_MODE_GET_FB2 => plain_spec!(NR_MODE_GET_FB2, 104, true),
            NR_MODE_CLOSE_FB => plain_spec!(NR_MODE_CLOSE_FB, 8, true),
            // drm_set_client_name: name_len(0), name(8)
            NR_SET_CLIENT_NAME => DrmIoctlSpec {
                nr: NR_SET_CLIENT_NAME,
                user_size: 16,
                wire_header_size: 8,
                writes_back: false,
                spans: &[FieldSpan {
                    user_off: 0,
                    wire_off: 0,
                    len: 8,
                }],
                arrays: &[ArrayField {
                    ptr_user_off: 8,
                    count_user_off: 0,
                    count_width: CountWidth::U64,
                    elem_size: 1,
                }],
            },
            _ => return None,
        })
    }
}

/// Clean-room Linux `evdev` (`/dev/input/event*`, `_IOC_TYPE == b'E'`) ABI
/// types, constants, and `kcall` forwarding protocol.
pub mod evdev {
    /// Linux `evdev` `ioctl` magic type byte (`'E'`, `0x45`).
    pub const IOCTL_BASE: u8 = b'E';
    /// Linux input character device major number (`13`).
    pub const INPUT_MAJOR: u64 = 13;
    /// First `evdev` minor number (`event0` = 64, `event1` = 65, ...).
    pub const EVDEV_MINOR_BASE: u64 = 64;
    /// Standard `evdev` protocol version reported by `EVIOCGVERSION` (`0x010001`).
    pub const EV_VERSION: u32 = 0x0001_0001;

    /// Ferric scheme `call()` metadata tag for forwarding Linux `EVIOC*` ioctls
    /// (`metadata = [EVDEV_CALL_TAG, linux_ioctl_request as u64]`).
    pub const EVDEV_CALL_TAG: u64 = 0x4556_4445_5600_0001;
    /// Maximum ioctl payload size forwarded to `evdev` schemes (4 KiB).
    pub const MAX_IOCTL_PAYLOAD: usize = 4096;

    /// Synchronization event type (`EV_SYN`).
    pub const EV_SYN: u16 = 0x00;
    /// Key / button event type (`EV_KEY`).
    pub const EV_KEY: u16 = 0x01;
    /// Relative axis movement (`EV_REL`).
    pub const EV_REL: u16 = 0x02;
    /// Absolute axis position (`EV_ABS`).
    pub const EV_ABS: u16 = 0x03;

    /// Synchronization report code (`SYN_REPORT`).
    pub const SYN_REPORT: u16 = 0x00;

    /// Relative X movement (`REL_X`).
    pub const REL_X: u16 = 0x00;
    /// Relative Y movement (`REL_Y`).
    pub const REL_Y: u16 = 0x01;
    /// Horizontal scroll wheel (`REL_HWHEEL`).
    pub const REL_HWHEEL: u16 = 0x06;
    /// Vertical scroll wheel (`REL_WHEEL`).
    pub const REL_WHEEL: u16 = 0x08;

    /// Absolute X coordinate (`ABS_X`).
    pub const ABS_X: u16 = 0x00;
    /// Absolute Y coordinate (`ABS_Y`).
    pub const ABS_Y: u16 = 0x01;

    /// Left mouse button (`BTN_LEFT`).
    pub const BTN_LEFT: u16 = 0x110;
    /// Right mouse button (`BTN_RIGHT`).
    pub const BTN_RIGHT: u16 = 0x111;
    /// Middle mouse button (`BTN_MIDDLE`).
    pub const BTN_MIDDLE: u16 = 0x112;

    /// Virtual bus type (`BUS_VIRTUAL`).
    pub const BUS_VIRTUAL: u16 = 0x06;

    /// `EVIOCGVERSION` `_IOC_NR`.
    pub const NR_GVERSION: u8 = 0x01;
    /// `EVIOCGID` `_IOC_NR`.
    pub const NR_GID: u8 = 0x02;
    /// `EVIOCGNAME(len)` `_IOC_NR`.
    pub const NR_GNAME: u8 = 0x06;
    /// `EVIOCGPHYS(len)` `_IOC_NR`.
    pub const NR_GPHYS: u8 = 0x07;
    /// `EVIOCGUNIQ(len)` `_IOC_NR`.
    pub const NR_GUNIQ: u8 = 0x08;
    /// `EVIOCGPROP(len)` `_IOC_NR`.
    pub const NR_GPROP: u8 = 0x09;
    /// Base `_IOC_NR` for `EVIOCGBIT(ev, len)` (`0x20 + ev`, `ev < 0x20`).
    pub const NR_GBIT_BASE: u8 = 0x20;
    /// Base `_IOC_NR` for `EVIOCGABS(abs)` (`0x40 + abs`, `abs < 0x40`).
    pub const NR_GABS_BASE: u8 = 0x40;
    /// `EVIOCGRAB` `_IOC_NR`.
    pub const NR_GRAB: u8 = 0x90;
    /// `EVIOCSCLOCKID` `_IOC_NR`.
    pub const NR_SCLOCKID: u8 = 0xa0;

    /// 64-bit Linux `struct input_event` (24 bytes on both `x86_64` and `aarch64`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    #[repr(C)]
    pub struct InputEvent {
        /// Event timestamp seconds (`tv_sec`).
        pub tv_sec: i64,
        /// Event timestamp microseconds (`tv_usec`).
        pub tv_usec: i64,
        /// Event type (`EV_SYN`, `EV_KEY`, `EV_REL`, `EV_ABS`).
        pub type_: u16,
        /// Event code (`KEY_*`, `BTN_*`, `REL_*`, `SYN_REPORT`).
        pub code: u16,
        /// Event value (key state 0/1/2 or axis delta/position).
        pub value: i32,
    }

    const _: () = assert!(core::mem::size_of::<InputEvent>() == 24);

    impl InputEvent {
        /// Wire size of 64-bit `struct input_event` in bytes.
        pub const WIRE_SIZE: usize = 24;

        /// Encodes this `InputEvent` into 24 native-endian bytes.
        #[must_use]
        pub fn to_bytes(&self) -> [u8; Self::WIRE_SIZE] {
            let mut out = [0u8; Self::WIRE_SIZE];
            out[0..8].copy_from_slice(&self.tv_sec.to_ne_bytes());
            out[8..16].copy_from_slice(&self.tv_usec.to_ne_bytes());
            out[16..18].copy_from_slice(&self.type_.to_ne_bytes());
            out[18..20].copy_from_slice(&self.code.to_ne_bytes());
            out[20..24].copy_from_slice(&self.value.to_ne_bytes());
            out
        }

        /// Decodes a 24-byte `struct input_event`.
        #[must_use]
        pub fn from_bytes(bytes: &[u8; Self::WIRE_SIZE]) -> Self {
            let get8 = |off: usize| -> i64 {
                bytes
                    .get(off..off.saturating_add(8))
                    .and_then(|s| s.try_into().ok())
                    .map_or(0, i64::from_ne_bytes)
            };
            let get2 = |off: usize| -> u16 {
                bytes
                    .get(off..off.saturating_add(2))
                    .and_then(|s| s.try_into().ok())
                    .map_or(0, u16::from_ne_bytes)
            };
            let get4 = |off: usize| -> i32 {
                bytes
                    .get(off..off.saturating_add(4))
                    .and_then(|s| s.try_into().ok())
                    .map_or(0, i32::from_ne_bytes)
            };
            Self {
                tv_sec: get8(0),
                tv_usec: get8(8),
                type_: get2(16),
                code: get2(18),
                value: get4(20),
            }
        }
    }

    /// Linux `struct input_id` (8 bytes, returned by `EVIOCGID`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    #[repr(C)]
    pub struct InputId {
        /// Bus type (`BUS_VIRTUAL`, etc.).
        pub bustype: u16,
        /// Vendor identifier.
        pub vendor: u16,
        /// Product identifier.
        pub product: u16,
        /// Device version.
        pub version: u16,
    }

    const _: () = assert!(core::mem::size_of::<InputId>() == 8);

    impl InputId {
        /// Encodes this `InputId` into 8 native-endian bytes.
        #[must_use]
        pub fn to_bytes(&self) -> [u8; 8] {
            let mut out = [0u8; 8];
            out[0..2].copy_from_slice(&self.bustype.to_ne_bytes());
            out[2..4].copy_from_slice(&self.vendor.to_ne_bytes());
            out[4..6].copy_from_slice(&self.product.to_ne_bytes());
            out[6..8].copy_from_slice(&self.version.to_ne_bytes());
            out
        }
    }

    /// Linux `struct input_absinfo` (24 bytes, returned by `EVIOCGABS`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    #[repr(C)]
    pub struct InputAbsInfo {
        /// Latest reported axis value.
        pub value: i32,
        /// Minimum axis value.
        pub minimum: i32,
        /// Maximum axis value.
        pub maximum: i32,
        /// Noise filter fuzz value.
        pub fuzz: i32,
        /// Center deadzone flat value.
        pub flat: i32,
        /// Axis resolution in units per millimeter or radian.
        pub resolution: i32,
    }

    const _: () = assert!(core::mem::size_of::<InputAbsInfo>() == 24);

    impl InputAbsInfo {
        /// Encodes this `InputAbsInfo` into 24 native-endian bytes.
        #[must_use]
        pub fn to_bytes(&self) -> [u8; 24] {
            let mut out = [0u8; 24];
            out[0..4].copy_from_slice(&self.value.to_ne_bytes());
            out[4..8].copy_from_slice(&self.minimum.to_ne_bytes());
            out[8..12].copy_from_slice(&self.maximum.to_ne_bytes());
            out[12..16].copy_from_slice(&self.fuzz.to_ne_bytes());
            out[16..20].copy_from_slice(&self.flat.to_ne_bytes());
            out[20..24].copy_from_slice(&self.resolution.to_ne_bytes());
            out
        }
    }

    /// Sets bit `bit` in a Linux `EVIOCGBIT` little-endian bitset buffer.
    pub fn set_bit(buf: &mut [u8], bit: usize) {
        let byte_idx = bit / 8;
        let bit_idx = bit % 8;
        if let Some(slot) = buf.get_mut(byte_idx) {
            *slot |= 1u8 << bit_idx;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{drm, evdev, ioc};

    #[test]
    fn ioc_encode_and_decode_round_trip() {
        let req = ioc::encode(ioc::READ_WRITE, drm::IOCTL_BASE, drm::NR_VERSION, 64) as usize;
        assert_eq!(ioc::dir(req), ioc::READ_WRITE);
        assert_eq!(ioc::ty(req), b'd');
        assert_eq!(ioc::nr(req), 0x00);
        assert_eq!(ioc::size(req), 64);

        let ev_ver = ioc::encode(ioc::READ, evdev::IOCTL_BASE, evdev::NR_GVERSION, 4) as usize;
        assert_eq!(ioc::dir(ev_ver), ioc::READ);
        assert_eq!(ioc::ty(ev_ver), b'E');
        assert_eq!(ioc::nr(ev_ver), 0x01);
        assert_eq!(ioc::size(ev_ver), 4);
    }

    #[test]
    fn drm_version_pack_and_unpack_preserves_pointers() {
        let spec = drm::spec_for_nr(drm::NR_VERSION).expect("DRM_IOCTL_VERSION spec");
        assert_eq!(spec.user_size, 64);
        assert_eq!(spec.wire_header_size, 40);
        assert_eq!(spec.arrays.len(), 3);

        let mut user = [0u8; 64];
        // Set name_len=16 @16, name_ptr=0x1000 @24, date_len=8 @32, date_ptr=0x2000 @40
        user[16..24].copy_from_slice(&16u64.to_ne_bytes());
        user[24..32].copy_from_slice(&0x1000u64.to_ne_bytes());
        user[32..40].copy_from_slice(&8u64.to_ne_bytes());
        user[40..48].copy_from_slice(&0x2000u64.to_ne_bytes());

        let read_u64 = |slice: &[u8]| -> u64 {
            let b: [u8; 8] = slice.try_into().expect("8-byte slice");
            u64::from_ne_bytes(b)
        };
        let read_i32 = |slice: &[u8]| -> i32 {
            let b: [u8; 4] = slice.try_into().expect("4-byte slice");
            i32::from_ne_bytes(b)
        };

        let mut hdr = [0u8; 40];
        assert!(spec.pack_header(&user, &mut hdr));
        assert_eq!(read_u64(&hdr[16..24]), 16);
        assert_eq!(read_u64(&hdr[24..32]), 8);
        assert_eq!(
            spec.read_array_desc(&user, spec.arrays.first().expect("arr0")),
            Some((0x1000, 16))
        );
        assert_eq!(
            spec.read_array_desc(&user, spec.arrays.get(1).expect("arr1")),
            Some((0x2000, 8))
        );

        // Simulate driver replying with major=1, minor=4, name_len=4
        hdr[0..4].copy_from_slice(&1i32.to_ne_bytes());
        hdr[4..8].copy_from_slice(&4i32.to_ne_bytes());
        hdr[16..24].copy_from_slice(&4u64.to_ne_bytes());
        assert!(spec.unpack_header(&hdr, &mut user));
        assert_eq!(read_i32(&user[0..4]), 1);
        assert_eq!(read_i32(&user[4..8]), 4);
        assert_eq!(read_u64(&user[16..24]), 4);
        // Pointers must stay intact
        assert_eq!(read_u64(&user[24..32]), 0x1000);
        assert_eq!(read_u64(&user[40..48]), 0x2000);
    }

    #[test]
    fn drm_spec_table_covers_kms_and_dumb_buffer_ioctls() {
        let supported_nrs = [
            drm::NR_VERSION,
            drm::NR_GET_UNIQUE,
            drm::NR_SET_VERSION,
            drm::NR_GET_CAP,
            drm::NR_SET_CLIENT_CAP,
            drm::NR_MODE_CARD_RES,
            drm::NR_MODE_GET_CRTC,
            drm::NR_MODE_SET_CRTC,
            drm::NR_MODE_CURSOR,
            drm::NR_MODE_GETGAMMA,
            drm::NR_MODE_SETGAMMA,
            drm::NR_MODE_GET_ENCODER,
            drm::NR_MODE_GET_CONNECTOR,
            drm::NR_MODE_GET_PROPERTY,
            drm::NR_MODE_GET_PROP_BLOB,
            drm::NR_MODE_GET_FB,
            drm::NR_MODE_ADD_FB,
            drm::NR_MODE_RM_FB,
            drm::NR_MODE_PAGE_FLIP,
            drm::NR_MODE_DIRTYFB,
            drm::NR_MODE_CREATE_DUMB,
            drm::NR_MODE_MAP_DUMB,
            drm::NR_MODE_DESTROY_DUMB,
            drm::NR_MODE_GET_PLANE_RES,
            drm::NR_MODE_GET_PLANE,
            drm::NR_MODE_SET_PLANE,
            drm::NR_MODE_ADD_FB2,
            drm::NR_MODE_OBJ_GET_PROPERTIES,
            drm::NR_MODE_CURSOR2,
            drm::NR_MODE_GET_FB2,
            drm::NR_MODE_CLOSE_FB,
            drm::NR_SET_CLIENT_NAME,
        ];
        let mut discovered = 0usize;
        for nr in 0u8..=u8::MAX {
            if drm::spec_for_nr(nr).is_some() {
                assert!(
                    supported_nrs.contains(&nr),
                    "unexpected DRM spec nr 0x{nr:02x}"
                );
                discovered += 1;
            }
        }
        assert_eq!(discovered, supported_nrs.len());
        assert!(drm::spec_for_nr(drm::NR_MODE_SET_PROPERTY).is_none());

        for &(nr, user_sz, wire_sz, arrs) in &[
            (drm::NR_GET_CAP, 16, 16, 0),
            (drm::NR_MODE_CARD_RES, 64, 32, 4),
            (drm::NR_MODE_GET_CRTC, 104, 96, 1),
            (drm::NR_MODE_GETGAMMA, 32, 8, 3),
            (drm::NR_MODE_PAGE_FLIP, 24, 24, 0),
            (drm::NR_MODE_GET_CONNECTOR, 80, 48, 4),
            (drm::NR_MODE_CREATE_DUMB, 32, 32, 0),
            (drm::NR_MODE_MAP_DUMB, 16, 16, 0),
            (drm::NR_MODE_DESTROY_DUMB, 4, 4, 0),
            (drm::NR_MODE_ADD_FB2, 104, 104, 0),
            (drm::NR_MODE_GET_PLANE_RES, 16, 4, 1),
            (drm::NR_MODE_OBJ_GET_PROPERTIES, 32, 12, 2),
        ] {
            let s = drm::spec_for_nr(nr).expect("expected DRM spec");
            assert_eq!(s.user_size, user_sz);
            assert_eq!(s.wire_header_size, wire_sz);
            assert_eq!(s.arrays.len(), arrs);
        }
        assert!(drm::spec_for_nr(0xFF).is_none());
    }

    #[test]
    fn evdev_event_and_bitset_round_trip() {
        let ev = evdev::InputEvent {
            tv_sec: 1234,
            tv_usec: 567_890,
            type_: evdev::EV_KEY,
            code: 30, // KEY_A
            value: 1,
        };
        assert_eq!(evdev::InputEvent::from_bytes(&ev.to_bytes()), ev);

        let mut bits = [0u8; 4];
        evdev::set_bit(&mut bits, usize::from(evdev::EV_SYN));
        evdev::set_bit(&mut bits, usize::from(evdev::EV_KEY));
        evdev::set_bit(&mut bits, usize::from(evdev::EV_REL));
        assert_eq!(bits[0], 0b0000_0111);
    }
}
