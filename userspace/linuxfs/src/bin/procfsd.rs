//! `procfsd`: serves `/scheme/procfs` (mounted at `/proc` for Linux ABI
//! processes) from live Ferric Oxide kernel introspection files.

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
        eprintln!("procfsd: Redox schemes are only available on Redox/Ferric Oxide");
        ExitCode::FAILURE
    }
}

#[cfg(target_os = "redox")]
fn redox_main() -> ExitCode {
    use std::fs;
    use std::time::Instant;

    use ferric_linuxfs::procfs::{MemoryStats, ProcDataSource, ProcFs};
    use ferric_linuxfs::scheme::{list_dir_names, serve_forever};

    struct LiveProcSource {
        started: Instant,
    }

    impl ProcDataSource for LiveProcSource {
        fn read_sys_proc(&mut self) -> Option<String> {
            fs::read_to_string("/scheme/sys/proc").ok()
        }

        fn read_sys_cpu(&mut self) -> Option<String> {
            fs::read_to_string("/scheme/sys/cpu").ok()
        }

        fn read_sys_uname(&mut self) -> Option<String> {
            fs::read_to_string("/scheme/sys/uname").ok()
        }

        fn read_sys_stat(&mut self) -> Option<String> {
            fs::read_to_string("/scheme/sys/stat").ok()
        }

        fn memory_stats(&mut self) -> MemoryStats {
            use std::os::fd::AsRawFd as _;
            let Ok(file) = fs::File::open("/scheme/memory") else {
                return MemoryStats::default();
            };
            let Ok(st) = libredox::call::fstatvfs(file.as_raw_fd() as usize) else {
                return MemoryStats::default();
            };
            let bsize = st.f_bsize;
            MemoryStats {
                total_bytes: st.f_blocks.saturating_mul(bsize),
                free_bytes: st.f_bfree.saturating_mul(bsize),
            }
        }

        fn uptime_ns(&mut self) -> u64 {
            if let Ok(ts) = libredox::call::clock_gettime(libredox::flag::CLOCK_MONOTONIC) {
                let secs = u64::try_from(ts.tv_sec).unwrap_or(0);
                let nsec = u64::try_from(ts.tv_nsec).unwrap_or(0);
                return secs.saturating_mul(1_000_000_000).saturating_add(nsec);
            }
            u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX)
        }

        fn active_schemes(&mut self) -> Vec<String> {
            list_dir_names("/scheme")
        }
    }

    let scheme_name = std::env::args()
        .nth(1)
        .unwrap_or_else(|| String::from("procfs"));
    let fs = ProcFs::new(LiveProcSource {
        started: Instant::now(),
    });
    if let Err(err) = serve_forever(fs, &scheme_name) {
        eprintln!("procfsd: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
