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
    use std::fs::File;
    use std::io::Read as _;

    use ferric_linuxfs::devfs::{DevBackend, DevFs};
    use ferric_linuxfs::scheme::{list_dir_names, serve_forever};
    use ferric_linuxfs::vfs::FsError;

    struct LiveDevBackend;

    impl DevBackend for LiveDevBackend {
        fn fill_random(&mut self, buf: &mut [u8]) -> Result<usize, FsError> {
            let mut file = File::open("/scheme/rand").map_err(|_| FsError::NotFound)?;
            file.read_exact(buf).map_err(|_| FsError::InvalidArgument)?;
            Ok(buf.len())
        }

        fn list_pts(&mut self) -> Vec<String> {
            list_dir_names("/scheme/pty")
                .into_iter()
                .filter(|name| name != "ptmx")
                .collect()
        }

        fn list_dri_schemes(&mut self) -> Vec<String> {
            list_dir_names("/scheme")
                .into_iter()
                .filter(|s| s == "display" || s.starts_with("display."))
                .collect()
        }

        fn list_input_schemes(&mut self) -> Vec<String> {
            list_dir_names("/scheme")
                .into_iter()
                .filter(|s| s == "input" || s.starts_with("input."))
                .collect()
        }
    }

    let scheme_name = std::env::args()
        .nth(1)
        .unwrap_or_else(|| String::from("dev"));
    let fs = DevFs::new(LiveDevBackend);
    if let Err(err) = serve_forever(fs, &scheme_name) {
        eprintln!("devfsd: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
