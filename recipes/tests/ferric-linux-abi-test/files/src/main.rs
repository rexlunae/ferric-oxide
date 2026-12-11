use std::fs::File;
use std::process::{Command, ExitCode, Stdio};

const GUEST_PATH: &str = "/usr/lib/ferric-linux-abi-guest";
const PARITY_PATH: &str = "/usr/lib/ferric-linux-abi-parity";
const RELIBC_STATIC_PATH: &str = "/usr/lib/ferric-linux-relibc-static";
const RELIBC_DYN_PATH: &str = "/usr/lib/ferric-linux-relibc-dyn";
const ENOEXEC: i32 = 8;

fn main() -> ExitCode {
    if !std::path::Path::new(GUEST_PATH).exists() {
        println!("FERRIC_TEST_SKIP linux-abi: {GUEST_PATH} not installed");
        return ExitCode::SUCCESS;
    }

    let mut cmd = Command::new(GUEST_PATH);
    cmd.arg("hello-arg").env("FERRIC_LINUX_ENV", "ok");
    if let Ok(zero) = File::open("/dev/zero") {
        cmd.stdin(Stdio::from(zero))
            .env("FERRIC_LINUX_ZERO_STDIN", "1");
    }

    let output = match cmd.output() {
        Ok(out) => out,
        Err(err) if err.raw_os_error() == Some(ENOEXEC) => {
            println!("FERRIC_TEST_SKIP linux-abi: kernel.linux_abi disabled");
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            eprintln!("FERRIC_TEST_FAIL linux-abi: failed to spawn {GUEST_PATH}: {err}");
            return ExitCode::FAILURE;
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let code = output.status.code();

    if code != Some(42) {
        eprintln!(
            "FERRIC_TEST_FAIL linux-abi: expected exit code 42, got {code:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        return ExitCode::FAILURE;
    }

    for expected in [
        "FERRIC_LINUX_ARGV=hello-arg\n",
        "FERRIC_LINUX_ENV=ok\n",
        "FERRIC_LINUX_GUEST_OK\n",
    ] {
        if !stdout.contains(expected) {
            eprintln!(
                "FERRIC_TEST_FAIL linux-abi: missing {expected:?} in stdout:\n{stdout}\nstderr:\n{stderr}"
            );
            return ExitCode::FAILURE;
        }
    }

    if std::path::Path::new(PARITY_PATH).exists() {
        let p_out = match Command::new(PARITY_PATH).output() {
            Ok(out) => out,
            Err(err) => {
                eprintln!("FERRIC_TEST_FAIL linux-abi: failed to spawn {PARITY_PATH}: {err}");
                return ExitCode::FAILURE;
            }
        };
        let p_stdout = String::from_utf8_lossy(&p_out.stdout);
        let p_stderr = String::from_utf8_lossy(&p_out.stderr);
        if p_out.status.code() != Some(0) || !p_stdout.contains("FERRIC_LINUX_PARITY_OK\n") {
            eprintln!(
                "FERRIC_TEST_FAIL linux-abi: parity probe failed (code={:?})\nstdout:\n{p_stdout}\nstderr:\n{p_stderr}",
                p_out.status.code()
            );
            return ExitCode::FAILURE;
        }
    }

    for (label, path) in [
        ("relibc-static", RELIBC_STATIC_PATH),
        ("relibc-dyn", RELIBC_DYN_PATH),
    ] {
        if std::path::Path::new(path).exists() {
            let r_out = match Command::new(path).output() {
                Ok(out) => out,
                Err(err) => {
                    eprintln!("FERRIC_TEST_FAIL linux-abi: failed to spawn {label} ({path}): {err}");
                    return ExitCode::FAILURE;
                }
            };
            let r_stdout = String::from_utf8_lossy(&r_out.stdout);
            let r_stderr = String::from_utf8_lossy(&r_out.stderr);
            if r_out.status.code() != Some(0) || !r_stdout.contains("FERRIC_LINUX_RELIBC_OK ") {
                eprintln!(
                    "FERRIC_TEST_FAIL linux-abi: {label} failed (code={:?})\nstdout:\n{r_stdout}\nstderr:\n{r_stderr}",
                    r_out.status.code()
                );
                return ExitCode::FAILURE;
            }
        }
    }

    println!("FERRIC_TEST_PASS linux-abi");
    ExitCode::SUCCESS
}
