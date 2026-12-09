//! Restart an isolated Rex server with a mixed native-program and shell session.

#![cfg(target_os = "macos")]

mod common;

use std::path::PathBuf;
use std::process::Command;

use common::launchd::FakeLaunchd;
use common::server::{ServerBuilder, wait_for};
use common::*;
use serde_json::json;

const PROGRAM: &str = "zz-native-probe";
const LABEL: &str = "zz-native-mixed";
const SOURCE: &str = r#"
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn filter(program: &str, args: &[&str], input: &str) -> String {
    let mut child = Command::new(program)
        .args(args)
        .env_remove("OSC7577_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn report() {
    let exe = std::env::current_exe().unwrap();
    let cmd = filter("/usr/bin/base64", &[], exe.to_str().unwrap());
    let token = std::env::var("OSC7577_TOKEN").expect("Rex supplied a resume token");
    let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let body = format!("pid={}:time={time}:argv={cmd},cmVzdW1lZA==", std::process::id());
    let hash = filter("/usr/bin/shasum", &["-a", "256"], &format!("{body}:{token}"));
    let mac = hash.split_whitespace().next().unwrap();
    print!("\x1b]7577;{body}:mac={mac}\x1b\\");
    std::io::stdout().flush().unwrap();
}

fn main() {
    let arg = std::env::args().nth(1).unwrap();
    if arg == "resumed" {
        std::fs::write(".zz-native-probe.pid", std::process::id().to_string()).unwrap();
    }
    let mut runs = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(".zz-native-probe.ran")
        .unwrap();
    writeln!(runs, "{arg}").unwrap();
    drop(runs);
    // When Rex resumes the process, it is already live but has no new report.
    if arg == "initial" {
        report();
    }
    std::thread::sleep(Duration::from_secs(60));
}
"#;

fn build_probe(env: &TestEnv) -> PathBuf {
    let source = env.root().join("probe.rs");
    std::fs::write(&source, SOURCE).unwrap();
    let out = env.mkdir("probe").join(PROGRAM);
    let built = Command::new("rustc")
        .args(["--edition", "2024", "-o"])
        .arg(&out)
        .arg(source)
        .output()
        .unwrap();
    assert!(built.status.success(), "{built:?}");
    out.canonicalize().unwrap()
}

fn pid(server: &Server, session: &str, block: &str) -> u64 {
    server.block_method(session, block, "process", json!({}))["foreground"]["pid"]
        .as_u64()
        .expect("the running process has a PID")
}

#[test]
fn startup_preserves_native_resume_and_recovers_the_other_panes_scrollback() {
    let env = TestEnv::new();
    let dir = env.mkdir("app");
    let before = env.start_server();
    let fixture = before.create_session(
        LABEL,
        &[window(hsplit(
            0.35,
            shell(&dir).labeled("native pane"),
            shell(&dir).labeled("shell pane"),
        ))
        .labeled("mixed window")],
    );
    before.wait_for_pwds(&fixture);
    let [native, shell] = [0, 1].map(|i| fixture.block_ids()[i].to_string());
    let window_id = before.view(&fixture.id)["windows"][0]["window_id"].clone();

    let report_args = json!({
        "session_id": fixture.id, "block_id": native, "method": "program_resume_records",
        "args": {},
    });
    match before.try_call("block.method", &report_args) {
        Err(e) if e.contains("method_not_found") => {
            eprintln!("skip: this Rex version predates native program resume");
            return;
        }
        result => {
            result.unwrap();
        }
    }

    let probe = build_probe(&env);
    let trust = format!(
        r#"rex.set("resume.trust.zz-native-probe", {{ command = {{ [[{}]], "resumed" }} }})"#,
        probe.display(),
    );
    std::fs::write(before.dir().join("init.lua"), &trust).unwrap();
    let reloaded = before.rex().args(["config", "reload"]).output().unwrap();
    assert!(reloaded.status.success(), "{reloaded:?}");

    before.run(&fixture.id, &shell, "echo zz-before-restart");
    before.wait_for_capture(&fixture.id, &shell, "the shell output", |text| {
        text.lines().any(|line| line == "zz-before-restart")
    });
    before.run(
        &fixture.id,
        &native,
        &format!("{} initial", stub::sh_quote(&probe)),
    );
    wait_for("the trusted native resume record", || {
        let status = before.call("block.method", &report_args);
        status["records"].as_array().and_then(|records| {
            records
                .iter()
                .any(|record| record["chosen"] == true && record["trusted"] == true)
                .then_some(())
        })
    });
    let original_pid = pid(&before, &fixture.id, &native);
    assert_eq!(runs(&dir, PROGRAM), ["initial"]);
    env.save(&before);
    let latest_path = env.state_dir().join("latest.json");
    let previous = std::fs::read_link(&latest_path).unwrap();
    let hook = env
        .rexurrect(&before)
        .args(["auto-restore", "--print-hook"])
        .run()
        .assert_success()
        .stdout;
    // Reuse Rex's actual state and endpoint on a real server restart.
    let rex_dir = before.dir().to_path_buf();
    drop(before);

    let after = ServerBuilder::new(&env, rex_dir)
        .init_lua(format!("{trust}\n{hook}"))
        .start();
    wait_for("startup auto-restore to finish", || {
        env.log_entries()
            .iter()
            .any(|line| line.contains(" auto-restore"))
            .then_some(())
    });
    let session = after.the_session_labelled(LABEL);
    assert_eq!(session, fixture.id);
    let view = after.view(&session);
    assert_eq!(view["windows"][0]["window_id"], window_id);
    let layouts = fixture::tiled_layouts(&view);
    let window_labels = labels(&view);
    assert_eq!(window_labels.len(), 1, "{view}");
    assert_eq!(window_labels[0].label, "mixed window");
    assert_eq!(window_labels[0].block_labels, ["native pane", "shell pane"]);
    let blocks = layouts[0].leaves();
    assert_eq!(blocks.len(), 2);
    assert_ne!(blocks[1], shell, "the plain shell gets a replacement pane");
    assert_eq!(
        blocks[0],
        native,
        "Rex's resumed terminal is kept; probe invocations: {:?}",
        runs(&dir, PROGRAM),
    );
    assert_eq!(
        layouts,
        [Shape::Split {
            direction: "horizontal".into(),
            ratio: 0.35,
            before: Box::new(Shape::Block(native.clone())),
            after: Box::new(Shape::Block(blocks[1].clone())),
        }],
    );
    assert_eq!(wait_for_runs(&dir, PROGRAM, 2), ["initial", "resumed"]);
    after.wait_for_foreground(&session, &native, PROGRAM);
    let resumed_pid = pid(&after, &session, &native);
    assert_ne!(resumed_pid, original_pid);
    let started_pid: u64 = std::fs::read_to_string(dir.join(".zz-native-probe.pid"))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        resumed_pid, started_pid,
        "Rex's first resumed process stays live"
    );
    after.wait_for_capture(&session, &blocks[1], "replayed shell scrollback", |text| {
        text.lines().any(|line| line == "zz-before-restart")
    });

    // The scheduled command runs with the server and state directory pinned
    // at install time and without the interactive shell environment.
    let launchd = FakeLaunchd::new(&env);
    launchd
        .aim(env.rexurrect(&after))
        .args(["autosave", "install"])
        .run()
        .assert_success();
    env.end_startup_windows();
    after.run(&session, &blocks[1], "echo zz-after-restart");
    after.wait_for_capture(&session, &blocks[1], "new shell output", |text| {
        text.lines().any(|line| line == "zz-after-restart")
    });
    let saved = launchd.the_agent().run_as_launchd(&env).assert_success();
    assert!(!saved.stdout.contains("restored first"), "{saved}");
    let latest = std::fs::read_link(latest_path).unwrap();
    assert_ne!(latest, previous);
    let saved_output = env
        .state_dir()
        .join("scrollback")
        .join(latest.file_stem().unwrap())
        .join(format!("{}.vt", blocks[1]));
    let output = std::fs::read_to_string(saved_output).unwrap();
    assert!(output.contains("zz-before-restart") && output.contains("zz-after-restart"));
    assert_eq!(pid(&after, &session, &native), resumed_pid);
    assert_eq!(runs(&dir, PROGRAM), ["initial", "resumed"]);
}
