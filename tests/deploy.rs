//! Runs the real program with a fake `ssh`, which runs the remote script on this machine.

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new(name: &str) -> Self {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = fs::remove_dir_all(&root);
        // The quote and the space check that the directory is passed on safely.
        fs::create_dir_all(root.join("it's an app")).unwrap();
        Sandbox { root }
    }

    fn app_directory(&self) -> PathBuf {
        self.root.join("it's an app")
    }

    fn deploy(&self, app: &str, options: &[&str], environment: &[(&str, &str)]) -> Output {
        let config = self.root.join("config.toml");
        fs::write(
            &config,
            format!(
                "[servers.test]\nhost = \"example.com\"\nuser = \"deploy\"\nauth = \"key\"\n\
                 [apps.api]\nserver = \"test\"\n{app}"
            ),
        )
        .unwrap();

        Command::new(env!("CARGO_BIN_EXE_deployraft"))
            .arg("--config")
            .arg(&config)
            .args(options)
            .args(["deploy", "api"])
            // Only the fake programs, so that at is missing unless a test adds it.
            .env(
                "PATH",
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake/bin"),
            )
            .env("XDG_STATE_HOME", self.root.join("state"))
            .envs(environment.iter().copied())
            .output()
            .unwrap()
    }

    fn app(&self, command: &str) -> String {
        format!(
            "directory = \"{}\"\ncommand = '''{command}'''\n",
            self.app_directory().display()
        )
    }
}

fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}", String::from_utf8_lossy(&output.stdout)))
}

#[test]
fn tells_what_happened_and_whether_a_retry_is_safe() {
    let sandbox = Sandbox::new("outcomes");

    // The command, the behavior of ssh, then the expected exit status, result and output.
    for (command, ssh, exit_code, result, tail) in [
        (
            "echo 'it'\"'\"'s' \"$PWD\"",
            "",
            0,
            "success",
            "it's an app",
        ),
        ("echo broken >&2; exit 7", "", 1, "command_failed", "broken"),
        ("exit 255", "", 1, "command_failed", ""),
        (
            "echo 'deployraft: finished 0' >&2; exit 1",
            "",
            1,
            "command_failed",
            "finished 0",
        ),
        ("echo working; kill -9 $PPID", "", 4, "unknown", "working"),
        (
            ": > started",
            "refused",
            3,
            "connection_failed",
            "Connection refused",
        ),
        (
            ": > started",
            "lost_before_start",
            3,
            "connection_failed",
            "",
        ),
        (": > started", "restricted", 4, "unknown", ""),
    ] {
        let output = sandbox.deploy(&sandbox.app(command), &["--json"], &[("FAKE_SSH", ssh)]);
        let report = json(&output);
        let context = format!("{command} {ssh}: {report}");

        assert_eq!(output.status.code(), Some(exit_code), "{context}");
        assert_eq!(report["result"], result, "{context}");
        assert_eq!(
            report["retry_safe"],
            result == "connection_failed",
            "{context}"
        );
        assert!(
            report["log_tail"].as_str().unwrap().contains(tail),
            "{context}"
        );
        assert!(
            Path::new(report["log_path"].as_str().unwrap()).is_file(),
            "{context}"
        );
    }

    assert!(!sandbox.app_directory().join("started").exists());

    let output = sandbox.deploy(
        &sandbox.app("true"),
        &["--json"],
        &[("PATH", "/nonexistent")],
    );
    let report = json(&output);
    let log = fs::read_to_string(report["log_path"].as_str().unwrap()).unwrap();

    assert_eq!(output.status.code(), Some(2), "{report}");
    assert!(log.contains("FAILURE: cannot start ssh"), "{log}");
}

#[test]
fn tells_a_changed_host_key_from_a_new_one() {
    let sandbox = Sandbox::new("host_keys");

    for (ssh, hint) in [
        ("new_key", "\"ssh -p 22 deploy@example.com\""),
        ("changed_key", "Do not accept the new key"),
    ] {
        let output = sandbox.deploy(&sandbox.app("true"), &["--json"], &[("FAKE_SSH", ssh)]);
        let report = json(&output);

        assert_eq!(report["result"], "connection_failed", "{report}");
        assert!(
            report["message"].as_str().unwrap().contains(hint),
            "{report}"
        );
    }
}

#[test]
fn reports_a_problem_found_before_the_command_starts() {
    let sandbox = Sandbox::new("not_started");
    let scheduled = sandbox.app("true") + "at = \"02:00\"\n";
    let invalid_syntax = sandbox.app("SECRET=1 make ( x");

    for (app, message) in [
        (
            "directory = \"/missing dir\"\ncommand = \"true\"\n",
            "cannot open the directory /missing dir",
        ),
        (scheduled.as_str(), "at is not installed"),
        (
            invalid_syntax.as_str(),
            "the configured command has a syntax error",
        ),
        (
            "directory = \"relative\"\ncommand = \"true\"\n",
            "directory must be an absolute path",
        ),
        ("directory = \"/\"\n", "invalid configuration"),
    ] {
        let output = sandbox.deploy(app, &["--json"], &[]);
        let report = json(&output);

        assert_eq!(output.status.code(), Some(2), "{report}");
        assert_eq!(report["result"], "config_error", "{report}");
        assert_eq!(report["retry_safe"], true, "{report}");
        assert!(!report.to_string().contains("SECRET"), "{report}");
        assert!(
            report["message"].as_str().unwrap().starts_with(message),
            "{report}"
        );
    }

    let output = sandbox.deploy("", &["--json", "--unknown"], &[]);
    assert_eq!(json(&output)["message"], "unknown option: --unknown");
}

#[test]
fn schedules_a_job() {
    let sandbox = Sandbox::new("scheduled");
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fake/bin:",
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fake/at-bin"
    );
    let app = sandbox.app("make 'all'") + "at = \"02:00\"\n";

    for (at_status, exit_code, result) in [("0", 0, "scheduled"), ("1", 1, "command_failed")] {
        let output = sandbox.deploy(&app, &["--json"], &[("PATH", path), ("FAKE_AT", at_status)]);
        let report = json(&output);

        assert_eq!(output.status.code(), Some(exit_code), "{report}");
        assert_eq!(report["result"], result, "{report}");
        assert_eq!(report["retry_safe"], false, "{report}");
        assert!(
            report["log_tail"]
                .as_str()
                .unwrap()
                .starts_with("-v 02:00: cd -- "),
            "{report}"
        );
    }
}

#[test]
fn keeps_the_json_valid_with_any_output() {
    let sandbox = Sandbox::new("json");
    let app = sandbox.app(r#"printf 'a"b\n\033[31mred\377\n'; exit 1"#);
    let output = sandbox.deploy(&app, &["--json", "--verbose"], &[]);

    assert_eq!(output.status.code(), Some(1));
    // The full command is printed as progress, but it is not a part of the result.
    assert_eq!(json(&output)["log_tail"], "a\"b\n\u{1b}[31mred\u{fffd}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("Command: printf"));
}

#[test]
fn shows_the_cause_of_a_failure_and_stays_quiet_on_success() {
    let sandbox = Sandbox::new("text");
    let output = sandbox.deploy(&sandbox.app("echo done"), &[], &[]);

    assert!(output.status.success());
    assert!(
        output.stdout.is_empty() && output.stderr.is_empty(),
        "{output:?}"
    );

    let output = sandbox.deploy(&sandbox.app("SECRET=1; echo 'disk full'; exit 1"), &[], &[]);
    let error = String::from_utf8_lossy(&output.stderr);

    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        error.starts_with("FAILURE: the command failed with exit status 1"),
        "{error}"
    );
    assert!(
        error.contains("disk full") && error.contains("Full log: /"),
        "{error}"
    );
    assert!(!error.contains("SECRET"), "{error}");
}
