//! Live kernel tracing from the host in trace mode.
//!
//! A trace-mode run backs guest RAM with a shared file under `/dev/shm`. When the trace
//! kernel logs `trace: host rings at phys 0x<hex>, <n> CPUs x <KiB> KiB`, the harness starts
//!
//! ```text
//! ferric-trace follow --guest-ram <file> --phys 0x<hex> --ram-mib <MiB> --out <run>/trace --live
//! ```
//!
//! which maps the file read-only and appends the rings' records to an ordinary capture
//! directory, so `ferric-trace text`, `counts`, `perfetto` and `otlp` read it. Nothing runs
//! in the guest to get the records out. `follow` stops on SIGINT and flushes; the harness
//! stops it after QEMU has exited, so the last records are kept, and removes the RAM file
//! afterwards.
//!
//! When `follow` has stopped, [`CaptureFiles::read`] notes whether its capture directory is
//! whole (no `INCOMPLETE` marker, a `stats.end`) and how many records its `stats.start` and
//! `stats.end` snapshots say were lost, for the verdict's `trace` check.
//!
//! The `ferric-trace` binary is found with `--ferric-trace`, on `PATH`, or as
//! `target/<profile>/ferric-trace` in the checkout (the newest). It is only needed in trace
//! mode.

use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use ferric_trace::capture;
use rustix::process::{Pid, Signal, kill_process};
use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::observe::HostRings;

/// Finds `ferric-trace`: `explicit`, then `PATH`, then the newest
/// `<repo>/target/*/ferric-trace`.
///
/// # Errors
///
/// [`Error::FerricTraceNotFound`] with every place searched.
pub fn find_ferric_trace(
    explicit: Option<&Path>,
    repo_root: Option<&Path>,
) -> Result<PathBuf, Error> {
    let mut searched = Vec::new();
    if let Some(path) = explicit {
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
        searched.push(path.to_path_buf());
        return Err(Error::FerricTraceNotFound { searched });
    }
    if let Some(paths) = env::var_os("PATH") {
        for dir in env::split_paths(&paths) {
            let candidate = dir.join("ferric-trace");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
        searched.push(PathBuf::from("$PATH"));
    }
    if let Some(root) = repo_root {
        let target = root.join("target");
        let newest = fs::read_dir(&target)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path().join("ferric-trace"))
            .filter_map(|p| Some((fs::metadata(&p).ok()?.modified().ok()?, p)))
            .max();
        if let Some((_, path)) = newest {
            return Ok(path);
        }
        searched.push(target.join("*").join("ferric-trace"));
    }
    Err(Error::FerricTraceNotFound { searched })
}

/// Checks that `binary` has the `follow` subcommand (from the trace-host work) by running
/// `binary follow --help`, so a trace-mode run fails before the guest boots rather than
/// after the kernel announces its rings.
///
/// # Errors
///
/// [`Error::Spawn`] when the program cannot run and [`Error::FollowUnsupported`] when it
/// rejects `follow`.
pub fn check_follow(binary: &Path) -> Result<(), Error> {
    let status = Command::new(binary)
        .args(["follow", "--help"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|source| Error::Spawn {
            program: binary.to_path_buf(),
            source,
        })?;
    if status.success() {
        Ok(())
    } else {
        Err(Error::FollowUnsupported {
            program: binary.to_path_buf(),
            code: status.code(),
        })
    }
}

/// The arguments of `ferric-trace follow` for `rings` in the RAM file `ram`.
pub fn follow_args(ram: &Path, rings: HostRings, ram_mib: u64, out: &Path) -> Vec<OsString> {
    vec![
        "follow".into(),
        "--guest-ram".into(),
        ram.into(),
        "--phys".into(),
        format!("{:#x}", rings.phys).into(),
        "--ram-mib".into(),
        ram_mib.to_string().into(),
        "--out".into(),
        out.into(),
        "--live".into(),
    ]
}

/// How a `follow` process ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FollowExit {
    /// Its exit code, when it exited normally.
    pub code: Option<i32>,
    /// It ignored SIGINT and was killed.
    pub killed: bool,
}

/// What a capture directory held once `follow` had stopped: whether it is whole and how many
/// records it lost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureFiles {
    /// The `INCOMPLETE` marker is still there: `follow` failed or was killed.
    pub incomplete: bool,
    /// `stats.end` was written, which `follow` does only when it reaches its end.
    pub stats_end: bool,
    /// Records lost before the capture's first poll, from `stats.start`, summed over CPUs.
    #[serde(default)]
    pub lost_before: u64,
    /// Records lost while the capture ran, `stats.end` minus `stats.start`, summed over CPUs.
    #[serde(default)]
    pub lost_during: u64,
}

impl CaptureFiles {
    /// Looks at the capture directory `dir` (a missing directory has neither file).
    pub fn read(dir: &Path) -> Self {
        let losses = ferric_trace_cli::counts::losses(std::slice::from_ref(&dir.to_path_buf()));
        let (lost_before, lost_during) = losses
            .values()
            .fold((0u64, 0u64), |(before, during), &(b, d)| {
                (before.saturating_add(b), during.saturating_add(d))
            });
        Self {
            incomplete: dir.join(capture::INCOMPLETE).exists(),
            stats_end: dir.join(capture::STATS_END).is_file(),
            lost_before,
            lost_during,
        }
    }

    /// Records lost by the capture, before and during it.
    pub fn lost(self) -> u64 {
        self.lost_before.saturating_add(self.lost_during)
    }

    /// Whether the capture is whole: no `INCOMPLETE` marker, and a `stats.end`.
    pub fn complete(self) -> bool {
        !self.incomplete && self.stats_end
    }
}

/// A running `ferric-trace follow`.
#[derive(Debug)]
pub struct Follow {
    child: Child,
    /// The capture directory it writes.
    pub out: PathBuf,
}

impl Follow {
    /// Starts `binary follow ...`, appending its output to `log`.
    ///
    /// The child runs with the default SIGINT disposition even when the harness inherited
    /// SIGINT ignored, so `follow` can install its flush-and-exit handler.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] when the log cannot be opened and [`Error::Spawn`] when the program
    /// cannot start.
    pub fn spawn(
        binary: &Path,
        ram: &Path,
        rings: HostRings,
        ram_mib: u64,
        out: &Path,
        log: &Path,
    ) -> Result<Self, Error> {
        let open = || {
            File::options()
                .create(true)
                .append(true)
                .open(log)
                .map_err(|source| Error::Io {
                    path: log.to_path_buf(),
                    source,
                })
        };
        let mut command = Command::new(binary);
        command
            .args(follow_args(ram, rings, ram_mib, out))
            .stdin(Stdio::null())
            .stdout(open()?)
            .stderr(open()?);
        // The harness can be started with SIGINT ignored (a shell background job, a
        // detached gate), and children inherit an ignored disposition. A shell follow
        // then cannot trap SIGINT, so `stop()` never gets its flush. Restore the default
        // before exec so the follow's own handler sees the signal.
        //
        // SAFETY: `pre_exec` runs between fork and exec, where only async-signal-safe
        // calls are allowed; `signal` is async-signal-safe and touches no shared state.
        unsafe {
            command.pre_exec(|| {
                // SAFETY: `SIGINT` with `SIG_DFL` is a valid disposition and the return value
                // only reports the previous handler or `SIG_ERR`.
                if libc::signal(libc::SIGINT, libc::SIG_DFL) == libc::SIG_ERR {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().map_err(|source| Error::Spawn {
            program: binary.to_path_buf(),
            source,
        })?;
        Ok(Self {
            child,
            out: out.to_path_buf(),
        })
    }

    /// Whether it is still running.
    pub fn running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Sends SIGINT so it flushes and exits; kills it if it has not exited after `grace`.
    pub fn stop(mut self, grace: Duration) -> FollowExit {
        if let Ok(Some(status)) = self.child.try_wait() {
            return FollowExit {
                code: status.code(),
                killed: false,
            };
        }
        // It may exit between the check and the signal; then there is nothing to stop.
        kill_process(Pid::from_child(&self.child), Signal::INT).ok();
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                return FollowExit {
                    code: status.code(),
                    killed: false,
                };
            }
            thread::sleep(Duration::from_millis(20));
        }
        self.child.kill().ok();
        let code = self.child.wait().ok().and_then(|s| s.code());
        FollowExit { code, killed: true }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn arguments() {
        let rings = HostRings {
            phys: 0x7a00_0000,
            cpus: 4,
            kib: 4096,
        };
        let args = follow_args(
            Path::new("/dev/shm/ferric-harness-x"),
            rings,
            2048,
            Path::new("/r/trace"),
        );
        let args: Vec<_> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "follow",
                "--guest-ram",
                "/dev/shm/ferric-harness-x",
                "--phys",
                "0x7a000000",
                "--ram-mib",
                "2048",
                "--out",
                "/r/trace",
                "--live"
            ]
        );
    }

    #[test]
    fn capture_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("trace");
        assert_eq!(CaptureFiles::read(&dir), CaptureFiles::default());
        fs::create_dir(&dir).expect("mkdir");
        fs::write(dir.join("INCOMPLETE"), "").expect("write");
        let partial = CaptureFiles::read(&dir);
        assert!(partial.incomplete && !partial.stats_end && !partial.complete());
        fs::write(dir.join("stats.end"), "").expect("write");
        fs::remove_file(dir.join("INCOMPLETE")).expect("remove");
        let whole = CaptureFiles::read(&dir);
        assert!(whole.complete());
        assert_eq!(whole.lost(), 0);
    }

    #[test]
    fn capture_files_read_losses_from_stats_snapshots() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("trace");
        fs::create_dir(&dir).expect("mkdir");
        fs::write(
            dir.join("stats.start"),
            "cpu 0 pending 0 lost 5\ncpu 1 pending 0 lost 1\n",
        )
        .expect("write");
        fs::write(
            dir.join("stats.end"),
            "cpu 0 pending 0 lost 7\ncpu 1 pending 0 lost 1\n",
        )
        .expect("write");
        let files = CaptureFiles::read(&dir);
        assert_eq!((files.lost_before, files.lost_during), (6, 2));
        assert_eq!(files.lost(), 8);
    }

    #[test]
    fn discovery() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing = tmp.path().join("nope");
        assert!(matches!(
            find_ferric_trace(Some(&missing), None),
            Err(Error::FerricTraceNotFound { .. })
        ));
        let release = tmp.path().join("target/release");
        fs::create_dir_all(&release).expect("mkdir");
        let binary = release.join("ferric-trace");
        fs::write(&binary, "").expect("write");
        // PATH may hold a real ferric-trace; the checkout's is found when it does not.
        let found = find_ferric_trace(None, Some(tmp.path())).expect("found");
        assert!(found.ends_with("ferric-trace"));
        assert_eq!(
            find_ferric_trace(Some(&binary), None).expect("explicit"),
            binary
        );
    }

    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        // Write the script from a child process, not this one. If the test process opens the
        // script for writing, another test thread can fork while that descriptor is still
        // open; the forked child inherits it until its own exec, so exec of the script fails
        // with ETXTBSY. Writing and closing it in a child leaves no such descriptor here.
        let mut writer = Command::new("sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
            .arg(&path)
            .stdin(Stdio::piped())
            .spawn()
            .expect("spawn script writer");
        {
            let mut stdin = writer.stdin.take().expect("stdin");
            stdin
                .write_all(format!("#!/bin/sh\n{body}\n").as_bytes())
                .expect("write script");
        }
        let status = writer.wait().expect("wait script writer");
        assert!(status.success(), "write {}: {status}", path.display());
        path
    }

    /// Waits until the child creates `path`, so a test synchronizes on the child reaching a
    /// state instead of on a fixed delay.
    fn wait_for_path(path: &Path) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !path.exists() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {}",
                path.display()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Spawns `Follow` for a freshly written script, retrying `ETXTBSY`. Another test thread
    /// may fork while the script is briefly open for writing, holding it busy until that
    /// child execs.
    fn spawn_follow(binary: &Path, tmp: &Path, rings: HostRings, log: &Path) -> Follow {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match Follow::spawn(binary, Path::new("/ram"), rings, 64, tmp, log) {
                Ok(follow) => return follow,
                Err(Error::Spawn { source, .. })
                    if source.kind() == std::io::ErrorKind::ExecutableFileBusy
                        && Instant::now() < deadline => {}
                Err(err) => panic!("spawn: {err:?}"),
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Ignores SIGINT for the test process until dropped, the way a shell background job or
    /// a detached gate starts the harness. Restores the previous disposition on drop so a
    /// failing assertion does not leave SIGINT ignored for the other tests.
    struct IgnoreSigint(libc::sighandler_t);

    impl IgnoreSigint {
        fn install() -> Self {
            // SAFETY: changing SIGINT's disposition is process-wide and allowed here; the
            // guard restores the previous handler as soon as it drops.
            let previous = unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };
            assert_ne!(previous, libc::SIG_ERR, "ignore SIGINT");
            Self(previous)
        }
    }

    impl Drop for IgnoreSigint {
        fn drop(&mut self) {
            // SAFETY: restores the disposition `install` saved when it replaced SIGINT.
            unsafe {
                libc::signal(libc::SIGINT, self.0);
            }
        }
    }

    #[test]
    fn follow_support() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let new = script(tmp.path(), "new", "[ \"$1 $2\" = 'follow --help' ]");
        check_follow(&new).expect("follow is supported");
        // A ferric-trace from before the trace-host work rejects the subcommand (clap: 2).
        let old = script(
            tmp.path(),
            "old",
            "echo \"unrecognized subcommand '$1'\" >&2; exit 2",
        );
        assert!(matches!(
            check_follow(&old),
            Err(Error::FollowUnsupported { code: Some(2), .. })
        ));
        assert!(matches!(
            check_follow(&tmp.path().join("absent")),
            Err(Error::Spawn { .. })
        ));
    }

    #[test]
    fn stop_kills_a_running_follow_that_ignores_sigint() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let rings = HostRings {
            phys: 0x1000,
            cpus: 1,
            kib: 4,
        };
        let log = tmp.path().join("follow.log");
        let ready = tmp.path().join("ready");
        // Ignore SIGINT, mark readiness, then stay alive until killed. The marker gates
        // stop(), so it always signals a child that is still running.
        let stubborn = script(
            tmp.path(),
            "stubborn",
            &format!(
                "echo \"$@\"; trap '' INT; : > '{}'; while :; do sleep 0.05; done",
                ready.display()
            ),
        );
        let mut follow = spawn_follow(&stubborn, tmp.path(), rings, &log);
        wait_for_path(&ready);
        assert!(follow.running());
        let exit = follow.stop(Duration::from_millis(200));
        assert_eq!(
            exit,
            FollowExit {
                code: None,
                killed: true
            }
        );
        let text = fs::read_to_string(&log).expect("log");
        assert!(text.contains("follow --guest-ram /ram --phys 0x1000"));
    }

    #[test]
    fn stop_reports_a_follow_that_already_exited() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let rings = HostRings {
            phys: 0x1000,
            cpus: 1,
            kib: 4,
        };
        let log = tmp.path().join("follow.log");
        let ready = tmp.path().join("ready");
        // Echo its arguments, mark readiness, then exit cleanly without waiting for a signal.
        let natural = script(
            tmp.path(),
            "natural",
            &format!("echo \"$@\"; : > '{}'; exit 0", ready.display()),
        );
        let mut follow = spawn_follow(&natural, tmp.path(), rings, &log);
        wait_for_path(&ready);
        let deadline = Instant::now() + Duration::from_secs(5);
        while follow.running() {
            assert!(Instant::now() < deadline, "follow did not exit");
            thread::sleep(Duration::from_millis(5));
        }
        let exit = follow.stop(Duration::from_secs(5));
        assert_eq!(
            exit,
            FollowExit {
                code: Some(0),
                killed: false
            }
        );
        let text = fs::read_to_string(&log).expect("log");
        assert!(text.contains("follow --guest-ram /ram --phys 0x1000"));
    }

    #[test]
    fn stop_flushes_a_follow_that_traps_sigint_after_inheriting_it_ignored() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let rings = HostRings {
            phys: 0x1000,
            cpus: 1,
            kib: 4,
        };
        let log = tmp.path().join("follow.log");
        let ready = tmp.path().join("ready");
        // Traps SIGINT like `ferric-trace follow`: writes stats.end, clears INCOMPLETE and
        // exits 0. The marker gates stop(), and the shell only runs the trap after its
        // foreground `sleep` returns, so stop() has to wait out the grace period.
        let polite = script(
            tmp.path(),
            "polite",
            &format!(
                "out=$9; mkdir -p \"$out\"; : > \"$out/INCOMPLETE\"; \
                 trap 'echo flushed; : > \"$out/stats.end\"; rm -f \"$out/INCOMPLETE\"; exit 0' INT; \
                 : > '{}'; while :; do sleep 0.05; done",
                ready.display()
            ),
        );
        // Spawn while SIGINT is ignored so the child inherits the ignored disposition; the
        // shell cannot trap it unless Follow::spawn restores the default before exec.
        let follow = {
            let _ignored = IgnoreSigint::install();
            spawn_follow(&polite, tmp.path(), rings, &log)
        };
        wait_for_path(&ready);
        let exit = follow.stop(Duration::from_secs(5));
        assert_eq!(
            exit,
            FollowExit {
                code: Some(0),
                killed: false
            }
        );
        let files = CaptureFiles::read(tmp.path());
        assert!(files.complete(), "capture not whole: {files:?}");
    }
}
