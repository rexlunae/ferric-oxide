//! `devfsd`: serves `/scheme/dev` (mounted at `/dev` for Linux ABI processes)
//! providing `/dev/{null,zero,full,random,urandom,tty,ptmx,pts/*,shm/*,fd,
//! stdin,stdout,stderr,dri,input}`.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

use std::process::ExitCode;

fn main() -> ExitCode {
    #[cfg(target_os = "redox")]
    {
        redox_main()
    }
    #[cfg(not(target_os = "redox"))]
    {
        eprintln!("devfsd: Redox schemes are only available on Redox/Ferric Oxide");
        ExitCode::FAILURE
    }
}

#[cfg(target_os = "redox")]
fn redox_main() -> ExitCode {
    use std::fs::{File, OpenOptions};
    use std::io::{Read as _, Write as _};

    use ferric_linux_abi::drm_evdev::evdev;
    use ferric_linuxfs::devfs::{
        DevBackend, DevFs, EVDEV_CLOCK_REALTIME, EvdevDevice, OrbInputTranslator,
    };
    use ferric_linuxfs::enumerate_drm_cards;
    use ferric_linuxfs::scheme::{list_dir_names, serve_forever};
    use ferric_linuxfs::vfs::FsError;

    struct LiveDevBackend {
        input_consumer: Option<libredox::Fd>,
        seat_vt: Option<usize>,
        seat_activated: bool,
        translator: OrbInputTranslator,
    }

    impl LiveDevBackend {
        fn new() -> Self {
            let mut backend = Self {
                input_consumer: None,
                seat_vt: None,
                seat_activated: false,
                translator: OrbInputTranslator::default(),
            };
            backend.ensure_input_consumer();
            backend
        }

        fn ensure_input_consumer(&mut self) {
            if self.input_consumer.is_some() {
                if self.seat_vt.is_none() {
                    self.refresh_seat_target();
                }
                return;
            }
            // Open the dedicated Linux seat VT (`consumer_linux` -> VT 7) so
            // starting `devfsd` before `fbcond` never claims VT 2 from the
            // native login console (`config/minimal.toml` runs `inputd -A 2`).
            if let Ok(fd) = libredox::Fd::open(
                "/scheme/input/consumer_linux",
                libredox::flag::O_RDONLY | libredox::flag::O_NONBLOCK | libredox::flag::O_CLOEXEC,
                0,
            ) {
                self.input_consumer = Some(fd);
                self.seat_vt = Some(7);
                self.refresh_seat_target();
            }
        }

        fn refresh_seat_target(&mut self) {
            let Some(ref fd) = self.input_consumer else {
                return;
            };
            let mut buf = [0u8; 256];
            if let Ok(n) = libredox::call::fpath(fd.raw(), &mut buf)
                && let Ok(s) = std::str::from_utf8(&buf[..n])
                && let Some(vt_str) = s.trim_end_matches('\0').rsplit('/').next()
                && let Ok(vt) = vt_str.parse::<usize>()
            {
                self.seat_vt = Some(vt);
            }
        }
    }

    impl DevBackend for LiveDevBackend {
        fn fill_random(&mut self, buf: &mut [u8]) -> Result<usize, FsError> {
            let mut file = File::open("/scheme/rand").map_err(|_| FsError::NotFound)?;
            file.read_exact(buf).map_err(|_| FsError::InvalidArgument)?;
            Ok(buf.len())
        }

        fn write_random(&mut self, buf: &[u8]) -> Result<usize, FsError> {
            let mut file = OpenOptions::new()
                .write(true)
                .open("/scheme/rand")
                .map_err(|_| FsError::NotPermitted)?;
            file.write_all(buf).map_err(|_| FsError::InvalidArgument)?;
            Ok(buf.len())
        }

        fn list_pts(&mut self) -> Vec<String> {
            list_dir_names("/scheme/pty")
                .into_iter()
                .filter(|name| name != "ptmx")
                .collect()
        }

        fn drm_card_targets(&mut self) -> Vec<String> {
            self.ensure_input_consumer();
            let schemes = list_dir_names("/scheme");
            let cards = enumerate_drm_cards(&schemes);
            let vt = self.seat_vt.unwrap_or(7);
            let mut out = Vec::with_capacity(cards.len());
            for (idx, card) in cards.into_iter().enumerate() {
                let target = format!("/scheme/{card}/{vt}/{idx}");
                if self.seat_vt.is_some() || File::open(&target).is_ok() {
                    out.push(target);
                }
            }
            out
        }

        fn on_drm_open(&mut self, _card_index: usize) {
            self.ensure_input_consumer();
            if self.seat_activated {
                return;
            }
            let Some(vt) = self.seat_vt else {
                return;
            };
            if let Ok(ctrl) = libredox::Fd::open(
                "/scheme/input/control",
                libredox::flag::O_WRONLY | libredox::flag::O_CLOEXEC,
                0,
            ) {
                // `inputd::ControlEvent { kind: 1 (VtActivate), data: vt }`
                let mut cmd = [0u8; core::mem::size_of::<usize>() * 2];
                let half = core::mem::size_of::<usize>();
                cmd[..half].copy_from_slice(&1usize.to_ne_bytes());
                cmd[half..].copy_from_slice(&vt.to_ne_bytes());
                if libredox::call::write(ctrl.raw(), &cmd).is_ok() {
                    self.seat_activated = true;
                }
            }
        }

        fn external_event_fd(&mut self) -> Option<usize> {
            self.ensure_input_consumer();
            self.input_consumer.as_ref().map(libredox::Fd::raw)
        }

        fn drain_input_events(&mut self) -> Vec<(EvdevDevice, Vec<evdev::InputEvent>)> {
            self.ensure_input_consumer();
            let Some(fd_raw) = self.input_consumer.as_ref().map(libredox::Fd::raw) else {
                return Vec::new();
            };
            let mut batches: Vec<(EvdevDevice, Vec<evdev::InputEvent>)> = Vec::new();
            let mut buf = [0u8; OrbInputTranslator::ORB_EVENT_SIZE * 32];
            let mut needs_refresh = false;
            loop {
                match libredox::call::read(fd_raw, &mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        for chunk in buf[..n].chunks_exact(OrbInputTranslator::ORB_EVENT_SIZE) {
                            if let Ok(arr) = chunk.try_into()
                                && let Some(batch) = self.translator.translate_bytes(&arr)
                            {
                                batches.push(batch);
                            }
                        }
                        if n < buf.len() {
                            break;
                        }
                    }
                    Err(err) if err.errno() == syscall::error::ESTALE => {
                        needs_refresh = true;
                        break;
                    }
                    Err(_) => break,
                }
            }
            if needs_refresh {
                self.refresh_seat_target();
            }
            batches
        }

        fn clock_time(&self, clock_id: u32) -> (i64, i64) {
            let redox_clk = if clock_id == EVDEV_CLOCK_REALTIME {
                libredox::flag::CLOCK_REALTIME
            } else {
                libredox::flag::CLOCK_MONOTONIC
            };
            if let Ok(ts) = libredox::call::clock_gettime(redox_clk) {
                (ts.tv_sec, ts.tv_nsec / 1_000)
            } else {
                (0, 0)
            }
        }
    }

    let scheme_name = std::env::args()
        .nth(1)
        .unwrap_or_else(|| String::from("dev"));
    let fs = DevFs::new(LiveDevBackend::new());
    if let Err(err) = serve_forever(fs, &scheme_name) {
        eprintln!("devfsd: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
