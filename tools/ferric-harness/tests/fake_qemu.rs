//! End-to-end tests against a fake QEMU.
//!
//! The test binary doubles as the fake: the harness is pointed at this executable with
//! wrapper arguments that make libtest run only `fake_qemu_process`, and the QEMU command
//! line follows `--`. The fake serves QMP and serial sockets where the real QEMU would,
//! plays a scripted console (`-fake-script <json>`), renders screenshots of scripted text,
//! logs the input events it receives, and powers off or quits like QEMU.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ferric_harness::bootenv::BootEnvVia;
use ferric_harness::control::{self, Request};
use ferric_harness::error::ErrorKind;
use ferric_harness::input::{Button, ButtonAction, PointerAction};
use ferric_harness::machine::{Display, LaunchConfig, Mode, OnCrash};
use ferric_harness::markers::Marker;
use ferric_harness::report::{Report, ScenarioReport};
use ferric_harness::scenario::{self, Scenario};
use ferric_harness::serial::{Eol, Secrecy};
use ferric_harness::session::{Finish, Session, Since};
use ferric_harness::verdict::{CheckStatus, Outcome, StopReason};
use serde_json::{Value, json};

/// The fake QEMU's entry point; a no-op in a normal test run.
#[test]
fn fake_qemu_process() {
    let args: Vec<String> = std::env::args().collect();
    let Some(split) = args.iter().position(|a| a == "--") else {
        return;
    };
    let qemu_args = &args[split + 1..];
    if !qemu_args.iter().any(|a| a == "-qmp") {
        return;
    }
    fake::run(qemu_args);
}

mod fake {
    use super::*;

    fn value_after<'a>(args: &'a [String], flag: &str) -> Vec<&'a str> {
        args.windows(2)
            .filter(|w| w[0] == flag)
            .map(|w| w[1].as_str())
            .collect()
    }

    fn option(spec: &str, key: &str) -> Option<String> {
        // QEMU doubles commas inside values.
        let spec = spec.replace(",,", "\u{0}");
        spec.split(',')
            .find_map(|part| part.strip_prefix(&format!("{key}=")))
            .map(|v| v.replace('\u{0}', ","))
    }

    struct Shared {
        qmp: Mutex<Option<UnixStream>>,
        serial: Mutex<Option<UnixStream>>,
        keys: Mutex<VecDeque<String>>,
        script: Value,
        started: Mutex<bool>,
        stats_calls: Mutex<u64>,
    }

    impl Shared {
        fn event(&self, name: &str, data: Value) {
            if let Some(qmp) = self.qmp.lock().expect("lock").as_mut() {
                let text = json!({"event": name, "data": data,
                    "timestamp": {"seconds": 0, "microseconds": 0}});
                writeln!(qmp, "{text}").ok();
            }
        }

        fn serial_write(&self, text: &str) {
            if let Some(serial) = self.serial.lock().expect("lock").as_mut() {
                serial.write_all(text.as_bytes()).ok();
            }
        }

        fn shutdown(&self, reason: &str, code: i32) -> ! {
            self.event(
                "SHUTDOWN",
                json!({"guest": reason.starts_with("guest"), "reason": reason}),
            );
            thread::sleep(Duration::from_millis(50));
            std::process::exit(code);
        }

        fn wait_key(&self, key: &str, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                {
                    let mut keys = self.keys.lock().expect("lock");
                    while let Some(k) = keys.pop_front() {
                        if k == key {
                            return true;
                        }
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
            false
        }
    }

    pub fn run(args: &[String]) -> ! {
        let qmp_path = value_after(args, "-qmp")
            .first()
            .and_then(|s| s.strip_prefix("unix:"))
            .and_then(|s| option(&format!("path={s}"), "path"))
            .expect("-qmp unix:");
        let serial_path = value_after(args, "-chardev")
            .iter()
            .find_map(|spec| option(spec, "path"))
            .expect("-chardev path");
        let script_path = value_after(args, "-fake-script")[0].to_owned();
        let script: Value =
            serde_json::from_str(&fs::read_to_string(&script_path).expect("script")).expect("json");
        // Like QEMU, create the shared guest-RAM file.
        for spec in value_after(args, "-object") {
            if let Some(path) = option(spec, "mem-path") {
                File::create(path).expect("mem-path");
            }
        }
        if let Some(log) = script.get("args_log").and_then(Value::as_str) {
            fs::write(log, args.join("\n")).expect("args log");
        }

        let qmp_listener = UnixListener::bind(&qmp_path).expect("bind qmp");
        let serial_listener = UnixListener::bind(&serial_path).expect("bind serial");
        let shared = Arc::new(Shared {
            qmp: Mutex::new(None),
            serial: Mutex::new(None),
            keys: Mutex::new(VecDeque::new()),
            script,
            started: Mutex::new(!args.iter().any(|a| a == "-S")),
            stats_calls: Mutex::new(0),
        });

        {
            let shared = Arc::clone(&shared);
            thread::spawn(move || {
                let (stream, _) = serial_listener.accept().expect("serial accept");
                *shared.serial.lock().expect("lock") = Some(stream.try_clone().expect("clone"));
                serial_input(&shared, stream);
            });
        }
        {
            let shared = Arc::clone(&shared);
            thread::spawn(move || {
                let (stream, _) = qmp_listener.accept().expect("qmp accept");
                *shared.qmp.lock().expect("lock") = Some(stream.try_clone().expect("clone"));
                qmp_loop(&shared, stream);
            });
        }

        while !*shared.started.lock().expect("lock") {
            thread::sleep(Duration::from_millis(5));
        }
        let lines = shared.script["serial"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        for line in lines {
            let delay = line.get("delay_ms").and_then(Value::as_u64).unwrap_or(5);
            thread::sleep(Duration::from_millis(delay));
            let text = line["text"].as_str().unwrap_or("");
            shared.serial_write(text);
            let keys: Vec<&str> = match line.get("wait_key") {
                Some(Value::String(key)) => vec![key.as_str()],
                Some(Value::Array(keys)) => keys.iter().filter_map(Value::as_str).collect(),
                _ => Vec::new(),
            };
            for key in keys {
                assert!(
                    shared.wait_key(key, Duration::from_secs(20)),
                    "no {key} key from the harness"
                );
            }
        }
        if let Some(code) = shared
            .script
            .get("exit_after_serial")
            .and_then(Value::as_i64)
        {
            shared.shutdown("guest-shutdown", i32::try_from(code).expect("code"));
        }
        loop {
            thread::sleep(Duration::from_secs(1));
        }
    }

    fn serial_input(shared: &Shared, mut stream: UnixStream) {
        let rules = shared.script["respond"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mut pending = String::new();
        let mut buf = [0u8; 256];
        loop {
            let n = match stream.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            pending.push_str(&String::from_utf8_lossy(&buf[..n]));
            for rule in &rules {
                let expect = rule["expect"].as_str().unwrap_or("");
                if let Some(at) = pending.find(expect) {
                    pending.drain(..at + expect.len());
                    shared.serial_write(rule["reply"].as_str().unwrap_or(""));
                }
            }
        }
    }

    fn qmp_loop(shared: &Shared, stream: UnixStream) {
        let reply = |value: Value| {
            if let Some(qmp) = shared.qmp.lock().expect("lock").as_mut() {
                writeln!(qmp, "{value}").ok();
            }
        };
        reply(
            json!({"QMP": {"version": {"qemu": {"major": 10, "minor": 2, "micro": 1}, "package": "fake"}, "capabilities": []}}),
        );
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                std::process::exit(0);
            }
            let command: Value = serde_json::from_str(&line).expect("qmp json");
            let id = command.get("id").cloned().unwrap_or(Value::Null);
            let ok = |ret: Value| json!({"return": ret, "id": id});
            let name = command["execute"].as_str().unwrap_or("");
            let arguments = &command["arguments"];
            match name {
                "qmp_capabilities" => reply(json!({"return": {}})),
                "cont" => {
                    reply(ok(json!({})));
                    *shared.started.lock().expect("lock") = true;
                    shared.event("RESUME", json!({}));
                }
                "screendump" => {
                    let lines: Vec<String> = shared.script["screen"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect();
                    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
                    let image = ferric_harness::screen::render_text(
                        &refs,
                        80,
                        25,
                        0xc0c0c0,
                        0,
                        Some((0, 24)),
                    );
                    let path = arguments["filename"].as_str().expect("filename");
                    fs::write(path, image.to_png().expect("png")).expect("write png");
                    reply(ok(json!({})));
                }
                "input-send-event" => {
                    if let Some(log) = shared.script.get("input_log").and_then(Value::as_str) {
                        let mut file = OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(log)
                            .expect("log");
                        for event in arguments["events"].as_array().into_iter().flatten() {
                            writeln!(file, "{event}").expect("write");
                            if event["type"] == "key" && event["data"]["down"] == true {
                                let key = event["data"]["key"]["data"]
                                    .as_str()
                                    .unwrap_or("")
                                    .to_owned();
                                if key == "e" && shared.script.get("editor").is_some() {
                                    shared.serial_write(
                                        "--- Redox Bootloader Environment Editor ---\r\n",
                                    );
                                }
                                shared.keys.lock().expect("lock").push_back(key);
                            }
                        }
                    }
                    reply(ok(json!({})));
                }
                "query-cpus-fast" => reply(ok(json!([
                    {"cpu-index": 0, "thread-id": std::process::id(), "qom-path": "/machine/unattached/device[0]", "target": "x86_64"}
                ]))),
                "query-stats" => {
                    let mut calls = shared.stats_calls.lock().expect("lock");
                    *calls += 1;
                    let n = *calls * 100;
                    if arguments["target"] == "vcpu" {
                        reply(ok(
                            json!([{"provider": "kvm", "qom-path": "/machine/unattached/device[0]",
                            "stats": [{"name": "exits", "value": n}, {"name": "halt_exits", "value": n / 2}]}]),
                        ));
                    } else {
                        reply(ok(
                            json!([{"provider": "kvm", "stats": [{"name": "remote_tlb_flush", "value": n}]}]),
                        ));
                    }
                }
                "system_powerdown" => {
                    reply(ok(json!({})));
                    shared.event("POWERDOWN", json!({}));
                    if shared.script["on_powerdown"] == "exit" {
                        shared.serial_write("ACPI shutdown\r\n");
                        shared.shutdown("guest-shutdown", 0);
                    }
                }
                "quit" => {
                    reply(ok(json!({})));
                    shared.shutdown("host-qmp-quit", 0);
                }
                _ => reply(json!({"error": {"class": "CommandNotFound", "desc": name}, "id": id})),
            }
        }
    }
}

/// A temporary directory with an image, firmware, a run directory and a script.
struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("disk.img"), b"").expect("image");
        fs::write(dir.path().join("OVMF.fd"), b"").expect("firmware");
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn config(&self, name: &str, script: &Value) -> LaunchConfig {
        let script_path = self.path(&format!("{name}.json"));
        fs::write(&script_path, script.to_string()).expect("script");
        let mut config = LaunchConfig::new(self.path("disk.img"), self.path(name));
        config.firmware = Some(self.path("OVMF.fd"));
        config.qemu = std::env::current_exe().expect("test exe");
        config.qemu_wrapper_args = [
            "fake_qemu_process",
            "--exact",
            "--nocapture",
            "--test-threads=1",
            "--",
        ]
        .map(str::to_owned)
        .to_vec();
        config.qemu_args = vec![
            "-fake-script".to_owned(),
            script_path.to_string_lossy().into_owned(),
        ];
        config.stats_interval_s = 0.2;
        config.powerdown_timeout_s = 3.0;
        config.key_delay_ms = 1;
        config
    }
}

/// Stops the guest if a test fails part-way, so no fake QEMU outlives it.
struct Running(Session);

impl Running {
    fn launch(config: LaunchConfig) -> Self {
        Self(Session::launch(config).expect("launch"))
    }
}

impl std::ops::Deref for Running {
    type Target = Session;

    fn deref(&self) -> &Session {
        &self.0
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.0.exited() {
            self.0.interrupt();
            self.0.wait_exit(Some(Duration::from_secs(15)));
        }
    }
}

/// Brings a supervisor started with `up` down if a test fails part-way.
struct Supervised(String);

impl Drop for Supervised {
    fn drop(&mut self) {
        if Path::new(&self.0).join("control.sock").exists() {
            harness(&["down", "--run", &self.0, "--timeout", "0.2"]);
        }
    }
}

fn input_events(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).expect("event"))
        .collect()
}

fn keys_down(events: &[Value]) -> Vec<String> {
    events
        .iter()
        .filter(|e| e["type"] == "key" && e["data"]["down"] == true)
        .map(|e| e["data"]["key"]["data"].as_str().unwrap_or("").to_owned())
        .collect()
}

fn check<'a>(report: &'a Report, name: &str) -> &'a ferric_harness::verdict::Check {
    report
        .verdict
        .checks
        .iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("no {name} check"))
}

fn desktop_script(fixture: &Fixture) -> Value {
    json!({
        "input_log": fixture.path("input.jsonl"),
        "on_powerdown": "exit",
        "screen": ["Ferric Oxide boot log", "redox login: _"],
        "serial": [
            {"text": "\u{1b}[2J\u{1b}[001;001HBdsDxe: loading Boot0002\r\n"},
            {"text": "Redox OS Bootloader 1.0.0 on x86_64/UEFI\r\n"},
            {"text": "Arrow keys and enter select mode\r\n", "wait_key": "ret"},
            {"text": "kernel::arch::x86_shared::start:INFO -- Ferric Oxide starting...\r\n"},
            {"text": "init: switchroot to /scheme/initfs /scheme/initfs/etc\r\n"},
            {"text": "FERRIC_BENCH boot-probe stage=early iops=123 lat_ns=4.5\r\n"},
            {"text": "\u{1b}[1mredox login:\u{1b}[0m "}
        ],
        "respond": [
            {"expect": "root\r", "reply": "root\r\nPassword: "},
            {"expect": "password\r", "reply": "\r\nroot:~# "},
            {"expect": "echo hi\r", "reply": "echo hi\r\nhi\r\nroot:~# "}
        ]
    })
}

#[test]
fn desktop_session_end_to_end() {
    let fixture = Fixture::new();
    let config = fixture.config("desktop", &desktop_script(&fixture));
    let session = Running::launch(config);
    let wait = Duration::from_secs(20);

    session
        .expect("login: $", &Since::Cursor, wait)
        .expect("login prompt");
    session
        .serial_send("root", Eol::Cr, Secrecy::Logged)
        .expect("send");
    session
        .expect("assword: $", &Since::Cursor, wait)
        .expect("password prompt");
    session
        .serial_send("password", Eol::Cr, Secrecy::Secret)
        .expect("send");
    session
        .expect("^root:~# $", &Since::Cursor, wait)
        .expect("shell");
    let mark = session.mark("shell");
    session
        .serial_send("echo hi", Eol::Cr, Secrecy::Logged)
        .expect("send");
    let m = session
        .expect("^hi$", &Since::Mark("shell".into()), wait)
        .expect("output");
    assert!(m.matched.start >= mark.serial_offset);
    assert!(matches!(
        session.expect("Bootloader", &Since::Now, Duration::from_millis(100)),
        Err(ferric_harness::Error::ExpectTimeout { .. })
    ));

    let shot = session.shot(None).expect("shot");
    assert_eq!((shot.width, shot.height), (640, 400));
    assert!(shot.path.starts_with(session.run().shots_dir()));
    let named = session.shot(Some("named.png")).expect("named shot");
    assert_eq!(named.path, session.run().shots_dir().join("named.png"));
    // Nothing a client names makes QEMU write outside <run>/shots/.
    let outside = fixture.path("escape.png");
    for name in [
        "../escape.png",
        "../../escape.png",
        outside.to_str().expect("utf-8"),
        "sub/x.png",
    ] {
        assert!(
            matches!(
                session.shot(Some(name)),
                Err(ferric_harness::Error::ShotName(_))
            ),
            "{name}"
        );
        assert!(
            matches!(
                session.text(Some(name)),
                Err(ferric_harness::Error::ShotName(_))
            ),
            "{name}"
        );
        let reply = control::handle(
            &session,
            Request::Shot {
                name: Some(name.to_owned()),
            },
        );
        assert!(
            matches!(&reply, Err(e) if e.kind() == ErrorKind::BadRequest),
            "{name}: {reply:?}"
        );
    }
    assert!(!outside.exists());
    assert!(!session.run().root().join("escape.png").exists());
    let text = session.text(None).expect("text");
    assert_eq!(text.screen.text(), "Ferric Oxide boot log\nredox login: _");
    session
        .wait_screen("text:redox login", wait)
        .expect("screen predicate");

    session.type_text("Ab").expect("type");
    session.key(&["meta_l-f1".to_owned()]).expect("key");
    session
        .pointer(PointerAction::Abs {
            x: 320,
            y: 200,
            raw: false,
        })
        .expect("pointer");
    session
        .pointer(PointerAction::Button {
            button: Button::Left,
            action: ButtonAction::Click,
        })
        .expect("click");
    let sample = session.stats().expect("sample");
    assert_eq!(sample.vcpus.len(), 1);
    assert!(sample.vcpus[0].kvm.contains_key("exits"));
    let status = session.status();
    assert!(status.running);
    assert!(status.milestones.contains_key("login"));

    let down = session.down(None);
    let verdict = down.verdict.expect("verdict");
    let report = Report::load(session.run().root()).expect("report");
    assert_eq!(report.verdict, verdict);
    assert_eq!(verdict.result, Outcome::Pass, "{verdict:#?}");
    assert_eq!(check(&report, "shutdown").detail, "the guest powered off");
    assert_eq!(check(&report, "mode").status, CheckStatus::Pass);
    for m in [
        "qemu_start",
        "guest_start",
        "bootloader",
        "bootloader_menu",
        "kernel",
        "init",
        "login",
        "shutdown",
    ] {
        assert!(
            report.milestones.contains_key(m),
            "milestone {m}: {:?}",
            report.milestones
        );
    }
    assert!(report.milestones["kernel"] > report.milestones["bootloader_menu"]);
    assert_eq!(report.bench.len(), 1);
    assert_eq!(report.bench[0].record.series(), "boot-probe[stage=early]");
    assert_eq!(report.environment.qemu.version.as_deref(), Some("10.2.1"));
    assert!(report.stats.samples >= 1);
    assert_eq!(report.stats.vcpus.len(), 1);
    assert_eq!(report.marks[0].name, "shell");
    assert!(report.qmp_events.contains_key("SHUTDOWN"));

    let events = input_events(&fixture.path("input.jsonl"));
    let keys = keys_down(&events);
    // The menu was answered with Enter before anything else was typed.
    assert_eq!(keys[0], "ret");
    assert!(keys.windows(4).any(|w| w == ["shift", "a", "b", "meta_l"]));
    let abs: Vec<&Value> = events.iter().filter(|e| e["type"] == "abs").collect();
    assert_eq!(abs[0]["data"]["value"], 16409);
    assert_eq!(abs[1]["data"]["value"], 16424);
    assert_eq!(events.iter().filter(|e| e["type"] == "btn").count(), 2);

    let jsonl = fs::read_to_string(session.run().serial_jsonl()).expect("jsonl");
    assert!(jsonl.contains("\"text\":\"Arrow keys and enter select mode\""));
    // The password reached the guest (it answered with a shell) but no log holds it.
    let input = fs::read_to_string(session.run().serial_input_jsonl()).expect("input log");
    assert!(input.contains("\"<redacted 8 bytes>\\r\""), "{input}");
    assert!(input.contains("\"root\\r\""), "{input}");
    assert!(!input.contains("password"), "{input}");
    assert!(!session.run().qmp_sock().exists());
}

/// A match in text before the cursor (`since` a mark) moves the cursor back to the end of
/// that match, so the next default `expect` finds the text right after it.
#[test]
fn expect_since_a_mark_moves_the_cursor_back() {
    let fixture = Fixture::new();
    let script = json!({
        "serial": [{"text": "ready\r\n"}],
        "respond": [{"expect": "go\r", "reply": "alpha 1\r\nbeta\r\nalpha 2\r\nend\r\n"}],
        "on_powerdown": "exit"
    });
    let mut config = fixture.config("rewind", &script);
    config.display = Display::None;
    let session = Running::launch(config);
    let wait = Duration::from_secs(20);
    session.expect("ready", &Since::Start, wait).expect("ready");
    session.mark("before");
    session
        .serial_send("go", Eol::Cr, Secrecy::Logged)
        .expect("send");
    let end = session.expect("^end$", &Since::Cursor, wait).expect("end");
    let first = session
        .expect(r"^alpha \d$", &Since::Mark("before".into()), wait)
        .expect("rewound match");
    assert_eq!(first.matched.text, "alpha 1");
    assert!(first.matched.end < end.matched.end);
    assert_eq!(session.status().expect_cursor, first.matched.end);
    let next = session
        .expect(r"^\w+", &Since::Cursor, Duration::from_secs(2))
        .expect("the text right after the rewound match");
    assert_eq!(next.matched.text, "beta");
    let again = session
        .expect(r"^alpha \d$", &Since::Cursor, Duration::from_secs(2))
        .expect("the next alpha");
    assert_eq!(again.matched.text, "alpha 2");
    session.down(None);
}

/// An idle control client is answered with a timeout and dropped, extra connections are
/// refused while the limit is reached, and the server keeps serving, long requests included.
#[test]
fn control_drops_idle_clients_and_bounds_connections() {
    let fixture = Fixture::new();
    let script = json!({"serial": [{"text": "ready\r\n"}], "on_powerdown": "exit"});
    let mut config = fixture.config("control-limits", &script);
    config.display = Display::None;
    let session = Running::launch(config);
    let run_dir = session.run().root().to_path_buf();
    let sock = session.run().control_sock();
    let limits = control::ServeLimits {
        request_timeout: Duration::from_millis(300),
        max_connections: 2,
    };
    let server = {
        let session = session.0.clone();
        let sock = sock.clone();
        thread::spawn(move || control::serve_with(&session, &sock, limits))
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while control::request(&run_dir, &Request::Status).is_err() {
        assert!(
            Instant::now() < deadline,
            "the control socket never answered"
        );
        thread::sleep(Duration::from_millis(20));
    }

    // A served connection counts until its thread ends, just after the reply.
    let settle = || thread::sleep(Duration::from_millis(100));
    settle();
    // Two idle clients fill the limit; a third connection is turned away at once.
    let connected = Instant::now();
    let idle: Vec<UnixStream> = (0..2)
        .map(|_| UnixStream::connect(&sock).expect("connect"))
        .collect();
    settle();
    match control::request(&run_dir, &Request::Status) {
        Err(ferric_harness::Error::Remote { message, .. }) => {
            assert!(message.contains("already serving 2"), "{message}");
        }
        other => panic!("expected a busy reply, got {other:?}"),
    }

    // Each idle client is answered with the timeout and dropped.
    for client in idle {
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let mut text = String::new();
        BufReader::new(client)
            .read_to_string(&mut text)
            .expect("the server closes the connection");
        let reply: Value = serde_json::from_str(text.trim()).expect("a reply");
        assert_eq!(reply["err"]["kind"], "bad-request", "{reply}");
        assert!(
            reply["err"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("no complete request within 0.3s")),
            "{reply}"
        );
    }
    let waited = connected.elapsed();
    assert!(
        waited >= Duration::from_millis(300) && waited < Duration::from_secs(5),
        "{waited:?}"
    );

    // The server still serves, and the limit is on reading the request, not on running it.
    settle();
    assert!(matches!(
        control::request(&run_dir, &Request::Status),
        Ok(control::Output::Status(_))
    ));
    let started = Instant::now();
    let expect = control::request(
        &run_dir,
        &Request::Expect {
            pattern: "never printed".into(),
            timeout_s: 1.0,
            since: Since::Start,
        },
    );
    assert!(
        matches!(&expect, Err(e) if e.kind() == ErrorKind::Timeout),
        "{expect:?}"
    );
    assert!(started.elapsed() >= Duration::from_secs(1));

    session.down(None);
    server.join().expect("server thread").expect("serve");
    assert!(!sock.exists());
}

#[test]
fn smoke_run_powers_off_by_itself() {
    let fixture = Fixture::new();
    let script = json!({
        "serial": [
            {"text": "kernel::arch::x86_shared::start:INFO -- Ferric Oxide starting...\r\n"},
            {"text": "FERRIC_SMOKE_BEGIN\r\n"},
            {"text": "FERRIC_TEST_PASS dd-pipe\r\n"},
            {"text": "FERRIC_TEST_SKIP nvme-grant: no grants\r\n"},
            {"text": "FERRIC_SMOKE_OK\r\n", "delay_ms": 50}
        ],
        "exit_after_serial": 0
    });
    let mut config = fixture.config("smoke", &script);
    config.display = Display::None;
    config.smoke = true;
    config.timeout_s = Some(30.0);
    let session = Running::launch(config);
    let report = session
        .wait_report(Some(Duration::from_secs(30)))
        .expect("report");
    assert_eq!(
        report.verdict.result,
        Outcome::Pass,
        "{:#?}",
        report.verdict
    );
    assert_eq!(report.ending.stop, StopReason::GuestExit);
    assert_eq!(check(&report, "smoke").detail, "FERRIC_SMOKE_OK");
    assert_eq!(
        check(&report, "tests").detail,
        "1 passed, 1 skipped, 0 failed"
    );
    assert!(report.milestones.contains_key("smoke_ok"));
    assert!(report.milestones.contains_key("shutdown"));
    let names: Vec<String> = report
        .markers
        .iter()
        .filter_map(|m| match &m.marker {
            Marker::Test(t) => Some(t.name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(names, ["dd-pipe", "nvme-grant"]);
    let args = fs::read_to_string(session.run().qemu_args()).expect("args");
    assert!(args.contains("\n-vga\nnone\n"));
    assert!(args.contains("nvme,drive=drv0,serial=NVME_SERIAL,addr=4.0"));
}

#[test]
fn crash_and_timeout_stop_the_run() {
    let fixture = Fixture::new();
    let crash = json!({
        "serial": [
            {"text": "kernel::arch::x86_shared::start:INFO -- Ferric Oxide starting...\r\n"},
            {"text": "KERNEL PANIC: panicked at src/memory/mod.rs:1540:34:\r\n"}
        ]
    });
    let mut config = fixture.config("crash", &crash);
    config.display = Display::None;
    config.on_crash = OnCrash::Stop;
    let started = Instant::now();
    let report = Running::launch(config)
        .wait_report(Some(Duration::from_secs(30)))
        .expect("report");
    assert!(
        started.elapsed() >= Duration::from_secs(2),
        "the backtrace gets its grace"
    );
    assert_eq!(report.ending.stop, StopReason::Crash);
    assert_eq!(report.verdict.result, Outcome::Fail);
    assert_eq!(check(&report, "crash").status, CheckStatus::Fail);
    assert_eq!(
        report.ending.shutdown_reason.as_deref(),
        Some("host-qmp-quit")
    );

    let idle = json!({"serial": [{"text": "kernel::a:INFO -- idle\r\n"}]});
    let mut config = fixture.config("timeout", &idle);
    config.display = Display::None;
    config.timeout_s = Some(1.0);
    let report = Running::launch(config)
        .wait_report(Some(Duration::from_secs(30)))
        .expect("report");
    assert_eq!(report.ending.stop, StopReason::Timeout);
    assert_eq!(check(&report, "stop").detail, "timed out after 1s");
}

#[test]
fn powerdown_ignored_then_quit() {
    let fixture = Fixture::new();
    let script = json!({
        "on_powerdown": "ignore",
        "serial": [{"text": "kernel::a:INFO -- trace: sched.switch on from boot\r\n"}]
    });
    let mut config = fixture.config("ignore", &script);
    config.display = Display::None;
    config.powerdown_timeout_s = 0.5;
    let session = Running::launch(config);
    // Let the console line arrive before stopping.
    session
        .expect("idle|trace:", &Since::Start, Duration::from_secs(20))
        .expect("line");
    let down = session.down(None);
    let report = Report::load(session.run().root()).expect("report");
    assert_eq!(down.verdict.as_ref().map(|v| v.result), Some(Outcome::Fail));
    // A normal-mode run fails on a kernel trace: line.
    assert_eq!(check(&report, "mode").status, CheckStatus::Fail);
    assert_eq!(check(&report, "shutdown").status, CheckStatus::Warn);
    assert_eq!(report.ending.powerdown_wait_s, Some(0.5));
}

/// Writes an executable shell script standing in for `ferric-trace`.
fn fake_ferric_trace(fixture: &Fixture, name: &str, body: &str) -> PathBuf {
    let path = fixture.path(name);
    fs::write(&path, format!("#!/bin/sh\necho \"$@\"\n{body}\n")).expect("script");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
    path
}

/// A `ferric-trace follow` that writes its capture directory (`--out`, the 9th argument)
/// as the real one does: `INCOMPLETE` until SIGINT, then `stats.end`.
const WHOLE_FOLLOW: &str = "out=$9\nmkdir -p \"$out\"\n: > \"$out/INCOMPLETE\"\n\
    trap 'echo flushed; : > \"$out/stats.end\"; rm -f \"$out/INCOMPLETE\"; exit 0' INT TERM\n\
    while :; do sleep 0.05; done";

const TRACE_KERNEL: &str = "kernel::trace::imp:INFO -- trace: trace-mode kernel\r\n";
const HOST_RINGS: &str =
    "kernel::trace::imp:INFO -- trace: host rings at phys 0x7a000000, 4 CPUs x 4096 KiB\r\n";

/// Writes a capture directory holding two `sched.switch` and three `sched.wake_run` records
/// (waits 10, 20 and 30 ns under a KVM clock), for a fake `follow` to copy.
fn scheduler_capture_fixture(fixture: &Fixture) -> PathBuf {
    use ferric_trace::Event;
    use ferric_trace::kernel::{SCHED_SWITCH, SCHED_WAKE_RUN};
    use ferric_trace::record::{MAX_RECORD_WORDS, encode};
    let dir = fixture.path("sched-capture");
    fs::create_dir_all(&dir).expect("mkdir");
    fs::write(dir.join("clock"), "clock kvmclock period_fs 1000000\n").expect("clock");
    let records: &[(&Event, u64, &[u64])] = &[
        (&SCHED_SWITCH, 10, &[1, 2, 3, 4]),
        (&SCHED_WAKE_RUN, 20, &[2, 4, 10]),
        (&SCHED_SWITCH, 30, &[2, 1, 4, 3]),
        (&SCHED_WAKE_RUN, 40, &[3, 5, 20]),
        (&SCHED_WAKE_RUN, 50, &[4, 6, 30]),
    ];
    let mut bytes = Vec::new();
    for (event, timestamp, args) in records {
        let mut words = [0u64; MAX_RECORD_WORDS];
        let n = encode(&mut words, event.id(), *timestamp, args).expect("record fits");
        bytes.extend(words[..n].iter().flat_map(|w| w.to_le_bytes()));
    }
    fs::write(dir.join("cpu0"), bytes).expect("cpu0");
    dir
}

/// A trace-mode run of `script` with `follow` as its `ferric-trace`, brought down once
/// `until` is on the console; returns its report.
fn trace_run(
    fixture: &Fixture,
    name: &str,
    follow: PathBuf,
    script: &Value,
    until: &str,
) -> Report {
    let mut config = fixture.config(name, script);
    config.display = Display::None;
    config.mode = Mode::Trace;
    config.ferric_trace = Some(follow);
    let session = Running::launch(config);
    session
        .expect(until, &Since::Start, Duration::from_secs(20))
        .expect("console line");
    session.down(Some(Duration::from_millis(300)));
    Report::load(session.run().root()).expect("report")
}

#[test]
fn trace_mode_starts_follow_and_cleans_up() {
    let fixture = Fixture::new();
    let follow = fake_ferric_trace(&fixture, "ferric-trace", WHOLE_FOLLOW);
    let script = json!({
        "args_log": fixture.path("args.txt"),
        "serial": [{"text": TRACE_KERNEL}, {"text": HOST_RINGS}]
    });
    let name = format!("trace-{}", std::process::id());
    let mut config = fixture.config(&name, &script);
    config.display = Display::None;
    config.mode = Mode::Trace;
    config.ferric_trace = Some(follow);
    config.trace_ring_kib = 1024;
    config.boot_env = vec![("FERRIC_TRACE".into(), "sched.switch".into())];
    let shm = config.shm_path().expect("shm");
    let session = Running::launch(config);
    let log = session.run().trace_follow_log();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !fs::read_to_string(&log)
        .unwrap_or_default()
        .contains("follow")
    {
        assert!(Instant::now() < deadline, "follow never started");
        thread::sleep(Duration::from_millis(20));
    }
    assert!(shm.exists());
    assert!(matches!(
        session.trace_start(),
        Err(ferric_harness::Error::TraceRunning)
    ));
    let stopped = session.trace_stop().expect("stop");
    assert_eq!(stopped.exit.as_ref().map(|e| e.code), Some(Some(0)));
    let restarted = session.trace_start().expect("restart");
    assert!(restarted.dir.ends_with("trace.2"));
    session.down(Some(Duration::from_millis(300)));
    let report = Report::load(session.run().root()).expect("report");
    assert_eq!(check(&report, "mode").status, CheckStatus::Pass);
    assert_eq!(
        check(&report, "trace").detail,
        "host rings at 0x7a000000, 4 CPUs x 4096 KiB; 2 complete capture(s)"
    );
    assert_eq!(
        report.verdict.result,
        Outcome::Pass,
        "{:#?}",
        report.verdict
    );
    let trace = report.trace.expect("trace info");
    assert_eq!(trace.host_rings.map(|r| r.phys), Some(0x7a00_0000));
    assert_eq!(trace.captures.len(), 2);
    assert!(
        trace
            .captures
            .iter()
            .all(|c| c.exit.as_ref().is_some_and(|e| e.code == Some(0))
                && c.files.is_some_and(|f| f.complete()))
    );
    assert!(!shm.exists(), "the RAM file is removed");
    let follow_log = fs::read_to_string(&log).expect("log");
    assert!(follow_log.contains(&format!(
        "follow --guest-ram {} --phys 0x7a000000 --ram-mib 2048 --out {}",
        shm.display(),
        session.run().trace_dir(1).display()
    )));
    assert!(follow_log.contains("flushed"));
    let env = fs::read_to_string(session.run().boot_env()).expect("boot env");
    assert_eq!(
        env,
        "FERRIC_KERNEL=trace\nFERRIC_TRACE_HOST=1024\nFERRIC_TRACE=sched.switch\n"
    );
    let args = fs::read_to_string(fixture.path("args.txt")).expect("args");
    assert!(args.contains("name=opt/org.ferric-oxide/boot-env,file="));
    assert!(args.contains(&format!("mem-path={},size=2048M,share=on", shm.display())));
}

#[test]
fn trace_mode_summarizes_scheduler_events() {
    let fixture = Fixture::new();
    let capture = scheduler_capture_fixture(&fixture);
    let follow = fake_ferric_trace(
        &fixture,
        "ferric-trace-scheduler",
        &format!(
            "out=$9\nmkdir -p \"$out\"\n: > \"$out/INCOMPLETE\"\n\
             cp \"{0}/cpu0\" \"$out/cpu0\"\ncp \"{0}/clock\" \"$out/clock\"\n\
             trap 'echo flushed; : > \"$out/stats.end\"; rm -f \"$out/INCOMPLETE\"; exit 0' INT TERM\n\
             while :; do sleep 0.05; done",
            capture.display()
        ),
    );
    let script = json!({
        "serial": [{"text": TRACE_KERNEL}, {"text": HOST_RINGS}]
    });
    let name = format!("trace-scheduler-{}", std::process::id());
    let mut config = fixture.config(&name, &script);
    config.display = Display::None;
    config.mode = Mode::Trace;
    config.ferric_trace = Some(follow);
    let session = Running::launch(config);
    session
        .expect("host rings", &Since::Start, Duration::from_secs(20))
        .expect("rings");
    let dir = session.run().trace_dir(1);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !dir.join("cpu0").exists() {
        assert!(
            Instant::now() < deadline,
            "follow never copied its capture files"
        );
        thread::sleep(Duration::from_millis(20));
    }
    session.down(Some(Duration::from_millis(300)));
    let report = Report::load(session.run().root()).expect("report");
    assert_eq!(
        report.verdict.result,
        Outcome::Pass,
        "{:#?}",
        report.verdict
    );
    let scheduler = report.scheduler.expect("scheduler summary");
    assert_eq!(scheduler.captures, 1);
    assert_eq!(scheduler.context_switches, 2);
    assert_eq!(scheduler.wake_ups, 3);
    let latency = scheduler.wake_latency.expect("wake latency");
    assert_eq!(
        (latency.p50_ns, latency.p90_ns, latency.p99_ns),
        (20, 30, 30)
    );
    let run = session.run().root();
    let run_s = run.to_string_lossy().into_owned();
    let out = harness(&["report", &run_s]);
    assert!(out.status.success());
    let table = String::from_utf8_lossy(&out.stdout);
    assert!(table.contains("scheduler.context_switches"), "{table}");
    assert!(table.contains("scheduler.wake_p50_ns"), "{table}");
    let json = fs::read_to_string(run.join("report.json")).expect("report.json");
    assert!(json.contains("\"scheduler\""));
    assert!(json.contains("\"context_switches\": 2"));
}

/// A capture that lost records fails the trace check and produces no scheduler summary
/// rather than silently undercounted switches and biased wake percentiles.
#[test]
fn trace_mode_refuses_lost_records_in_the_scheduler_summary() {
    let fixture = Fixture::new();
    let capture = scheduler_capture_fixture(&fixture);
    let follow = fake_ferric_trace(
        &fixture,
        "ferric-trace-lossy",
        &format!(
            "out=$9\nmkdir -p \"$out\"\n: > \"$out/INCOMPLETE\"\n\
             cp \"{0}/cpu0\" \"$out/cpu0\"\ncp \"{0}/clock\" \"$out/clock\"\n\
             echo 'cpu 0 pending 0 lost 4' > \"$out/stats.start\"\n\
             echo 'cpu 0 pending 0 lost 9' > \"$out/final-stats\"\n\
             trap 'echo flushed; cp \"$out/final-stats\" \"$out/stats.end\"; rm -f \"$out/INCOMPLETE\"; exit 0' INT TERM\n\
             while :; do sleep 0.05; done",
            capture.display()
        ),
    );
    let script = json!({
        "serial": [{"text": TRACE_KERNEL}, {"text": HOST_RINGS}]
    });
    let name = format!("trace-lossy-{}", std::process::id());
    let mut config = fixture.config(&name, &script);
    config.display = Display::None;
    config.mode = Mode::Trace;
    config.ferric_trace = Some(follow);
    let session = Running::launch(config);
    session
        .expect("host rings", &Since::Start, Duration::from_secs(20))
        .expect("rings");
    let dir = session.run().trace_dir(1);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !(dir.join("cpu0").exists() && dir.join("stats.start").exists()) {
        assert!(
            Instant::now() < deadline,
            "follow never copied its capture files"
        );
        thread::sleep(Duration::from_millis(20));
    }
    session.down(Some(Duration::from_millis(300)));
    let report = Report::load(session.run().root()).expect("report");
    let trace = check(&report, "trace");
    assert_eq!(trace.status, CheckStatus::Fail);
    assert!(
        trace
            .detail
            .contains("9 trace record(s) were lost (4 before the capture, 5 during it)"),
        "{}",
        trace.detail
    );
    assert_eq!(report.verdict.result, Outcome::Fail);
    assert!(
        report.scheduler.is_none(),
        "a lossy capture must not produce scheduler metrics"
    );
    let files = report.trace.expect("trace info").captures[0]
        .files
        .expect("files");
    assert_eq!(
        (files.lost_before, files.lost_during, files.lost()),
        (4, 5, 9)
    );
}

/// A `trace-stop` then `trace-start` whose second capture re-reads the retained records with
/// no losses is refused rather than summarized with double-counted switches and wake-ups.
#[test]
fn trace_mode_refuses_overlapping_retained_captures_in_the_scheduler_summary() {
    let fixture = Fixture::new();
    let capture = scheduler_capture_fixture(&fixture);
    let follow = fake_ferric_trace(
        &fixture,
        "ferric-trace-overlap",
        &format!(
            "out=$9\nmkdir -p \"$out\"\n: > \"$out/INCOMPLETE\"\n\
             cp \"{0}/cpu0\" \"$out/cpu0\"\ncp \"{0}/clock\" \"$out/clock\"\n\
             echo 'cpu 0 pending 0 lost 0' > \"$out/stats.start\"\n\
             trap 'echo flushed; echo \"cpu 0 pending 0 lost 0\" > \"$out/stats.end\"; rm -f \"$out/INCOMPLETE\"; exit 0' INT TERM\n\
             while :; do sleep 0.05; done",
            capture.display()
        ),
    );
    let script = json!({
        "serial": [{"text": TRACE_KERNEL}, {"text": HOST_RINGS}]
    });
    let name = format!("trace-overlap-{}", std::process::id());
    let mut config = fixture.config(&name, &script);
    config.display = Display::None;
    config.mode = Mode::Trace;
    config.ferric_trace = Some(follow);
    let session = Running::launch(config);
    session
        .expect("host rings", &Since::Start, Duration::from_secs(20))
        .expect("rings");
    let first = session.run().trace_dir(1);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !(first.join("cpu0").exists() && first.join("stats.start").exists()) {
        assert!(
            Instant::now() < deadline,
            "first follow never copied its capture files"
        );
        thread::sleep(Duration::from_millis(20));
    }
    session.trace_stop().expect("stop");
    let restarted = session.trace_start().expect("restart");
    assert!(restarted.dir.ends_with("trace.2"));
    let second = session.run().trace_dir(2);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !(second.join("cpu0").exists() && second.join("stats.start").exists()) {
        assert!(
            Instant::now() < deadline,
            "second follow never copied its capture files"
        );
        thread::sleep(Duration::from_millis(20));
    }
    session.down(Some(Duration::from_millis(300)));
    let report = Report::load(session.run().root()).expect("report");
    assert_eq!(
        report.verdict.result,
        Outcome::Pass,
        "{:#?}",
        report.verdict
    );
    assert_eq!(
        check(&report, "trace").detail,
        "host rings at 0x7a000000, 4 CPUs x 4096 KiB; 2 complete capture(s)"
    );
    assert!(
        report.scheduler.is_none(),
        "overlapping retained records must not produce a double-counted summary"
    );
    let json = fs::read_to_string(session.run().root().join("report.json")).expect("report.json");
    assert!(!json.contains("\"scheduler\""));
    let error = ferric_harness::scheduler::summarize(&[first, second])
        .expect_err("restarted trace overlaps the first capture");
    assert!(
        matches!(
            error,
            ferric_harness::scheduler::SchedulerError::Overlap { .. }
        ),
        "{error:?}"
    );
}

/// A trace run passes only with a whole capture: not when the kernel announces no rings
/// (it refused the ring size), not when `follow` fails, and not when it cannot start.
#[test]
fn trace_mode_fails_without_a_whole_capture() {
    let fixture = Fixture::new();
    let whole = fake_ferric_trace(&fixture, "ferric-trace", WHOLE_FOLLOW);
    let no_rings = json!({
        "serial": [{"text": TRACE_KERNEL}, {"text": "kernel::a:INFO -- booted\r\n"}],
        "on_powerdown": "exit"
    });
    let report = trace_run(&fixture, "no-rings", whole, &no_rings, "booted");
    assert_eq!(check(&report, "mode").status, CheckStatus::Pass);
    let trace = check(&report, "trace");
    assert_eq!(trace.status, CheckStatus::Fail);
    assert!(trace.detail.contains("never announced its host rings"));
    assert_eq!(report.verdict.result, Outcome::Fail);

    let rings = json!({
        "serial": [{"text": TRACE_KERNEL}, {"text": HOST_RINGS}],
        "on_powerdown": "exit"
    });
    // `follow` gives up at once and leaves its capture marked INCOMPLETE.
    let broken = fake_ferric_trace(
        &fixture,
        "ferric-trace-broken",
        "mkdir -p \"$9\"\n: > \"$9/INCOMPLETE\"\nexit 3",
    );
    let report = trace_run(&fixture, "broken", broken, &rings, "host rings");
    let trace = check(&report, "trace");
    assert_eq!(trace.status, CheckStatus::Fail);
    assert!(
        trace
            .detail
            .ends_with("trace: follow exited with 3, the capture is marked INCOMPLETE, the capture has no stats.end"),
        "{}",
        trace.detail
    );
    assert_eq!(report.verdict.result, Outcome::Fail);

    // The program is there but cannot run: the start fails, and so does the check.
    let gone = fake_ferric_trace(&fixture, "ferric-trace-gone", WHOLE_FOLLOW);
    let mut config = fixture.config("gone", &rings);
    config.display = Display::None;
    config.mode = Mode::Trace;
    config.ferric_trace = Some(gone.clone());
    fs::set_permissions(&gone, fs::Permissions::from_mode(0o644)).expect("chmod");
    let session = Running::launch(config);
    session
        .expect("host rings", &Since::Start, Duration::from_secs(20))
        .expect("rings");
    session.down(Some(Duration::from_millis(300)));
    let report = Report::load(session.run().root()).expect("report");
    let trace = check(&report, "trace");
    assert_eq!(trace.status, CheckStatus::Fail);
    assert!(
        trace
            .detail
            .starts_with("ferric-trace follow could not start: "),
        "{}",
        trace.detail
    );
    assert_eq!(report.trace.expect("trace info").start_failures.len(), 1);
}

#[test]
fn boot_env_typed_into_the_editor() {
    let fixture = Fixture::new();
    let script = json!({
        "input_log": fixture.path("keys.jsonl"),
        "editor": true,
        "serial": [
            // One Enter ends the typed line, the second boots.
            {"text": "Arrow keys and enter select mode\r\n", "wait_key": ["ret", "ret"]},
            {"text": "kernel::a:INFO -- booted\r\n"}
        ],
        "on_powerdown": "exit"
    });
    let mut config = fixture.config("keys", &script);
    config.boot_env_via = BootEnvVia::Keys;
    config.boot_env = vec![("FOO_1".into(), "a=B".into())];
    let session = Running::launch(config);
    session
        .expect("booted", &Since::Start, Duration::from_secs(20))
        .expect("boot continues after typing");
    session.down(None);
    let keys = keys_down(&input_events(&fixture.path("keys.jsonl")));
    assert_eq!(
        keys,
        [
            "e", "shift", "f", "shift", "o", "shift", "o", "shift", "minus", "1", "equal", "a",
            "equal", "shift", "b", "ret", "ret"
        ]
    );
    assert!(
        !session.run().boot_env().exists(),
        "no fw_cfg file when typing"
    );
}

fn harness(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_ferric-harness"))
        .args(args)
        .output()
        .expect("run ferric-harness")
}

/// Runs the CLI with `input` on its standard input.
fn harness_with_stdin(args: &[&str], input: &str) -> std::process::Output {
    use std::io::Write as _;
    let mut child = Command::new(env!("CARGO_BIN_EXE_ferric-harness"))
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("run ferric-harness");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(input.as_bytes())
        .expect("write stdin");
    child.wait_with_output().expect("wait for ferric-harness")
}

#[test]
fn cli_up_commands_down_report() {
    let fixture = Fixture::new();
    let script_path = fixture.path("cli.json");
    fs::write(&script_path, desktop_script(&fixture).to_string()).expect("script");
    let run = fixture.path("cli-run");
    let run_s = run.to_string_lossy().into_owned();
    let exe = std::env::current_exe().expect("exe");
    let mut up: Vec<String> = vec![
        "up".into(),
        fixture.path("disk.img").to_string_lossy().into_owned(),
        "--run".into(),
        run_s.clone(),
        "--firmware".into(),
        fixture.path("OVMF.fd").to_string_lossy().into_owned(),
        "--qemu".into(),
        exe.to_string_lossy().into_owned(),
        "--stats-interval".into(),
        "0.5".into(),
    ];
    for arg in [
        "fake_qemu_process",
        "--exact",
        "--nocapture",
        "--test-threads=1",
        "--",
    ] {
        up.push("--qemu-wrapper-arg".into());
        up.push(arg.into());
    }
    up.extend([
        "--qemu-arg".into(),
        "-fake-script".into(),
        "--qemu-arg".into(),
        script_path.to_string_lossy().into_owned(),
    ]);
    let refs: Vec<&str> = up.iter().map(String::as_str).collect();
    let out = harness(&refs);
    let _guard = Supervised(run_s.clone());
    assert!(
        out.status.success(),
        "up: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("run: "));
    // The run directory the harness made and the control socket are its user's alone.
    let mode = |path: &Path| fs::metadata(path).expect("exists").permissions().mode() & 0o777;
    assert_eq!(mode(&run), 0o700);
    assert_eq!(mode(&run.join("control.sock")), 0o600);

    let run_args = |cmd: &[&str]| {
        let mut v = cmd.to_vec();
        v.extend(["--run", run_s.as_str()]);
        harness(&v)
    };
    let out = run_args(&["expect", "login: $", "--timeout", "20"]);
    assert!(
        out.status.success(),
        "expect: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("redox login:"));
    let out = run_args(&["serial", "send", "root"]);
    assert!(out.status.success());
    let out = run_args(&["expect", "assword", "--timeout", "20"]);
    assert!(out.status.success());
    // Standard input that ends before a line sends nothing, rather than an empty password.
    let out = harness_with_stdin(&["serial", "send", "--secret", "--run", run_s.as_str()], "");
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("secret"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = harness_with_stdin(
        &["serial", "send", "--secret", "--run", run_s.as_str()],
        "password\n",
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = run_args(&["expect", "root:~# $", "--timeout", "20"]);
    assert!(out.status.success(), "the guest got the secret");
    let input = fs::read_to_string(run.join("serial-input.jsonl")).expect("input log");
    assert!(input.contains("<redacted 8 bytes>"), "{input}");
    assert!(!input.contains("password"), "{input}");
    let out = run_args(&["expect", "never-printed", "--timeout", "0.2"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no match for"));
    let out = run_args(&["text"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("redox login: _"));
    // The client copies a screenshot to wherever its user asks; the supervisor writes it
    // only under <run>/shots/.
    let elsewhere = fixture.path("elsewhere");
    fs::create_dir(&elsewhere).expect("mkdir");
    let vt = elsewhere.join("vt.png");
    let out = run_args(&["shot", "--out", vt.to_str().expect("utf-8")]);
    assert!(
        out.status.success(),
        "shot: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).starts_with(&format!("{} 640x400", vt.display())));
    assert!(vt.is_file());
    let saved = elsewhere.join("text.png");
    let out = run_args(&["text", "--save", saved.to_str().expect("utf-8")]);
    assert!(out.status.success());
    assert!(saved.is_file());
    let in_run = fs::read_dir(run.join("shots")).expect("shots").count();
    assert_eq!(
        in_run, 3,
        "these two and the first text's are kept in the run"
    );
    let out = run_args(&["key", "nonsense-key"]);
    assert_eq!(out.status.code(), Some(2));
    let out = run_args(&["status", "--json"]);
    let status: Value = serde_json::from_slice(&out.stdout).expect("status json");
    assert_eq!(status["running"], true);
    assert_eq!(status["verdict"], Value::Null);
    let out = run_args(&["down"]);
    assert!(
        out.status.success(),
        "down: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("verdict: Pass"));
    // The supervisor removes its socket once the report is written.
    let deadline = Instant::now() + Duration::from_secs(10);
    while run.join("control.sock").exists() {
        assert!(Instant::now() < deadline, "control socket left behind");
        thread::sleep(Duration::from_millis(20));
    }
    let out = run_args(&["status"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("not running"));
    // An ended run's JSON keeps the live shape's shared keys and adds the checks.
    let out = run_args(&["status", "--json"]);
    assert!(out.status.success());
    let ended: Value = serde_json::from_slice(&out.stdout).expect("ended status json");
    for key in ["name", "run_dir"] {
        assert_eq!(ended[key], status[key], "{key}");
    }
    assert_eq!(ended["running"], false);
    assert_eq!(ended["verdict"], "pass");
    assert!(ended["checks"].as_array().is_some_and(|c| !c.is_empty()));
    assert_eq!(ended["report"], json!(run.join("report.json")));
    let out = harness(&["report", &run_s]);
    assert!(out.status.success());
    let table = String::from_utf8_lossy(&out.stdout);
    assert!(table.contains("cli-run"));
    assert!(table.contains("bench.boot-probe[stage=early].iops"));
    let out = harness(&["report", "--a", &run_s, "--b", &run_s, "--json"]);
    let value: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(value["paired"]["pairs"], 1);
}

/// Runs `ferric-harness run --scenario` on the fake QEMU playing `script`, with the
/// scenario `steps`, in the run directory `<fixture>/<name>`.
fn cli_run(fixture: &Fixture, name: &str, script: &Value, steps: &str) -> (Output, PathBuf) {
    let script_path = fixture.path(&format!("{name}.json"));
    fs::write(&script_path, script.to_string()).expect("script");
    let scenario = fixture.path(&format!("{name}.toml"));
    fs::write(&scenario, steps).expect("scenario");
    let run = fixture.path(name);
    let exe = std::env::current_exe().expect("exe");
    let mut args: Vec<String> = vec![
        "run".into(),
        fixture.path("disk.img").to_string_lossy().into_owned(),
        "--scenario".into(),
        scenario.to_string_lossy().into_owned(),
        "--run".into(),
        run.to_string_lossy().into_owned(),
        "--firmware".into(),
        fixture.path("OVMF.fd").to_string_lossy().into_owned(),
        "--qemu".into(),
        exe.to_string_lossy().into_owned(),
    ];
    for arg in [
        "fake_qemu_process",
        "--exact",
        "--nocapture",
        "--test-threads=1",
        "--",
    ] {
        args.push("--qemu-wrapper-arg".into());
        args.push(arg.into());
    }
    args.extend([
        "--qemu-arg".into(),
        "-fake-script".into(),
        "--qemu-arg".into(),
        script_path.to_string_lossy().into_owned(),
    ]);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    (harness(&refs), run)
}

#[test]
fn cli_run_scenario() {
    let fixture = Fixture::new();
    let (out, run) = cli_run(
        &fixture,
        "scen-run",
        &desktop_script(&fixture),
        r#"
[[step]]
expect = "login: $"
timeout = 20
[[step]]
send = "root"
[[step]]
expect = "assword"
[[step]]
send-secret = "password"
[[step]]
expect = "^root:~# $"
[[step]]
mark = "shell"
[[step]]
text = "screen.txt"
contains = "redox login"
[[step]]
shot = "end.png"
[[step]]
key = "ret"
"#,
    );
    assert!(
        out.status.success(),
        "run: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let report = Report::load(&run).expect("report");
    let scenario = report.scenario.clone().expect("scenario");
    assert_eq!(scenario.summary.ran, 9);
    assert!(scenario.steps.iter().all(|s| s.ok));
    assert_eq!(check(&report, "scenario").status, CheckStatus::Pass);
    assert!(
        fs::read_to_string(run.join("screen.txt"))
            .expect("text")
            .contains("redox login")
    );
    assert!(run.join("shots/end.png").exists());
    // The secret got the guest to its shell, and no artifact or output of the run holds it.
    assert_eq!(scenario.steps[3].action, "send <redacted 8 bytes>");
    for (what, text) in [
        ("stdout", String::from_utf8_lossy(&out.stdout).into_owned()),
        ("stderr", String::from_utf8_lossy(&out.stderr).into_owned()),
        (
            "serial-input.jsonl",
            fs::read_to_string(run.join("serial-input.jsonl")).expect("input log"),
        ),
        (
            "report.json",
            fs::read_to_string(run.join("report.json")).expect("report"),
        ),
    ] {
        assert!(!text.contains("password"), "{what}: {text}");
    }

    // A failing step fails the run.
    let (out, run) = cli_run(
        &fixture,
        "bad-run",
        &desktop_script(&fixture),
        "[[step]]\nexpect = \"never\"\ntimeout = 0.3\n",
    );
    assert_eq!(out.status.code(), Some(1));
    let report = Report::load(&run).expect("report");
    assert_eq!(check(&report, "scenario").status, CheckStatus::Fail);
}

/// A guest that powers off by itself and a scenario that is not finished with it.
const CUT_SHORT_GUEST: &str = "kernel::a:INFO -- BOOT\r\n";
const CUT_SHORT_STEPS: &str = "[[step]]\nexpect = \"BOOT\"\n[[step]]\nwait-exit = true\n[[step]]\nexpect = \"READY\"\ntimeout = 20\n";

fn failures(report: &Report) -> Vec<(String, String)> {
    report
        .verdict
        .failures()
        .map(|c| (c.name.clone(), c.detail.clone()))
        .collect()
}

/// The report of a scenario run waits for the scenario: the step the guest's exit broke
/// is in it, and fails the run.
#[test]
fn a_scenario_cut_short_by_the_guest_is_reported() {
    let fixture = Fixture::new();
    let script = json!({"serial": [{"text": CUT_SHORT_GUEST}], "exit_after_serial": 0});
    let mut config = fixture.config("cut-short", &script);
    config.display = Display::None;
    let session = Running(Session::launch_with(config, Finish::AfterScenario).expect("launch"));
    let scenario = Scenario::parse(Path::new("cut.toml"), CUT_SHORT_STEPS).expect("scenario");
    let (steps, summary) = scenario::run(&session, &scenario);
    assert!(session.exited());
    assert!(
        session
            .wait_report(Some(Duration::from_millis(500)))
            .is_none(),
        "no report before the scenario's results"
    );
    session.set_scenario(ScenarioReport {
        path: scenario.path.clone(),
        summary,
        steps,
    });
    let report = session
        .wait_report(Some(Duration::from_secs(20)))
        .expect("report");
    let expected = vec![(
        "scenario".to_owned(),
        "step 3 of 3 failed: the guest has exited".to_owned(),
    )];
    assert_eq!(failures(&report), expected);
    let steps = report.scenario.expect("scenario").steps;
    assert_eq!(
        steps.iter().map(|s| s.ok).collect::<Vec<_>>(),
        [true, true, false]
    );

    // The same through `run --scenario`, where the guest exits while the main thread is in
    // the scenario.
    let (out, run) = cli_run(&fixture, "cut-short-cli", &script, CUT_SHORT_STEPS);
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let report = Report::load(&run).expect("report");
    assert_eq!(failures(&report), expected);
}
