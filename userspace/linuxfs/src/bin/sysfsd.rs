//! `sysfsd`: serves `/scheme/sysfs` (mounted at `/sys` for Linux ABI
//! processes) from live CPU, PCI, and scheme topology.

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
        eprintln!("sysfsd: Redox schemes are only available on Redox/Ferric Oxide");
        ExitCode::FAILURE
    }
}

#[cfg(target_os = "redox")]
fn redox_main() -> ExitCode {
    use std::fs;

    use ferric_linuxfs::scheme::{list_dir_names, serve_forever};
    use ferric_linuxfs::sysfs::{SysDataSource, SysFs, normalize_pci_bdf};

    struct LiveSysSource;

    impl SysDataSource for LiveSysSource {
        fn cpu_count(&mut self) -> usize {
            let Ok(raw) = fs::read_to_string("/scheme/sys/cpu") else {
                return 1;
            };
            for line in raw.lines() {
                if let Some(rest) = line.trim().strip_prefix("CPUs:")
                    && let Ok(n) = rest.trim().parse::<usize>()
                {
                    return n.max(1);
                }
            }
            1
        }

        fn pci_devices(&mut self) -> Vec<String> {
            list_dir_names("/scheme/pci")
                .into_iter()
                .filter(|name| name != "access")
                .map(|name| normalize_pci_bdf(&name))
                .collect()
        }

        fn active_schemes(&mut self) -> Vec<String> {
            list_dir_names("/scheme")
        }
    }

    let scheme_name = std::env::args()
        .nth(1)
        .unwrap_or_else(|| String::from("sysfs"));
    let fs = SysFs::new(LiveSysSource);
    if let Err(err) = serve_forever(fs, &scheme_name) {
        eprintln!("sysfsd: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
