//! Runs the real program with a fake `ssh`, which runs the remote script on this machine.

use serde_json::Value;
use std::env;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::Duration;

const FAKE_SSH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake/bin");
const FAKE_AT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake/at-bin");
const SLOW_LN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake/slow-bin");

// Everything the remote script and the fake programs use, so that at is missing unless a test
// adds it, also on a computer that has it.
const TOOLS: [&str; 15] = [
    "cat", "date", "git", "grep", "ln", "mkdir", "mkfifo", "mktemp", "mv", "rm", "sed", "setsid",
    "sleep", "sync", "tail",
];

struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new(name: &str) -> Self {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = fs::remove_dir_all(&root);
        // The quote and the space check that the directory is passed on safely.
        fs::create_dir_all(root.join("it's an app")).unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        fs::create_dir_all(root.join("tools")).unwrap();

        for tool in TOOLS {
            let path = env::split_paths(&env::var_os("PATH").unwrap())
                .map(|directory| directory.join(tool))
                .find(|path| path.is_file())
                .unwrap_or_else(|| panic!("{tool} is not installed"));
            symlink(path, root.join("tools").join(tool)).unwrap();
        }

        Sandbox { root }
    }

    fn app_directory(&self) -> PathBuf {
        self.root.join("it's an app")
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn records(&self) -> PathBuf {
        self.home().join(".local/state/deployraft/deployments/api")
    }

    fn path(&self, fake_programs: &[&str]) -> String {
        let tools = self.root.join("tools");
        format!("{}:{}", fake_programs.join(":"), tools.display())
    }

    fn command(&self, app: &str, arguments: &[&str], environment: &[(&str, &str)]) -> Command {
        // A deployment that is just starting must not read the configuration of a check.
        let config = self.root.join(if arguments.contains(&"deploy") {
            "deploy.toml"
        } else {
            "check.toml"
        });
        let group = if app.contains("group =") {
            ""
        } else {
            "group = \"the web\"\n"
        };

        fs::write(
            &config,
            format!(
                "[servers.test]\nhost = \"example.com\"\nuser = \"deploy\"\nauth = \"key\"\n\
                 [apps.api]\nserver = \"test\"\n{group}{app}\n\
                 [apps.website]\nserver = \"test\"\n{group}{app}\n\
                 [apps.other]\nserver = \"test\"\n{app}"
            ),
        )
        .unwrap();

        let mut command = Command::new(env!("CARGO_BIN_EXE_deployraft"));
        command
            .arg("--config")
            .arg(&config)
            .args(arguments)
            .env("PATH", self.path(&[FAKE_SSH]))
            .env("HOME", self.home())
            .env("XDG_STATE_HOME", self.root.join("state"))
            .envs(environment.iter().copied());
        command
    }

    fn deploy(&self, app: &str, options: &[&str], environment: &[(&str, &str)]) -> Output {
        self.command(app, &[options, &["deploy", "api"]].concat(), environment)
            .output()
            .unwrap()
    }

    /// Runs a command that only reads, with an app whose own command must never run.
    fn check(&self, arguments: &[&str], environment: &[(&str, &str)]) -> Output {
        self.command(&self.app(": > started"), arguments, environment)
            .output()
            .unwrap()
    }

    fn status(&self) -> Value {
        json(&self.check(&["status", "api", "--json"], &[]))
    }

    /// Starts the scheduled job. As at does, it is read from standard input.
    fn start_job(&self, job: &str, path: &str) -> Child {
        let job = self.home().join(job);
        let child = Command::new("/bin/sh")
            .stdin(fs::File::open(&job).unwrap())
            .env("PATH", path)
            .env("HOME", self.home())
            .spawn()
            .unwrap();
        fs::remove_file(job).unwrap();
        child
    }

    fn run_job(&self, path: &str) -> bool {
        self.start_job("job", path).wait().unwrap().success()
    }

    fn app(&self, command: &str) -> String {
        format!(
            "directory = \"{}\"\ncommand = '''{command}'''\n",
            self.app_directory().display()
        )
    }

    /// Starts a deployment that prints a line and waits until `finish` is called.
    fn start_waiting(&self, options: &[&str]) -> Child {
        let app = self.app(
            "echo first; for file in more last; do until [ -e $file ]; do sleep 0.1; done; echo $file; done",
        );
        let child = self
            .command(&app, &[options, &["deploy", "api"]].concat(), &[])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        wait_until("the deployment to print", || {
            let report = self.status();
            report["result"] == "running" && report["log_tail"] == "first"
        });
        child
    }

    /// Lets the waiting deployment print its next line, "more" and then "last".
    fn print(&self, line: &str) {
        fs::write(self.app_directory().join(line), "").unwrap();
    }

    fn finish(&self) {
        self.print("more");
        self.print("last");
        wait_until("the deployment to end", || {
            self.status()["result"] != "running"
        });
    }
}

fn wait_until(what: &str, condition: impl Fn() -> bool) {
    for _ in 0..100 {
        if condition() {
            return;
        }

        sleep(Duration::from_millis(100));
    }

    panic!("waited too long for {what}");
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
        // One of them is interrupted.
        let output = sandbox.deploy(
            &sandbox.app(command),
            &["--json", "--ignore-interrupted"],
            &[("FAKE_SSH", ssh)],
        );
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

    // The last connection that was lost before the start.
    assert_eq!(sandbox.status()["result"], "not_started");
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
        (
            "directory = \"/\"\ncommand = \"true\"\ngroup = \" \"\n",
            "group must be nonempty",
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
fn schedules_a_job_that_leaves_a_record() {
    let sandbox = Sandbox::new("scheduled");
    let path = sandbox.path(&[FAKE_SSH, FAKE_AT]);
    let app = sandbox.app("printf '%s\\n' 'it'\"'\"'s \\n done'") + "at = \"02:00\"\n";
    let deploy = |at_status| {
        let output = sandbox.deploy(
            &app,
            &["--json"],
            &[("PATH", &path), ("FAKE_AT", at_status)],
        );
        (output.status.code(), json(&output))
    };
    let status = || {
        let output = sandbox.check(&["status", "api", "--json"], &[("PATH", &path)]);
        (output.status.code(), json(&output))
    };
    let run_job = || sandbox.run_job(&path);

    let (exit_code, report) = deploy("1");
    assert_eq!(exit_code, Some(1), "{report}");
    assert_eq!(report["result"], "command_failed", "{report}");
    assert_eq!(status().1["result"], "no_record");

    let (exit_code, report) = deploy("0");
    assert_eq!(exit_code, Some(0), "{report}");
    assert_eq!(report["result"], "scheduled", "{report}");
    assert_eq!(report["retry_safe"], false, "{report}");
    assert!(
        report["log_tail"].as_str().unwrap().starts_with("-v 02:00"),
        "{report}"
    );

    let (exit_code, report) = status();
    assert_eq!(exit_code, Some(5), "{report}");
    assert_eq!(report["result"], "scheduled", "{report}");
    assert_eq!(
        report["scheduled_for"], "Thu Dec 31 02:00:00 2099",
        "{report}"
    );

    // Another job, queued later for a later date.
    let later = sandbox.records().join("1999999-1-1");
    fs::create_dir(&later).unwrap();
    fs::write(
        later.join("scheduled"),
        "job 15 at Fri Jan  1 02:00:00 2100\n",
    )
    .unwrap();
    assert_eq!(status().1["scheduled_for"], "Thu Dec 31 02:00:00 2099");
    fs::remove_dir_all(later).unwrap();

    let shell = fs::read_to_string(sandbox.home().join("shell")).unwrap();
    assert_eq!(shell, "/bin/sh\n");

    assert!(run_job());
    let (exit_code, report) = status();
    assert_eq!(exit_code, Some(0), "{report}");
    assert_eq!(report["result"], "success", "{report}");
    assert_eq!(report["log_tail"], "it's \\n done", "{report}");
    assert_eq!(report["scheduled_for"], Value::Null, "{report}");

    // Removed from the queue.
    deploy("0");
    fs::remove_file(sandbox.home().join("job")).unwrap();
    let (exit_code, report) = status();
    assert_eq!(exit_code, Some(1), "{report}");
    assert_eq!(report["result"], "not_started", "{report}");
    assert_eq!(report["retry_safe"], true, "{report}");

    // The log is still the one of the deployment that ran.
    let output = sandbox.check(&["logs", "api"], &[("PATH", &path)]);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "it's \\n done\n");

    // The job starts while its state is being read.
    // The record of the removed job takes the first look, the third comes after choosing the record.
    for looks in ["1", "2", "3"] {
        deploy("0");
        fs::write(sandbox.home().join("start"), looks).unwrap();
        let (exit_code, report) = status();
        assert_eq!(exit_code, Some(0), "{report}");
        assert_eq!(report["result"], "success", "{report}");
        assert!(!sandbox.home().join("start").exists());
    }

    // The job cannot save its record, after another deployment has ended.
    deploy("0");
    fs::create_dir(newest_record(&sandbox).join("process")).unwrap();
    sandbox.deploy(&sandbox.app("true"), &[], &[]);
    assert_eq!(status().1["result"], "success");
    assert!(!run_job());
    let (_, report) = status();
    assert_eq!(report["result"], "not_started", "{report}");
    assert!(
        report["message"].as_str().unwrap().contains("disk space"),
        "{report}"
    );

    // The directory disappears before the time comes.
    deploy("0");
    fs::rename(sandbox.app_directory(), sandbox.root.join("moved")).unwrap();
    assert!(run_job());
    let (_, report) = status();
    assert_eq!(report["result"], "not_started", "{report}");
    assert!(
        report["message"].as_str().unwrap().contains("directory"),
        "{report}"
    );
}

#[test]
fn a_scheduled_job_that_cannot_be_relied_on_is_not_called_waiting_or_safe() {
    let sandbox = Sandbox::new("scheduled_problems");
    let path = sandbox.path(&[FAKE_SSH, FAKE_AT]);
    let app = sandbox.app("true") + "at = \"02:00\"\n";
    let status = || json(&sandbox.check(&["status", "api", "--json"], &[("PATH", &path)]));

    // The connection is lost before at refuses the job.
    let mut child = sandbox
        .command(
            &app,
            &["deploy", "api"],
            &[("PATH", &path), ("FAKE_AT", "1"), ("FAKE_AT_DELAY", "1")],
        )
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_until("the record of the job", || {
        // The date is not known before at answers.
        let report = status();
        report["result"] == "scheduled" && report["scheduled_for"].is_null()
    });
    sleep(Duration::from_millis(300));
    kill("TERM", child.id());
    assert_eq!(child.wait().unwrap().code(), Some(4));
    wait_until("at to refuse the job", || status()["result"] == "no_record");

    // The service that runs the jobs does not work. Another deployment ends before the time of
    // the job, and one after it.
    let accepted = [("PATH", path.as_str()), ("FAKE_AT", "0")];
    sandbox.deploy(&app, &[], &accepted);
    let job = newest_record(&sandbox).join("scheduled");
    sandbox.deploy(&sandbox.app("true"), &[], &[]);
    assert_eq!(status()["result"], "success");
    fs::write(&job, "job 5 at Tue Dec 29 02:00:00 2020\n").unwrap();
    let report = status();
    assert_eq!(report["result"], "unknown", "{report}");
    assert_eq!(report["retry_safe"], false, "{report}");
    assert_eq!(report["started_at"], Value::Null, "{report}");
    assert!(
        report["message"].as_str().unwrap().contains("atd"),
        "{report}"
    );

    sandbox.deploy(&sandbox.app("true"), &[], &[("PATH", &path)]);
    let output = sandbox.check(&["status", "api"], &[("PATH", &path)]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.starts_with("SUCCESS: "), "{text}");
    assert!(
        text.contains("Next scheduled: Tue Dec 29 02:00:00 2020 (server time), late"),
        "{text}"
    );
}

#[test]
fn a_scheduled_job_does_not_start_when_another_deployment_is_in_the_way() {
    let sandbox = Sandbox::new("scheduled_refused");
    let path = sandbox.path(&[FAKE_SSH, FAKE_AT]);
    let environment = [("PATH", path.as_str()), ("FAKE_AT", "0")];
    let app = sandbox.app("echo done >> runs; sleep 1") + "at = \"02:00\"\n";
    let schedule = |name: &str, options: &[&str]| {
        let arguments = [&["deploy", name, "--json"], options].concat();
        let mut command = sandbox.command(&app, &arguments, &environment);
        json(&command.output().unwrap())["result"].to_string()
    };
    let status = |name| json(&sandbox.check(&["status", name, "--json"], &environment));
    let is_told = |report: &Value, text: &str| report["message"].as_str().unwrap().contains(text);

    // Scheduling does not have to wait, only the job.
    let mut child = sandbox.start_waiting(&[]);
    assert_eq!(schedule("website", &[]), "\"scheduled\"");
    assert!(!sandbox.run_job(&path));
    let report = status("website");
    assert_eq!(report["result"], "not_started", "{report}");
    assert_eq!(report["retry_safe"], true, "{report}");
    assert!(
        is_told(&report, "a deployment of api was running"),
        "{report}"
    );

    // Of the same app, whose status shows the deployment that is running and later its result.
    let blocked = "scheduled deployment of api did not start";
    assert_eq!(schedule("api", &[]), "\"scheduled\"");
    assert!(!sandbox.run_job(&path));
    let report = status("api");
    assert_eq!(report["result"], "running", "{report}");
    assert!(is_told(&report, blocked), "{report}");

    // Somebody has scheduled it again.
    assert_eq!(schedule("api", &[]), "\"scheduled\"");
    let report = status("api");
    assert_eq!(report["result"], "running", "{report}");
    assert!(!is_told(&report, blocked), "{report}");
    assert!(!sandbox.run_job(&path));
    sandbox.finish();
    child.wait().unwrap();
    let report = status("api");
    assert_eq!(report["result"], "success", "{report}");
    assert!(is_told(&report, blocked), "{report}");

    // The option does not cover an interruption that comes later.
    let ignore = ["--ignore-interrupted"];
    assert_eq!(schedule("website", &ignore), "\"scheduled\"");
    sandbox.deploy(&sandbox.app("kill -9 $PPID"), &[], &[]);
    let report = status("api");
    assert_eq!(report["result"], "interrupted", "{report}");
    assert!(!is_told(&report, blocked), "{report}");
    assert!(!sandbox.run_job(&path));
    let report = status("website");
    assert_eq!(report["result"], "not_started", "{report}");
    assert_eq!(report["retry_safe"], false, "{report}");
    assert!(is_told(&report, "the last deployment of api"), "{report}");
    assert!(is_told(&report, "--ignore-interrupted website"), "{report}");

    assert_eq!(schedule("website", &[]), "\"interrupted\"");
    assert!(!sandbox.app_directory().join("runs").exists());
    assert_eq!(schedule("website", &ignore), "\"scheduled\"");
    assert!(sandbox.run_job(&path));
    assert_eq!(status("website")["result"], "success");

    // Two jobs of one app for the same time.
    assert_eq!(schedule("api", &[]), "\"scheduled\"");
    fs::rename(sandbox.home().join("job"), sandbox.home().join("first")).unwrap();
    assert_eq!(schedule("api", &[]), "\"scheduled\"");
    let jobs = ["first", "job"].map(|job| sandbox.start_job(job, &path));
    let started = jobs.map(|mut job| job.wait().unwrap().success());
    assert_ne!(started[0], started[1]);
    let report = status("api");
    assert_eq!(report["result"], "success", "{report}");
    assert!(is_told(&report, blocked), "{report}");

    let runs = fs::read_to_string(sandbox.app_directory().join("runs")).unwrap();
    assert_eq!(runs.lines().count(), 2, "{runs}");
}

#[test]
fn a_deployment_survives_the_end_of_the_connection() {
    // What happens to the program that waits, then a part of its message.
    for (event, message) in [
        ("INT", "The deployment is still running on the server"),
        ("TERM", "The deployment is still running on the server"),
        ("lost", "may still be running"),
        ("closed", "The deployment is still running on the server"),
    ] {
        let sandbox = Sandbox::new(&format!("survives_{event}"));
        let mut child = sandbox.start_waiting(if event == "closed" {
            &["--verbose"]
        } else {
            &[]
        });

        match event {
            "lost" => kill("TERM", ssh_process(child.id())),
            "closed" => {
                drop(child.stdout.take());
                sandbox.print("more");
            }
            signal => kill(signal, child.id()),
        }

        let output = child.wait_with_output().unwrap();
        let error = String::from_utf8_lossy(&output.stderr);

        // Killed by the signal, so that Ctrl+C also ends a loop in a shell.
        if event == "INT" {
            assert_eq!(output.status.signal(), Some(2), "{error}");
        } else {
            assert_eq!(output.status.code(), Some(4), "{event}: {error}");
        }

        assert!(error.starts_with("UNKNOWN: "), "{event}: {error}");
        assert!(
            error.contains(message)
                && error.contains("deploy.toml")
                && error.contains(" status api"),
            "{event}: {error}"
        );

        assert_eq!(sandbox.status()["result"], "running", "{event}");

        sandbox.finish();
        let report = sandbox.status();
        let logs = sandbox.check(&["logs", "api"], &[]);

        assert_eq!(report["result"], "success", "{event}: {report}");
        assert_eq!(
            String::from_utf8_lossy(&logs.stdout),
            "first\nmore\nlast\n",
            "{event}"
        );
        assert!(!sandbox.app_directory().join("started").exists());
    }
}

fn kill(signal: &str, process: u32) {
    let status = Command::new("/bin/sh")
        .args(["-c", &format!("kill -{signal} {process}")])
        .status()
        .unwrap();
    assert!(status.success());
}

fn ssh_process(parent: u32) -> u32 {
    fs::read_to_string(format!("/proc/{parent}/task/{parent}/children"))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

#[test]
fn tells_how_the_last_deployment_ended() {
    let sandbox = Sandbox::new("status");
    let output = sandbox.check(&["status", "api", "--json"], &[]);

    assert_eq!(output.status.code(), Some(4));
    assert_eq!(json(&output)["result"], "no_record");
    assert_eq!(sandbox.check(&["logs", "api"], &[]).status.code(), Some(4));
    // A check leaves nothing on the server.
    assert_eq!(fs::read_dir(sandbox.home()).unwrap().count(), 0);

    let git = "git init -q && git -c user.name=a -c user.email=a@example.com -c commit.gpgsign=false commit -q --allow-empty -m a";

    for (command, exit_code, result, exit_status) in [
        (format!("{git} && echo ok"), 0, "success", 0.into()),
        ("echo ok; exit 7".into(), 1, "command_failed", 7.into()),
        (
            "echo ok; kill -9 $PPID".into(),
            4,
            "interrupted",
            Value::Null,
        ),
    ] {
        sandbox.deploy(&sandbox.app(&command), &[], &[]);
        let output = sandbox.check(&["status", "api", "--json"], &[]);
        let report = json(&output);

        assert_eq!(output.status.code(), Some(exit_code), "{report}");
        assert_eq!(report["result"], result, "{report}");
        assert_eq!(report["retry_safe"], false, "{report}");
        assert_eq!(report["exit_status"], exit_status, "{report}");
        assert_eq!(report["log_tail"], "ok", "{report}");
        assert_eq!(
            report["commit"].as_str().map(str::len),
            (result != "interrupted").then_some(40),
            "{report}"
        );
    }

    // Another process has the number of the one that ran the command, as after a restart.
    let record = newest_record(&sandbox);
    let process = fs::read_to_string(record.join("process")).unwrap();
    let identity = process.split_once(' ').unwrap().1;
    fs::write(
        record.join("process"),
        format!("{} {identity}", std::process::id()),
    )
    .unwrap();
    assert_eq!(sandbox.status()["result"], "interrupted");

    fs::write(record.join("log"), "line\n".repeat(100_000)).unwrap();
    let mut logs = sandbox.command(&sandbox.app("true"), &["logs", "api"], &[]);
    let mut child = logs
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");

    let output = sandbox.check(&["status", "api"], &[]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.starts_with("INTERRUPTED: the last deployment of api"),
        "{text}"
    );
    assert!(text.contains("\nStarted: 20"), "{text}");
}

fn shell_process(record: &Path) -> u32 {
    let process = fs::read_to_string(record.join("process")).unwrap();
    process.split_once(' ').unwrap().0.parse().unwrap()
}

fn newest_record(sandbox: &Sandbox) -> PathBuf {
    let mut records: Vec<_> = fs::read_dir(sandbox.records())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    records.sort();
    records.pop().unwrap()
}

#[test]
fn a_failed_check_never_calls_a_retry_safe() {
    let sandbox = Sandbox::new("failed_check");

    for (arguments, ssh, exit_code) in [
        (vec!["status", "api", "--json"], "refused", 3),
        (vec!["status", "api", "--json"], "restricted", 4),
        (vec!["status", "api", "--json", "--unknown"], "", 2),
        (vec!["status", "unknown", "--json"], "", 2),
        (vec!["logs", "api", "--json"], "", 2),
    ] {
        let output = sandbox.check(&arguments, &[("FAKE_SSH", ssh)]);
        let report = json(&output);

        assert_eq!(output.status.code(), Some(exit_code), "{report}");
        assert_eq!(report["retry_safe"], false, "{report}");
    }

    let output = sandbox.check(&["logs", "api"], &[("FAKE_SSH", "refused")]);
    assert_eq!(output.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&output.stderr).contains("Connection refused"));
}

#[test]
fn shows_the_deployment_that_ended_last() {
    let sandbox = Sandbox::new("order");

    // An older one, from before the clock of the server was set back.
    let old = sandbox.records().join("1000001-9999999999-1");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("finished-1000002-0-9999999999-"), "").unwrap();
    fs::write(old.join("log"), "old").unwrap();
    assert_eq!(sandbox.status()["log_tail"], "old");

    sandbox.deploy(&sandbox.app("kill -9 $PPID"), &[], &[]);
    assert_eq!(sandbox.status()["result"], "interrupted");

    sandbox.deploy(
        &sandbox.app("echo third; exit 3"),
        &["--ignore-interrupted"],
        &[],
    );
    assert_eq!(sandbox.status()["log_tail"], "third");
}

#[test]
fn runs_only_one_of_the_deployments_that_start_together() {
    let sandbox = Sandbox::new("together");
    let app = sandbox.app("echo $$ >> runs; sleep 1");
    let deploy = |name: &str| {
        let mut command = sandbox.command(&app, &["deploy", name, "--json"], &[]);
        command.stdout(Stdio::piped()).stderr(Stdio::null());
        command
    };

    for round in 1..=3 {
        // Prepared first, so that they start as close to each other as possible.
        let commands: Vec<_> = (0..5)
            .flat_map(|_| [deploy("api"), deploy("website")])
            .collect();
        let children: Vec<_> = commands
            .into_iter()
            .map(|mut command| command.spawn().unwrap())
            .collect();
        let mut results: Vec<_> = children
            .into_iter()
            .map(|child| {
                let output = child.wait_with_output().unwrap();
                let report = json(&output);
                (output.status.code().unwrap(), report["result"].to_string())
            })
            .collect();
        results.sort();

        assert_eq!(results[0], (0, "\"success\"".into()), "{results:?}");
        assert!(
            results[1..]
                .iter()
                .all(|result| *result == (5, "\"busy\"".into())),
            "{results:?}"
        );

        let runs = fs::read_to_string(sandbox.app_directory().join("runs")).unwrap();
        assert_eq!(runs.lines().count(), round, "{runs}");
    }

    // One finds the lock free and stops. Before it goes on, a second one ends and a third starts.
    let path = sandbox.path(&[SLOW_LN, FAKE_SSH]);
    let slow = deploy("website").env("PATH", path).spawn().unwrap();
    wait_until("the slow deployment to stop", || {
        sandbox.home().join("stopped").exists()
    });
    assert!(deploy("api").status().unwrap().success());
    let mut third = sandbox.start_waiting(&[]);
    fs::write(sandbox.home().join("go"), "").unwrap();
    let report = json(&slow.wait_with_output().unwrap());
    assert_eq!(report["result"], "busy", "{report}");
    sandbox.finish();
    assert!(third.wait().unwrap().success());
}

#[test]
fn refuses_to_overlap_or_to_follow_an_interrupted_deployment() {
    let sandbox = Sandbox::new("refused");
    let app = sandbox.app("echo done >> runs");
    let deploy = |arguments: &[&str]| {
        let arguments = [&["deploy", "--json"], arguments].concat();
        let output = sandbox.command(&app, &arguments, &[]).output().unwrap();
        (output.status.code().unwrap(), json(&output))
    };
    let refused = |name: &str, exit_code, result: &str, messages: &[&str]| {
        let (code, report) = deploy(&[name]);
        let message = report["message"].as_str().unwrap();

        assert_eq!(code, exit_code, "{report}");
        assert_eq!(report["result"], result, "{report}");
        assert_eq!(report["retry_safe"], result == "busy", "{report}");
        assert!(message.contains("Nothing was started now"), "{report}");

        for expected in messages {
            assert!(message.contains(expected), "{expected}: {report}");
        }
    };

    let mut child = sandbox.start_waiting(&[]);
    refused("api", 5, "busy", &["a deployment of api is", " status api"]);
    refused(
        "website",
        5,
        "busy",
        &["of api is", "website is in the same group", " status api"],
    );
    assert_eq!(deploy(&["--ignore-interrupted", "api"]).0, 5);
    // Somebody else has another group for the same app.
    let other_group = app.clone() + "group = \"another\"\n";
    let output = sandbox.deploy(&other_group, &[], &[]);
    assert_eq!(output.status.code(), Some(5));
    assert_eq!(deploy(&["other"]).0, 0);
    // The refused ones leave nothing behind.
    assert_eq!(fs::read_dir(sandbox.records()).unwrap().count(), 1);

    let shell = shell_process(&newest_record(&sandbox));
    kill("KILL", shell);
    child.wait().unwrap();
    refused(
        "api",
        4,
        "interrupted",
        &[
            "the last deployment of api",
            " logs api",
            " deploy --ignore-interrupted api",
        ],
    );
    refused(
        "website",
        4,
        "interrupted",
        &[" logs api", " deploy --ignore-interrupted website"],
    );
    assert_eq!(deploy(&["other"]).0, 0);

    // Somebody has checked the server, so the next ones run as usual.
    assert_eq!(deploy(&["website", "--ignore-interrupted"]).0, 0);
    assert_eq!(deploy(&["api"]).0, 0);
    let runs = fs::read_to_string(sandbox.app_directory().join("runs")).unwrap();
    assert_eq!(runs.lines().count(), 4);

    // Ends the command that has outlived its shell.
    sandbox.finish();
}

#[test]
fn keeps_records_private_and_limits_their_number() {
    let sandbox = Sandbox::new("records");
    let old = |number: u32| {
        sandbox
            .records()
            .join(format!("{}-1700000000-1", 1_000_000 + number))
    };

    for number in 0..55 {
        fs::create_dir_all(old(number)).unwrap();
        fs::write(old(number).join("finished-1000000-0-1700000000-"), "").unwrap();
    }

    // A job that still waits is kept however old its record is.
    fs::rename(
        old(0).join("finished-1000000-0-1700000000-"),
        old(0).join("scheduled"),
    )
    .unwrap();

    let output = sandbox.deploy(&sandbox.app("umask"), &["--json"], &[]);
    let umask = Command::new("/bin/sh")
        .args(["-c", "umask"])
        .output()
        .unwrap();

    // The command keeps the umask of the account.
    assert_eq!(
        json(&output)["log_tail"],
        String::from_utf8_lossy(&umask.stdout).trim()
    );
    assert!(old(0).exists());
    assert!(!old(5).exists());
    assert!(old(6).exists());
    assert_eq!(fs::read_dir(sandbox.records()).unwrap().count(), 51);

    let record = newest_record(&sandbox);
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&record), 0o700);
    assert_eq!(mode(&record.join("log")), 0o600);
}

#[test]
fn starts_nothing_without_a_place_for_the_record() {
    let sandbox = Sandbox::new("no_place");
    fs::write(sandbox.home().join(".local"), "").unwrap();
    let output = sandbox.deploy(&sandbox.app(": > started"), &["--json"], &[]);
    let report = json(&output);

    assert_eq!(output.status.code(), Some(2), "{report}");
    assert!(
        report["message"]
            .as_str()
            .unwrap()
            .starts_with("cannot save a record"),
        "{report}"
    );
    assert!(!sandbox.app_directory().join("started").exists());

    // The same as with a file system that has no hard links.
    let sandbox = Sandbox::new("no_links");
    let path = sandbox.path(&[FAKE_SSH, FAKE_AT]);
    let environment = [("PATH", path.as_str()), ("FAKE_AT", "0")];
    let app = sandbox.app(": > started");
    fs::remove_file(sandbox.root.join("tools/ln")).unwrap();

    let output = sandbox.deploy(&app, &["--json"], &[]);
    let report = json(&output);
    assert_eq!(output.status.code(), Some(2), "{report}");
    assert!(report.to_string().contains("hard link"), "{report}");

    sandbox.deploy(&(app + "at = \"02:00\"\n"), &[], &environment);
    assert!(!sandbox.run_job(&path));
    let report = sandbox.status();
    assert_eq!(report["result"], "not_started", "{report}");
    assert!(report.to_string().contains("hard link"), "{report}");
    assert!(!sandbox.app_directory().join("started").exists());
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
