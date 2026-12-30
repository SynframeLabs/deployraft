use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::env;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

const HELP: &str = "Deployraft - run a deployment over SSH

Usage: deployraft [OPTIONS] COMMAND

Commands that only read:
  apps           List the configured applications, without connecting to a server
  status APP     Show whether the last deployment of APP is running and how it ended
  logs APP       Print the full log of the last deployment of APP

Commands that change the server:
  deploy APP     Run or schedule the deployment of APP
  APP            Short form of deploy APP

Options:
  --config PATH  Configuration file (default: ~/.config/deployraft/config.toml)
  --verbose      Print progress, output and the full command (may expose secrets)
  --ignore-interrupted
                 With deploy, run although the last deployment was interrupted. Check the
                 server first
  --json         Print the result as one JSON object, progress goes to standard error.
                 Not for logs
  --             End options and commands, the next argument is APP
  -h, --help     Show this help

Ctrl+C ends only the waiting, the deployment goes on. Come back to it with status and logs.

Exit status of deploy, and of status for the last deployment:
  0  The command succeeded, or deploy scheduled the job
  1  The command failed, some of its steps may have run, or status found a job that did
     not start
  2  Wrong arguments, configuration or setup. deploy started nothing
  3  Cannot connect or log in to the server. deploy started nothing
  4  Unknown result, check it with status before running the deployment again. deploy also
     started nothing when the last deployment was interrupted. For status also: the server
     has no record of a deployment
  5  The deployment is running or waits for its time. For deploy: another deployment of APP or
     of its group is running, nothing was started
  Any other status means that deployraft was interrupted, for example 130 after Ctrl+C.
  Treat it like 4

An absolute XDG_CONFIG_HOME overrides ~/.config.
";

// The remote script prints these lines on standard error. The deployment command cannot,
// because its own standard error goes to standard output.
const READY: &str = "deployraft: ready";
const REFUSED: &str = "deployraft: refused ";
const FINISHED: &str = "deployraft: finished ";
const INTERRUPTED: &str = "deployraft: interrupted";

// The answer to status and logs starts with lines with this prefix on standard output. The
// last of them is LOG_START, the log follows it.
const DETAIL: &str = "deployraft: ";
const LOG_START: &str = "deployraft: log";

const SCHEDULE_AGAIN: &str =
    "It will not start later on its own, schedule it again if you still need it";
const LOG_TAIL_LINES: usize = 50;
const LOG_TAIL_BYTES: u64 = 16 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    servers: BTreeMap<String, Server>,
    #[serde(default)]
    apps: BTreeMap<String, App>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Server {
    host: String,
    #[serde(default = "default_port")]
    port: u16,
    user: String,
    auth: Auth,
    identity_file: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Auth {
    Password,
    Key,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct App {
    server: String,
    directory: String,
    command: String,
    at: Option<String>,
    group: Option<String>,
}

fn default_port() -> u16 {
    22
}

#[derive(Debug, PartialEq)]
enum Action {
    Help,
    Apps,
    // Every name given, so an unknown first one can be reported before the extra ones.
    Deploy(Vec<String>),
    Status(Vec<String>),
    Logs(Vec<String>),
}

#[derive(Debug, PartialEq)]
struct Arguments {
    action: Action,
    config_path: Option<PathBuf>,
    verbose: bool,
    json: bool,
    ignore_interrupted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Success,
    Scheduled,
    CommandFailed,
    ConfigError,
    ConnectionFailed,
    Unknown,
    // Another deployment is running. Only in the answer to deploy.
    Busy,
    // Also in the answer to deploy, when the last deployment was interrupted.
    Interrupted,
    // Only in the answer to status.
    Running,
    NotStarted,
    NoRecord,
}

impl Outcome {
    fn exit_code(self) -> u8 {
        match self {
            Outcome::Success | Outcome::Scheduled => 0,
            Outcome::CommandFailed | Outcome::NotStarted => 1,
            Outcome::ConfigError => 2,
            Outcome::ConnectionFailed => 3,
            Outcome::Unknown | Outcome::Interrupted | Outcome::NoRecord => 4,
            Outcome::Busy | Outcome::Running => 5,
        }
    }

    /// True only when the deployment command certainly did not start.
    fn retry_safe(self) -> bool {
        matches!(
            self,
            Outcome::ConfigError | Outcome::ConnectionFailed | Outcome::Busy | Outcome::NotStarted
        )
    }

    fn label(self) -> &'static str {
        match self {
            Outcome::Success => "SUCCESS",
            Outcome::Scheduled => "SCHEDULED",
            Outcome::CommandFailed | Outcome::ConfigError | Outcome::ConnectionFailed => "FAILURE",
            Outcome::Unknown => "UNKNOWN",
            Outcome::Busy => "BUSY",
            Outcome::Running => "RUNNING",
            Outcome::Interrupted => "INTERRUPTED",
            Outcome::NotStarted => "NOT STARTED",
            Outcome::NoRecord => "NO RECORD",
        }
    }
}

#[derive(Serialize)]
struct Report {
    result: Outcome,
    retry_safe: bool,
    message: String,
    log_path: Option<String>,
    log_tail: Option<String>,
    // Only in the answer to status.
    #[serde(flatten)]
    record: Option<Record>,
    #[serde(skip)]
    exit_code: u8,
}

impl Report {
    fn new(result: Outcome, message: String) -> Self {
        Report {
            result,
            retry_safe: result.retry_safe(),
            message,
            log_path: None,
            log_tail: None,
            record: None,
            exit_code: result.exit_code(),
        }
    }

    fn print(&self, json: bool) -> io::Result<()> {
        if json {
            return print_json(self);
        }

        if let Some(record) = &self.record {
            return self.print_status(record, &mut io::stdout().lock());
        }

        if self.exit_code == 0 {
            return Ok(());
        }

        let mut stderr = io::stderr().lock();
        writeln!(stderr, "{}: {}", self.result.label(), self.message)?;
        self.print_tail(&mut stderr)?;

        // After a refusal the log has nothing more to say, and the message is about another one.
        let is_refused = matches!(self.result, Outcome::Busy | Outcome::Interrupted);

        if let (Some(path), false) = (&self.log_path, is_refused) {
            let label = if self.result == Outcome::Unknown {
                "Log until the connection ended"
            } else {
                "Full log"
            };

            writeln!(stderr, "\n{label}: {path}")?;
        }

        Ok(())
    }

    fn print_status(&self, record: &Record, output: &mut impl Write) -> io::Result<()> {
        writeln!(output, "{}: {}", self.result.label(), self.message)?;

        if let Some(started) = &record.started {
            writeln!(output, "Started: {started}")?;
        }

        if let Some(finished) = &record.finished {
            writeln!(output, "Finished: {finished}")?;
        }

        if let Some(commit) = &record.commit {
            writeln!(output, "Commit: {commit}")?;
        }

        if let Some(time) = &record.scheduled_for {
            write!(output, "Next scheduled: {time} (server time)")?;

            if record.is_late {
                write!(output, ", late, but it can still start")?;
            }

            writeln!(output)?;
        }

        if matches!(self.result, Outcome::CommandFailed | Outcome::Interrupted) {
            self.print_tail(output)?;
        }

        output.flush()
    }

    fn print_tail(&self, output: &mut impl Write) -> io::Result<()> {
        match self.log_tail.as_deref() {
            None | Some("") => Ok(()),
            Some(tail) => writeln!(output, "\nLast lines of the output:\n{tail}"),
        }
    }
}

/// The record of a deployment, as the server describes it.
#[derive(Default, Serialize)]
struct Record {
    #[serde(skip)]
    state: String,
    #[serde(skip)]
    reason: String,
    #[serde(skip)]
    now: u64,
    started_at: Option<u64>,
    finished_at: Option<u64>,
    #[serde(skip)]
    started: Option<String>,
    #[serde(skip)]
    finished: Option<String>,
    exit_status: Option<i32>,
    commit: Option<String>,
    scheduled_for: Option<String>,
    #[serde(skip)]
    is_late: bool,
    // The time of a job that did not start, because the deployment shown here was running.
    #[serde(skip)]
    blocked_at: Option<u64>,
}

impl Record {
    /// Takes over one line of the answer. Unknown ones are skipped.
    fn set(&mut self, name: &str, value: &str) {
        let (number, date) = value.split_once(' ').unwrap_or((value, ""));

        match name {
            "state" => self.state = value.into(),
            "reason" => self.reason = value.into(),
            "now" => self.now = value.parse().unwrap_or_default(),
            "started" => {
                self.started_at = number.parse().ok();
                self.started = Some(date.into());
            }
            "finished" => {
                self.finished_at = number.parse().ok();
                self.finished = Some(date.into());
            }
            "exit" => self.exit_status = value.parse().ok(),
            "commit" => self.commit = Some(value.into()),
            "scheduled" => self.scheduled_for = Some(value.into()),
            "scheduled-state" => self.is_late = value == "overdue",
            "blocked" => self.blocked_at = value.parse().ok(),
            _ => {}
        }
    }
}

#[derive(Serialize)]
struct AppList<'a> {
    apps: Vec<ListedApp<'a>>,
}

// The command is left out on purpose, it may contain secrets.
#[derive(Serialize)]
struct ListedApp<'a> {
    name: &'a str,
    server: &'a str,
    directory: &'a str,
    at: Option<&'a str>,
}

fn print_json(value: &impl Serialize) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, value)?;
    writeln!(stdout)?;
    stdout.flush()
}

enum Progress {
    Hidden,
    Stdout,
    Stderr,
}

struct LogOutput {
    file: fs::File,
    path: PathBuf,
    progress: Progress,
}

// Implemented for a shared reference, because two threads write during a verbose deployment.
impl Write for &LogOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        (&self.file).write_all(bytes)?;

        match self.progress {
            Progress::Hidden => {}
            Progress::Stdout => io::stdout().write_all(bytes)?,
            Progress::Stderr => io::stderr().write_all(bytes)?,
        }

        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        (&self.file).flush()?;

        match self.progress {
            Progress::Hidden => Ok(()),
            Progress::Stdout => io::stdout().flush(),
            Progress::Stderr => io::stderr().flush(),
        }
    }
}

impl LogOutput {
    fn len(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    /// The last lines written after `start`, so that the header, which can show the command, is left out.
    fn tail(&self, start: u64) -> io::Result<String> {
        let end = self.len()?;
        let from = start.max(end.saturating_sub(LOG_TAIL_BYTES));
        let mut bytes = vec![0; (end - from) as usize];
        self.file.read_exact_at(&mut bytes, from)?;

        Ok(last_lines(&bytes, from > start))
    }
}

fn last_lines(bytes: &[u8], cut: bool) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut text = text.trim_end();

    if cut && let Some((_, complete_lines)) = text.split_once('\n') {
        text = complete_lines;
    }

    let start = text
        .rmatch_indices('\n')
        .nth(LOG_TAIL_LINES - 1)
        .map_or(0, |(index, _)| index + 1);

    text[start..].into()
}

fn create_log(app_name: &str, progress: Progress) -> Result<LogOutput, Box<dyn Error>> {
    let base = env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|home| home.is_absolute())
                .map(|home| home.join(".local/state"))
        })
        .ok_or("cannot locate the log directory. Set an absolute HOME or XDG_STATE_HOME")?;
    let directory = base.join("deployraft/logs");
    fs::create_dir_all(&directory).map_err(|error| {
        format!(
            "cannot create the log directory {}: {error}",
            directory.display()
        )
    })?;
    let name: String = app_name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let path = directory.join(format!(
        "{name}-{}-{:09}-{}.log",
        timestamp.as_secs(),
        timestamp.subsec_nanos(),
        std::process::id()
    ));
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|error| format!("cannot create log {}: {error}", path.display()))?;
    Ok(LogOutput {
        file,
        path,
        progress,
    })
}

fn default_config_path() -> Result<PathBuf, String> {
    let base = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|home| home.is_absolute())
                .map(|home| home.join(".config"))
        })
        .ok_or("cannot locate the configuration directory. Set an absolute HOME or XDG_CONFIG_HOME, or use --config PATH")?;

    Ok(base.join("deployraft/config.toml"))
}

fn main() -> ExitCode {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    // Read separately, because invalid arguments have to be reported as JSON too.
    let json = args
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--json");

    // A failed check says nothing about the deployment it asked for, which may be running.
    let is_check = args.iter().any(|arg| arg == "status" || arg == "logs");

    let report = match run(args) {
        Ok(Some(report)) => report,
        Ok(None) => return ExitCode::SUCCESS,
        // Every error returned here happens before the deployment command can start.
        Err(error) => {
            let mut report = Report::new(Outcome::ConfigError, error.to_string());
            report.retry_safe &= !is_check;
            report
        }
    };

    // The exit status still tells the result when nobody reads the output any more.
    let _ = report.print(json);
    end_after_ctrl_c();

    ExitCode::from(report.exit_code)
}

fn parse_arguments(args: impl IntoIterator<Item = OsString>) -> Result<Arguments, String> {
    let mut args = args.into_iter();
    let mut command = None;
    let mut app_names = Vec::new();
    let mut config_path = None;
    let mut verbose = false;
    let mut json = false;
    let mut ignore_interrupted = false;
    let mut parse_options = true;

    while let Some(arg) = args.next() {
        if parse_options && (arg == "-h" || arg == "--help") {
            return Ok(Arguments {
                action: Action::Help,
                config_path,
                verbose,
                json,
                ignore_interrupted,
            });
        }

        if parse_options && arg == "--" {
            parse_options = false;
        } else if parse_options && arg == "--config" {
            config_path = Some(PathBuf::from(
                args.next().ok_or("--config requires a path")?,
            ));
        } else if parse_options && arg == "--verbose" {
            verbose = true;
        } else if parse_options && arg == "--json" {
            json = true;
        } else if parse_options && arg == "--ignore-interrupted" {
            ignore_interrupted = true;
        } else if parse_options && arg.to_string_lossy().starts_with('-') {
            return Err(format!("unknown option: {}", arg.to_string_lossy()));
        } else if parse_options
            && command.is_none()
            && app_names.is_empty()
            && ["apps", "deploy", "status", "logs"]
                .iter()
                .any(|name| arg == *name)
        {
            command = Some(arg);
        } else if command.as_ref().is_some_and(|command| command == "apps") {
            return Err(
                "apps takes no arguments. To deploy an application named \"apps\", use: deployraft deploy apps"
                    .into(),
            );
        } else {
            app_names.push(arg.into_string().map_err(|_| "invalid application name")?);
        }
    }

    let command = command.as_deref().and_then(OsStr::to_str);

    if command != Some("apps") && app_names.is_empty() {
        return Err(format!("application name is required\n\n{HELP}"));
    }

    let action = match command {
        Some("apps") => Action::Apps,
        Some("status") => Action::Status(app_names),
        Some("logs") if json => {
            return Err(
                "logs prints only text. Use status --json for the result and the last lines of the log"
                    .into(),
            );
        }
        Some("logs") => Action::Logs(app_names),
        _ => Action::Deploy(app_names),
    };

    if ignore_interrupted && !matches!(action, Action::Deploy(_)) {
        return Err("--ignore-interrupted works only with deploy".into());
    }

    Ok(Arguments {
        action,
        config_path,
        verbose,
        json,
        ignore_interrupted,
    })
}

fn load_config(path: &Path) -> Result<Config, String> {
    let contents = fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;

    toml::from_str(&contents).map_err(|error: toml::de::Error| {
        let position = error
            .span()
            .map(|span| format!(" at byte {}", span.start + 1))
            .unwrap_or_default();

        format!(
            "invalid configuration in {}{position}. Check TOML syntax, required fields and value types",
            path.display()
        )
    })
}

/// Returns the report of a deployment, or nothing when the action has already printed its output.
fn run(args: Vec<OsString>) -> Result<Option<Report>, Box<dyn Error>> {
    let arguments = parse_arguments(args)?;

    if arguments.action == Action::Help {
        write!(io::stdout(), "{HELP}")?;
        io::stdout().flush()?;
        return Ok(None);
    }

    let config_path = match &arguments.config_path {
        Some(path) => path.clone(),
        None => default_config_path()?,
    };
    let config = load_config(&config_path)?;
    let given_path = arguments.config_path.as_deref();

    match arguments.action {
        Action::Help => Ok(None),
        Action::Apps => {
            if arguments.json {
                print_json(&app_list(&config))?;
            } else {
                list_apps(&config, &config_path, &mut io::stdout().lock())?;
            }

            Ok(None)
        }
        Action::Deploy(app_names) => {
            let target = find_target(&config, given_path, &app_names)?;
            run_deployment(
                &target,
                arguments.verbose,
                arguments.json,
                arguments.ignore_interrupted,
            )
            .map(Some)
        }
        Action::Status(app_names) => {
            show_status(&find_target(&config, given_path, &app_names)?).map(Some)
        }
        Action::Logs(app_names) => print_logs(&find_target(&config, given_path, &app_names)?),
    }
}

fn app_list(config: &Config) -> AppList<'_> {
    let apps = config
        .apps
        .iter()
        .map(|(name, app)| ListedApp {
            name,
            server: &app.server,
            directory: &app.directory,
            at: app.at.as_deref(),
        })
        .collect();

    AppList { apps }
}

fn list_apps(config: &Config, config_path: &Path, output: &mut impl Write) -> io::Result<()> {
    if config.apps.is_empty() {
        return writeln!(
            output,
            "No applications configured. Add one to {}",
            config_path.display()
        );
    }

    let name_width = config
        .apps
        .keys()
        .map(|name| name.chars().count())
        .fold("APP".len(), usize::max);
    let server_width = config
        .apps
        .values()
        .map(|app| app.server.chars().count())
        .fold("SERVER".len(), usize::max);

    writeln!(
        output,
        "{:name_width$}  {:server_width$}  DIRECTORY",
        "APP", "SERVER"
    )?;

    // The command is left out on purpose, it may contain secrets.
    for (name, app) in &config.apps {
        write!(
            output,
            "{name:name_width$}  {:server_width$}  {}",
            app.server, app.directory
        )?;

        if let Some(at) = &app.at {
            write!(output, "  (deploy schedules it for {at} server time)")?;
        }

        writeln!(output)?;
    }

    Ok(())
}

struct Target<'a> {
    config: &'a Config,
    // Only when it was given with --config.
    config_path: Option<&'a Path>,
    app_name: &'a str,
    app: &'a App,
    server: &'a Server,
}

fn find_target<'a>(
    config: &'a Config,
    config_path: Option<&'a Path>,
    app_names: &'a [String],
) -> Result<Target<'a>, String> {
    let (app_name, app) = find_app(config, app_names)?;
    let server = config
        .servers
        .get(&app.server)
        .ok_or_else(|| format!("unknown server: {:?}", app.server))?;

    validate(server, app)?;

    Ok(Target {
        config,
        config_path,
        app_name,
        app,
        server,
    })
}

fn find_app<'a>(config: &'a Config, app_names: &'a [String]) -> Result<(&'a str, &'a App), String> {
    let app_name = app_names.first().ok_or("application name is required")?;
    let app = config.apps.get(app_name).ok_or_else(|| {
        let available = if config.apps.is_empty() {
            "No applications configured".into()
        } else {
            let names = config.apps.keys().cloned().collect::<Vec<_>>().join(", ");
            format!("Available applications: {names}")
        };

        format!(
            "unknown application or command {app_name:?}. {available}. Available commands: apps, deploy, status, logs"
        )
    })?;

    if app_names.len() > 1 {
        return Err("expected exactly one application name".into());
    }

    Ok((app_name, app))
}

fn run_deployment(
    target: &Target,
    verbose: bool,
    json: bool,
    ignore_interrupted: bool,
) -> Result<Report, Box<dyn Error>> {
    let progress = match (verbose, json) {
        (false, _) => Progress::Hidden,
        (true, false) => Progress::Stdout,
        (true, true) => Progress::Stderr,
    };
    let log = create_log(target.app_name, progress)?;
    let mut output_start = None;
    let result = write_header(target, &log)
        .and_then(|()| log.len())
        .map_err(|error| format!("cannot write the output or the log: {error}").into())
        .and_then(|start| {
            output_start = Some(start);
            deploy(target, ignore_interrupted, &log)
        });
    let (outcome, message) = result.unwrap_or_else(|error| {
        (
            Outcome::ConfigError,
            format!("{error}. Nothing was started"),
        )
    });
    let mut report = Report::new(outcome, message);
    report.log_path = Some(log.path.to_string_lossy().into_owned());

    // Without --json a verbose run has already printed these lines.
    if json || !verbose {
        report.log_tail = output_start.and_then(|start| log.tail(start).ok());
    }

    // The result is known by now, a problem with the log must not hide it. A closed output is
    // not one, the file is written first.
    if let Err(error) = write_footer(&report, &log)
        && error.kind() != io::ErrorKind::BrokenPipe
    {
        report
            .message
            .push_str(&format!(". The log is incomplete: {error}"));
    }

    Ok(report)
}

fn write_header(target: &Target, mut output: &LogOutput) -> io::Result<()> {
    let Target {
        app_name,
        app,
        server,
        ..
    } = target;

    writeln!(output, "Log: {}", output.path.display())?;
    writeln!(output, "Started: {} (Unix seconds)", unix_seconds()?)?;
    writeln!(output, "Application: {app_name}")?;
    writeln!(
        output,
        "Server: {} ({}@{}:{})",
        app.server, server.user, server.host, server.port
    )?;
    writeln!(output, "Directory: {}", app.directory)?;

    if !matches!(output.progress, Progress::Hidden) {
        writeln!(
            output,
            "WARNING: the full command below may contain secrets."
        )?;
        writeln!(output, "Command: {}", app.command)?;
    }

    if server.identity_file.is_some() {
        writeln!(
            output,
            "WARNING: SSH may also try identity files from your SSH configuration."
        )?;
    }

    if let Some(at) = &app.at {
        writeln!(
            output,
            "Schedule: {at} (server timezone, next day if already passed)"
        )?;
        writeln!(
            output,
            "WARNING: scheduled commands need server-side credentials. Forwarded SSH agents are unavailable after disconnecting."
        )?;
        writeln!(output, "Connecting and submitting the scheduled job...")?;
    } else {
        writeln!(output, "Connecting and executing the command...")?;
    }

    output.flush()
}

fn write_footer(report: &Report, mut output: &LogOutput) -> io::Result<()> {
    let mut last_byte = *b"\n";

    if let Some(last) = output.len()?.checked_sub(1) {
        output.file.read_exact_at(&mut last_byte, last)?;
    }

    let separator = if last_byte == *b"\n" { "" } else { "\n" };
    let footer = format!(
        "{separator}{}: {}\nFinished: {} (Unix seconds)\n",
        report.result.label(),
        report.message,
        unix_seconds()?
    );

    // In one piece, because the log has to end with the result also when nobody reads the output.
    output.write_all(footer.as_bytes())?;
    output.flush()
}

fn unix_seconds() -> io::Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_secs())
        .map_err(io::Error::other)
}

fn validate(server: &Server, app: &App) -> Result<(), String> {
    for (name, value) in [
        ("host", server.host.as_str()),
        ("user", server.user.as_str()),
        ("server", app.server.as_str()),
        ("directory", app.directory.as_str()),
        ("command", app.command.as_str()),
        // Without a group there is nothing to check.
        ("group", app.group.as_deref().unwrap_or("none")),
    ] {
        if value.trim().is_empty() || value.contains('\0') {
            return Err(format!("{name} must be nonempty and contain no NUL bytes"));
        }
    }

    for (name, value) in [("host", &server.host), ("user", &server.user)] {
        if value.starts_with('-') || value.contains('@') || value.chars().any(char::is_whitespace) {
            return Err(format!(
                "{name} must not start with '-' or contain '@' or whitespace"
            ));
        }
    }

    if server.port == 0 {
        return Err("port must be between 1 and 65535".into());
    }

    if !app.directory.starts_with('/') {
        return Err("directory must be an absolute path on the server".into());
    }

    if let Some(identity) = &server.identity_file {
        if matches!(server.auth, Auth::Password) {
            return Err("identity_file is only supported with auth = \"key\"".into());
        }

        let identity_path = PathBuf::from(identity);

        if !identity_path.is_absolute() {
            return Err(
                "identity_file must be an absolute local path. Expand '~' to your home directory"
                    .into(),
            );
        }

        if identity.contains('%') || identity.contains("${") {
            return Err("identity_file must not contain SSH substitutions ('%' or '${'). Use a symlink with a plain path if needed".into());
        }

        if identity.contains('\0') || !identity_path.is_file() {
            return Err("identity_file must point to an existing local file".into());
        }
    }

    if let Some(at) = &app.at {
        let valid = at.len() == 5
            && at.bytes().enumerate().all(|(i, byte)| match i {
                2 => byte == b':',
                _ => byte.is_ascii_digit(),
            })
            && at[..2].parse::<u8>().is_ok_and(|hour| hour < 24)
            && at[3..].parse::<u8>().is_ok_and(|minute| minute < 60);

        if !valid {
            return Err(
                "at must use HH:MM (00:00-23:59) in the server timezone. Dates are not supported"
                    .into(),
            );
        }
    }

    Ok(())
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

/// Builds the command for the server from `remote.sh`.
///
/// For a deployment the script waits for a line on standard input before it starts the command.
/// Without that line nothing starts, so a connection lost earlier is safe to retry.
/// A one-way message from the server could get lost after the command has already started.
fn remote_command(action: &str, app_name: &str, app: &App, ignore_interrupted: bool) -> String {
    // Only a deployment needs the command, which may contain secrets.
    let (directory, command, at) = match action {
        "deploy" => (
            app.directory.as_str(),
            app.command.as_str(),
            app.at.as_deref().unwrap_or_default(),
        ),
        _ => ("", "", ""),
    };
    let values = [
        ("action", action),
        ("app", &server_name(app_name)),
        (
            "group",
            &server_name(app.group.as_deref().unwrap_or_default()),
        ),
        ("directory", directory),
        ("command", command),
        ("at", at),
        (
            "ignore_interrupted",
            if ignore_interrupted { "yes" } else { "" },
        ),
    ];
    let mut script: String = values
        .iter()
        .map(|(name, value)| format!("dr_{name}={}\n", shell_quote(value)))
        .collect();

    for line in include_str!("remote.sh").lines() {
        if !line.trim_start().starts_with('#') {
            script.push_str(line);
            script.push('\n');
        }
    }

    // Sent as one line and without the characters that a login shell can change inside single
    // quotes: the csh family does not accept line breaks and replaces !, fish joins \\.
    let mut line = String::new();

    for ch in script.chars() {
        match ch {
            '\\' => line.push_str("\\0134"),
            '\n' => line.push_str("\\n"),
            '!' => line.push_str("\\0041"),
            _ => line.push(ch),
        }
    }

    let start = format!(
        "dr_pending=; dr_script=$(printf %b {}); eval \"$dr_script\"",
        shell_quote(&line)
    );

    format!("/bin/sh -c {}", shell_quote(&start))
}

/// The name of an app or a group on the server, where it is a part of file names. It is
/// different for every name.
fn server_name(name: &str) -> String {
    name.bytes()
        .map(|byte| match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' => char::from(byte).to_string(),
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// Turns the result of `server_name` back into the name.
fn local_name(server_name: &str) -> String {
    let mut parts = server_name.split('%');
    let mut name = parts.next().unwrap_or_default().as_bytes().to_vec();

    for part in parts {
        let (code, rest) = part.split_at_checked(2).unwrap_or((part, ""));
        name.push(u8::from_str_radix(code, 16).unwrap_or(b'?'));
        name.extend(rest.bytes());
    }

    String::from_utf8_lossy(&name).into()
}

/// The deployment that is in the way of another one.
struct Blocker {
    // Busy or Interrupted.
    outcome: Outcome,
    started_at: u64,
    app_name: String,
}

impl Blocker {
    /// Reads a reason like `busy-<start>-<app>`. The other reasons have no dashes.
    fn parse(reason: &str) -> Option<Self> {
        let (kind, rest) = reason.split_once('-')?;
        let (started_at, app_name) = rest.split_once('-')?;

        Some(Blocker {
            outcome: match kind {
                "busy" => Outcome::Busy,
                "interrupted" => Outcome::Interrupted,
                _ => return None,
            },
            started_at: started_at.parse().ok()?,
            app_name: local_name(app_name),
        })
    }

    /// Why a deployment was refused at the time `now` of the server.
    fn message(&self, now: u64, target: &Target) -> String {
        let Blocker {
            started_at,
            app_name,
            ..
        } = self;
        let ago = time_ago(now.saturating_sub(*started_at));
        let same_group = if app_name == target.app_name {
            String::new()
        } else {
            format!(", and {} is in the same group", target.app_name)
        };

        if self.outcome == Outcome::Interrupted {
            return format!(
                "the last deployment of {app_name}, started {ago}, stopped before it saved a result{same_group}. Some of its steps may have run or may still be running. Nothing was started now. {}",
                self.advice(target)
            );
        }

        let next_step = match self.command_hint("status", target) {
            Some(command) => format!("Wait for its result: {command}"),
            None => format!(
                "{app_name} is not in your configuration for this server, so ask the person who deploys it or try again later"
            ),
        };

        format!(
            "a deployment of {app_name} is already running, it started {ago}{same_group}. Nothing was started now. {next_step}"
        )
    }

    /// What to do after an interrupted deployment before the next one.
    fn advice(&self, target: &Target) -> String {
        let check = match self.command_hint("logs", target) {
            Some(command) => format!("Check the server and the log: {command}"),
            None => format!(
                "Check the server with the person who deploys {}, because it is not in your configuration for this server",
                self.app_name
            ),
        };

        format!(
            "{check}. When a person has decided that the server is ready for a new deployment, use: {}",
            command_hint("deploy --ignore-interrupted", target)
        )
    }

    /// Nothing when this configuration does not have the app on the same server. Somebody else,
    /// with another configuration, has deployed it.
    fn command_hint(&self, command: &str, target: &Target) -> Option<String> {
        let app = target.config.apps.get(&self.app_name)?;
        let server = target.config.servers.get(&app.server)?;
        let is_same = server.host == target.server.host
            && server.port == target.server.port
            && server.user == target.server.user;

        is_same.then(|| {
            command_hint(
                command,
                &Target {
                    app_name: &self.app_name,
                    ..*target
                },
            )
        })
    }
}

/// The command to show in a message, ready to be copied.
fn command_hint(command: &str, target: &Target) -> String {
    let quote = |value: &str| {
        let is_simple = value
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.' | '/'));

        if is_simple {
            value.into()
        } else {
            shell_quote(value)
        }
    };
    let config = target.config_path.map_or_else(String::new, |path| {
        format!("--config {} ", quote(&path.to_string_lossy()))
    });
    let separator = if target.app_name.starts_with('-') {
        "-- "
    } else {
        ""
    };

    format!(
        "deployraft {config}{command} {separator}{}",
        quote(target.app_name)
    )
}

enum Stage {
    NotStarted,
    Refused(String),
    // With the time of the server.
    Blocked(Blocker, u64),
    Started,
    Interrupted,
    Finished(i32),
}

/// Reads what SSH and the remote script print on standard error, and lets the command start.
///
/// Returns how far the deployment got and what SSH printed before the start.
fn follow(
    mut messages: impl BufRead,
    mut remote_input: impl Write,
    mut output: &LogOutput,
) -> io::Result<(Stage, String)> {
    let mut stage = Stage::NotStarted;
    let mut connection_messages = String::new();
    let mut line = Vec::new();

    loop {
        line.clear();

        // shortcut: waits without a limit for the ready line when the server hides standard error,
        // add a time limit after the login when such servers have to be supported.
        // Losing these messages means the same as their end: the stage reached so far is final.
        if !matches!(messages.read_until(b'\n', &mut line), Ok(length) if length > 0) {
            return Ok((stage, connection_messages));
        }

        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end();

        // The remote shell may print its own text first, without a line break.
        match stage {
            Stage::NotStarted => {
                if text.ends_with(READY) {
                    if remote_input.write_all(b"start\n").is_ok() {
                        stage = Stage::Started;
                    }

                    continue;
                }

                if let Some((_, reason)) = text.rsplit_once(REFUSED) {
                    let (reason, now) = reason.split_once(' ').unwrap_or((reason, ""));

                    stage = match Blocker::parse(reason) {
                        Some(blocker) => Stage::Blocked(blocker, now.parse().unwrap_or_default()),
                        None => Stage::Refused(reason.into()),
                    };
                    continue;
                }

                connection_messages.push_str(text);
                connection_messages.push('\n');
                output.write_all(&line)?;
            }
            _ => {
                let status = text
                    .rsplit_once(FINISHED)
                    .and_then(|(_, status)| status.parse().ok());

                if let Some(status) = status {
                    stage = Stage::Finished(status);
                    continue;
                }

                if text.ends_with(INTERRUPTED) {
                    stage = Stage::Interrupted;
                    continue;
                }

                // Keep reading after a failed write, the result is still to come.
                let _ = output.write_all(&line);
            }
        }
    }
}

// Set when the user or a time limit ends the waiting, or when the output cannot be written.
static STOPPED_WAITING: AtomicBool = AtomicBool::new(false);
static SSH_PROCESS: AtomicI32 = AtomicI32::new(0);

static CTRL_C: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(signal: libc::c_int) {
    if signal == libc::SIGINT {
        CTRL_C.store(true, Ordering::SeqCst);
        // Pressed again, it ends the program at once, for example when nobody reads the output.
        // SAFETY: signal may be called in a signal handler.
        unsafe { libc::signal(libc::SIGINT, libc::SIG_DFL) };
    }

    stop_waiting();
}

/// Ends the program by the signal after Ctrl+C. A shell stops its loop or script only then,
/// otherwise it would go on to the next deployment.
fn end_after_ctrl_c() {
    if CTRL_C.load(Ordering::SeqCst) {
        // SAFETY: raise takes no pointers, and the handler has restored the default action.
        unsafe { libc::raise(libc::SIGINT) };
    }
}

/// Ends the connection. The deployment goes on without it.
fn stop_waiting() {
    STOPPED_WAITING.store(true, Ordering::SeqCst);
    let process = SSH_PROCESS.load(Ordering::SeqCst);

    if process > 0 {
        // SAFETY: kill takes no pointers and may be called in a signal handler. The process
        // is a child that has not been waited for, so the number still belongs to it.
        // SIGTERM lets ssh restore the terminal when it is asking for a password.
        unsafe { libc::kill(process, libc::SIGTERM) };
    }
}

/// Makes Ctrl+C, a closed terminal and a time limit end only the waiting, with a report.
fn handle_signals() {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler only uses atomic variables, kill and signal, which are safe there.
        unsafe {
            let handler = handle_signal as extern "C" fn(libc::c_int);

            // Stays ignored when it was, for example under nohup.
            if libc::signal(signal, handler as libc::sighandler_t) == libc::SIG_IGN {
                libc::signal(signal, libc::SIG_IGN);
            }
        }
    }
}

fn has_terminal() -> bool {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .is_ok()
}

fn cannot_start_ssh(error: &io::Error) -> String {
    format!("cannot start ssh: {error}. Check that OpenSSH is installed and on PATH")
}

/// Runs the deployment. An error means that the command did not start.
fn deploy(
    target: &Target,
    ignore_interrupted: bool,
    output: &LogOutput,
) -> Result<(Outcome, String), Box<dyn Error>> {
    let has_terminal = has_terminal();
    let mut ssh = ssh_command(target.server, has_terminal);
    let stdout = match output.progress {
        Progress::Hidden => Stdio::from(output.file.try_clone()?),
        _ => Stdio::piped(),
    };

    handle_signals();

    let mut child = ssh
        .arg("--")
        .arg(&target.server.host)
        .arg(remote_command(
            "deploy",
            target.app_name,
            target.app,
            ignore_interrupted,
        ))
        .stdin(Stdio::piped())
        .stdout(stdout)
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| cannot_start_ssh(&error))?;
    let remote_input = child.stdin.take().ok_or("cannot write to ssh")?;
    let messages = child.stderr.take().ok_or("cannot read from ssh")?;
    let command_output = child.stdout.take();

    SSH_PROCESS.store(child.id().cast_signed(), Ordering::SeqCst);

    if STOPPED_WAITING.load(Ordering::SeqCst) {
        stop_waiting();
    }

    let followed = thread::scope(|scope| {
        if let Some(mut command_output) = command_output {
            scope.spawn(move || {
                // shortcut: while the reader of a verbose output is stopped, a time limit does not
                // end the waiting, only a second Ctrl+C does, write without blocking when agents
                // or CI run into it.
                // An error means that nobody reads the output any more, as after Ctrl+C.
                if io::copy(&mut command_output, &mut &*output).is_err() {
                    stop_waiting();
                }
            });
        }

        follow(BufReader::new(messages), remote_input, output)
    });

    SSH_PROCESS.store(0, Ordering::SeqCst);

    let status = child.wait();
    let (stage, connection_messages) =
        followed.map_err(|error| format!("cannot write the output or the log: {error}"))?;

    Ok(interpret(
        &stage,
        &status,
        target,
        STOPPED_WAITING.load(Ordering::SeqCst),
        &connection_hint(&connection_messages, target.server, has_terminal),
    ))
}

fn show_status(target: &Target) -> Result<Report, Box<dyn Error>> {
    let mut log = Vec::new();

    let mut record = match read_record("status", target, |_, answer| answer.read_to_end(&mut log))?
    {
        Ok(record) => record,
        Err(report) => return Ok(report),
    };

    let (outcome, mut message) = describe(&record, target);

    if let Some(time) = record.blocked_at {
        message.push_str(&format!(
            ". A scheduled deployment of {} did not start {}, because this one was running",
            target.app_name,
            time_ago(record.now.saturating_sub(time))
        ));

        // After an interruption the server has to be checked first.
        if outcome != Outcome::Interrupted {
            message.push_str(&format!(". {SCHEDULE_AGAIN}"));
        }
    }

    let mut report = Report::new(outcome, message);

    // For deploy it means that the job was accepted, here that there is no result yet.
    if outcome == Outcome::Scheduled {
        report.exit_code = Outcome::Running.exit_code();
    }

    // Repeated without a look at the server, it would not start again.
    if Blocker::parse(&record.reason).is_some_and(|it| it.outcome == Outcome::Interrupted) {
        report.retry_safe = false;
    }

    // Until a deployment starts, its record has only the time when it was requested.
    if matches!(
        record.state.as_str(),
        "scheduled" | "overdue" | "not-started"
    ) {
        record.started_at = None;
        record.started = None;
    }

    report.log_tail = Some(last_lines(&log, log.len() as u64 >= LOG_TAIL_BYTES));
    report.record = Some(record);

    Ok(report)
}

fn print_logs(target: &Target) -> Result<Option<Report>, Box<dyn Error>> {
    let app_name = target.app_name;

    let mut is_closed = false;

    let result = read_record("logs", target, |record, answer| {
        if let Some(started) = &record.started {
            let (outcome, _) = describe(record, target);

            // On standard error, so that standard output contains only the log.
            writeln!(
                io::stderr(),
                "Deployment of {app_name} started {started}: {}\n",
                outcome.label()
            )?;
        }

        match io::copy(answer, &mut io::stdout()) {
            // Whoever reads the log has seen enough, for example head.
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
                is_closed = true;
                Ok(0)
            }
            result => result.map(|length| length as usize),
        }
    })?;

    if is_closed {
        return Ok(None);
    }

    Ok(match result {
        Ok(record) if record.state == "none" => Some(Report::new(
            Outcome::NoRecord,
            format!("the server has no log of a deployment of {app_name}"),
        )),
        Ok(_) => None,
        Err(report) => Some(report),
    })
}

/// Asks the server about the last deployment, which never changes anything there.
/// `read_log` gets the rest of the answer, the log.
fn read_record(
    action: &str,
    target: &Target,
    read_log: impl FnOnce(&Record, &mut dyn Read) -> io::Result<usize>,
) -> Result<Result<Record, Report>, Box<dyn Error>> {
    let server = target.server;
    let has_terminal = has_terminal();
    let mut child = ssh_command(server, has_terminal)
        .arg("--")
        .arg(&server.host)
        .arg(remote_command(action, target.app_name, target.app, false))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| cannot_start_ssh(&error))?;
    let mut answer = BufReader::new(child.stdout.take().ok_or("cannot read from ssh")?);
    let mut ssh_messages = child.stderr.take().ok_or("cannot read from ssh")?;
    let mut messages = Vec::new();

    let record = thread::scope(|scope| {
        scope.spawn(|| ssh_messages.read_to_end(&mut messages));

        let record = read_details(&mut answer)?;

        if let Some(record) = &record {
            read_log(record, &mut answer)?;
        }

        // Closes the output, so that ssh cannot wait for someone to read it.
        drop(answer);
        Ok::<_, io::Error>(record)
    })
    .map_err(|error| format!("cannot write the log: {error}"))?;

    let status = child.wait()?;
    let messages = String::from_utf8_lossy(&messages);

    if let (Some(record), true) = (record, status.success()) {
        return Ok(Ok(record));
    }

    let (outcome, message) = if status.code() == Some(255) {
        (
            Outcome::ConnectionFailed,
            format!(
                "cannot connect or log in to {}@{}:{}, or the connection was lost. The state of the deployment is not known{}",
                server.user,
                server.host,
                server.port,
                connection_hint(&messages, server, has_terminal)
            ),
        )
    } else {
        (
            Outcome::Unknown,
            format!(
                "the server did not answer the question about the deployment (ssh {status}). The account may be restricted to another command"
            ),
        )
    };
    let mut report = Report::new(outcome, message);
    // The deployment it asked for may be running.
    report.retry_safe = false;
    report.log_tail = Some(last_lines(messages.as_bytes(), false));

    Ok(Err(report))
}

/// Reads the answer up to the log. Returns nothing when it ends before the log.
fn read_details(answer: &mut impl BufRead) -> io::Result<Option<Record>> {
    let mut record = Record::default();
    let mut line = Vec::new();

    while answer.read_until(b'\n', &mut line)? > 0 {
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end();

        // The login shell may print its own text first, without a line break.
        if text.ends_with(LOG_START) {
            return Ok(Some(record));
        }

        if let Some((name, value)) = text
            .rsplit_once(DETAIL)
            .and_then(|(_, detail)| detail.split_once(' '))
        {
            record.set(name, value);
        }

        line.clear();
    }

    Ok(None)
}

fn describe(record: &Record, target: &Target) -> (Outcome, String) {
    let app_name = target.app_name;
    let directory = &target.app.directory;
    let logs = command_hint("logs", target);
    let ago = record
        .finished_at
        .or(record.started_at)
        .map(|time| time_ago(record.now.saturating_sub(time)))
        .unwrap_or_default();

    let blocker = Blocker::parse(&record.reason);

    match (record.state.as_str(), record.exit_status) {
        ("finished", Some(0)) => (
            Outcome::Success,
            format!("the last deployment of {app_name} succeeded {ago}"),
        ),
        ("finished", Some(status)) => (
            Outcome::CommandFailed,
            format!(
                "the last deployment of {app_name} failed {ago}, its command ended with exit status {status}. Some of its steps may have run, check the full log before running it again: {logs}"
            ),
        ),
        ("running", _) => (
            Outcome::Running,
            format!("the deployment of {app_name} is still running, it started {ago}"),
        ),
        ("interrupted", _) => (
            Outcome::Interrupted,
            format!(
                "the last deployment of {app_name}, started {ago}, stopped before it saved a result, for example because the server restarted or ends processes after a logout. Some of its steps may have run. Check the server and the full log before running it again: {logs}"
            ),
        ),
        ("scheduled", _) => (
            Outcome::Scheduled,
            format!("the deployment of {app_name} waits for its time"),
        ),
        // Not safe to schedule again, because the job starts late when the service is back.
        ("overdue", _) => (
            Outcome::Unknown,
            format!(
                "the deployment of {app_name} was to start at {} (server time), but it did not. Check on the server that the at service, atd, is running. The job can still start late, remove it with atrm before scheduling another one",
                record.reason
            ),
        ),
        ("not-started", _) => (
            Outcome::NotStarted,
            match record.reason.as_str() {
                "directory" => format!(
                    "the scheduled deployment of {app_name} did not start {ago}, because the directory {directory} could not be opened"
                ),
                "record" => format!(
                    "the scheduled deployment of {app_name} did not start {ago}, because its record could not be saved in the home directory of {} on the server. Check its permissions and the free disk space",
                    target.server.user
                ),
                "hardlink" => format!(
                    "the scheduled deployment of {app_name} did not start {ago}, because {}",
                    no_hard_link(target.server)
                ),
                "queue" => format!(
                    "the deployment of {app_name} scheduled {ago} did not start, because its job is no longer in the at queue of the server"
                ),
                _ => match blocker {
                    Some(blocker) if blocker.outcome == Outcome::Interrupted => format!(
                        "the scheduled deployment of {app_name} did not start {ago}, because the last deployment of {} was interrupted before it. {}",
                        blocker.app_name,
                        blocker.advice(target)
                    ),
                    Some(blocker) => format!(
                        "the scheduled deployment of {app_name} did not start {ago}, because a deployment of {} was running at that time. {SCHEDULE_AGAIN}",
                        blocker.app_name
                    ),
                    None => format!(
                        "the last deployment of {app_name} did not start {ago}, because the connection was lost before it"
                    ),
                },
            },
        ),
        ("none", _) => (
            Outcome::NoRecord,
            format!(
                "the server has no record of a deployment of {app_name}. Deployments run without deployraft or with an older version of it leave none, the next one will leave a record"
            ),
        ),
        _ => (
            Outcome::Unknown,
            "the server gave an answer that this version of deployraft does not understand".into(),
        ),
    }
}

fn no_hard_link(server: &Server) -> String {
    format!(
        "deployraft cannot create a hard link in the home directory of {} on the server, which it needs to stop two deployments from running at the same time. The file system may not support hard links, or the disk may be full",
        server.user
    )
}

fn time_ago(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds} s ago"),
        60..3600 => format!("{} min ago", seconds / 60),
        3600..172_800 => format!("{} h ago", seconds / 3600),
        _ => format!("{} days ago", seconds / 86400),
    }
}

fn connection_hint(messages: &str, server: &Server, has_terminal: bool) -> String {
    if messages.contains("REMOTE HOST IDENTIFICATION HAS CHANGED") {
        ". The server's host key has changed, which can mean an attack. Do not accept the new key before the server's administrator confirms it".into()
    } else if messages.contains("Host key verification failed") {
        format!(
            ". The server's host key is not confirmed yet. A person has to run \"ssh -p {} {}@{}\" once in a terminal, compare the key with the one from the server's administrator and confirm it",
            server.port, server.user, server.host
        )
    } else if messages.contains("Permission denied") && !has_terminal {
        ". SSH cannot ask for a password or a key passphrase without a terminal. Load the key into ssh-agent or run deployraft in a terminal".into()
    } else {
        String::new()
    }
}

fn interpret(
    stage: &Stage,
    status: &io::Result<ExitStatus>,
    target: &Target,
    stopped_waiting: bool,
    connection_hint: &str,
) -> (Outcome, String) {
    let Target { app, server, .. } = target;
    let check_status = command_hint("status", target);
    let ssh_failed = status
        .as_ref()
        .is_ok_and(|status| matches!(status.code(), None | Some(255)));
    let ssh_status = match status {
        Ok(status) => status.to_string(),
        Err(error) => error.to_string(),
    };

    match (stage, &app.at) {
        (Stage::Finished(0), None) => (Outcome::Success, "command completed".into()),
        (Stage::Finished(0), Some(_)) => (
            Outcome::Scheduled,
            format!("job accepted. Check its result later with: {check_status}"),
        ),
        (Stage::Finished(code), None) => (
            Outcome::CommandFailed,
            format!(
                "the command failed with exit status {code}. Some of its steps may have run, check the output before running it again"
            ),
        ),
        (Stage::Finished(code), Some(_)) => (
            Outcome::CommandFailed,
            format!(
                "the server did not accept the scheduled job, at ended with exit status {code}. Check the output and atq on the server before running it again"
            ),
        ),
        (Stage::Blocked(blocker, now), _) => (blocker.outcome, blocker.message(*now, target)),
        (Stage::Refused(reason), _) if reason == "at" => (
            Outcome::ConfigError,
            "at is not installed on the server. Nothing was started".into(),
        ),
        (Stage::Refused(reason), _) if reason == "syntax" => (
            Outcome::ConfigError,
            "the configured command has a syntax error, check its quotes and brackets. Nothing was started"
                .into(),
        ),
        (Stage::Refused(reason), _) if reason == "system" => (
            Outcome::ConfigError,
            "the account cannot read /proc on the server, for example because it is limited to a chroot. deployraft needs it to tell whether a deployment is running. Nothing was started"
                .into(),
        ),
        (Stage::Refused(reason), _) if reason == "hardlink" => (
            Outcome::ConfigError,
            format!("{}. Nothing was started", no_hard_link(server)),
        ),
        (Stage::Refused(reason), _) if reason == "record" => (
            Outcome::ConfigError,
            format!(
                "cannot save a record of the deployment in the home directory of {} on the server. Check its permissions and the free disk space. Nothing was started",
                server.user
            ),
        ),
        (Stage::Refused(_), _) => (
            Outcome::ConfigError,
            format!(
                "cannot open the directory {} on the server. Nothing was started",
                app.directory
            ),
        ),
        (Stage::NotStarted, _) if stopped_waiting => (
            Outcome::ConnectionFailed,
            "interrupted before the server was ready. The command was not started".into(),
        ),
        // shortcut: does not tell a lost connection to an account with a forced command from a
        // refused login, recognize a finished login when such accounts have to be supported.
        (Stage::NotStarted, _) if ssh_failed => (
            Outcome::ConnectionFailed,
            format!(
                "cannot connect or log in to {}@{}:{}. The command was not started{connection_hint}",
                server.user, server.host, server.port
            ),
        ),
        (Stage::NotStarted, _) => (
            Outcome::Unknown,
            format!(
                "the server closed the session without confirming the start of the command (ssh {ssh_status}). The account may be restricted to another command. Check the server before running it again"
            ),
        ),
        (Stage::Interrupted, _) => (
            Outcome::Unknown,
            format!(
                "the deployment stopped on the server before it saved a result. Some of its steps may have run. Check the server before running it again. Its record: {check_status}"
            ),
        ),
        (Stage::Started, Some(_)) => (
            Outcome::Unknown,
            format!(
                "the connection ended before the server confirmed the job. It may already be scheduled. Check it with: {check_status}"
            ),
        ),
        (Stage::Started, None) if stopped_waiting => (
            Outcome::Unknown,
            format!(
                "stopped waiting for the result. The deployment is still running on the server. Check it with: {check_status}"
            ),
        ),
        (Stage::Started, None) => (
            Outcome::Unknown,
            format!(
                "the connection ended before the result was known (ssh {ssh_status}). The deployment does not need it and may still be running. Check it with: {check_status}"
            ),
        ),
    }
}

fn ssh_command(server: &Server, has_terminal: bool) -> Command {
    let mut ssh = Command::new("ssh");
    ssh.args(["-T", "-p", &server.port.to_string(), "-l", &server.user]);
    ssh.args([
        "-S",
        "none",
        "-o",
        "ForkAfterAuthentication=no",
        "-o",
        "SessionType=default",
        "-o",
        "RemoteCommand=none",
        "-o",
        "StdinNull=no",
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "LogLevel=INFO",
        "-o",
        "LogVerbose=none",
        "-o",
        "ConnectTimeout=15",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=3",
        "-o",
        if has_terminal {
            "BatchMode=no"
        } else {
            "BatchMode=yes"
        },
    ]);

    if !has_terminal {
        // BatchMode does not reach the ssh of a jump host, which would open a desktop window.
        ssh.env("SSH_ASKPASS_REQUIRE", "never");
    }

    match server.auth {
        Auth::Password => {
            ssh.args([
                "-o",
                "PubkeyAuthentication=no",
                "-o",
                "PreferredAuthentications=keyboard-interactive,password",
                "-o",
                "PasswordAuthentication=yes",
                "-o",
                "KbdInteractiveAuthentication=yes",
            ]);
        }
        Auth::Key => {
            ssh.args([
                "-o",
                "PreferredAuthentications=publickey",
                "-o",
                "PubkeyAuthentication=yes",
            ]);

            if let Some(identity) = &server.identity_file {
                ssh.args(["-o", "IdentitiesOnly=yes", "-i", identity]);
            }
        }
    }

    ssh
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Arguments, String> {
        parse_arguments(args.iter().map(OsString::from))
    }

    #[test]
    fn selects_the_action() {
        let deploy = |name: &str| Action::Deploy(vec![name.into()]);

        for (args, expected) in [
            (vec!["api"], deploy("api")),
            (vec!["deploy", "api"], deploy("api")),
            (vec!["--", "api"], deploy("api")),
            (vec!["deploy", "--", "-api"], deploy("-api")),
            (vec!["my 'app'; $(id)"], deploy("my 'app'; $(id)")),
            (vec!["apps"], Action::Apps),
            (vec!["deploy", "apps"], deploy("apps")),
            (vec!["status", "api"], Action::Status(vec!["api".into()])),
            (
                vec!["logs", "--", "-api"],
                Action::Logs(vec!["-api".into()]),
            ),
            (vec!["deploy", "status"], deploy("status")),
            (
                vec!["status", "status"],
                Action::Status(vec!["status".into()]),
            ),
            (vec!["--", "apps"], deploy("apps")),
            (vec!["deploy", "deploy"], deploy("deploy")),
            (vec!["apps", "--help"], Action::Help),
        ] {
            assert_eq!(parse(&args).unwrap().action, expected, "{args:?}");
        }
    }

    #[test]
    fn accepts_options_around_the_command() {
        for args in [
            ["--config", "a.toml", "--verbose", "--json", "deploy", "api"],
            ["deploy", "--json", "--config", "a.toml", "--verbose", "api"],
            ["deploy", "api", "--verbose", "--config", "a.toml", "--json"],
        ] {
            let expected = Arguments {
                action: Action::Deploy(vec!["api".into()]),
                config_path: Some("a.toml".into()),
                verbose: true,
                json: true,
                ignore_interrupted: false,
            };

            assert_eq!(parse(&args).unwrap(), expected, "{args:?}");
        }
    }

    #[test]
    fn rejects_invalid_arguments() {
        for (args, expected) in [
            (vec![], "application name is required"),
            (vec!["deploy"], "application name is required"),
            (vec!["status"], "application name is required"),
            (vec!["logs", "api", "--json"], "logs prints only text"),
            (vec!["apps", "api"], "apps takes no arguments"),
            (vec!["apps", "--", "api"], "apps takes no arguments"),
            (vec!["apps", "--jsn"], "unknown option: --jsn"),
            (
                vec!["status", "api", "--ignore-interrupted"],
                "--ignore-interrupted works only with deploy",
            ),
        ] {
            let error = parse(&args).unwrap_err();

            assert!(error.starts_with(expected), "{args:?}: {error}");
        }
    }

    fn config() -> Config {
        toml::from_str(
            r#"
            [apps.api]
            server = "missing"
            directory = "/srv/api"
            command = "SECRET=1 make"
            at = "02:00"
            "#,
        )
        .unwrap()
    }

    #[test]
    fn deploys_only_a_single_known_app() {
        for (args, expected) in [
            (vec!["api"], Ok("api")),
            (vec!["aps"], Err("unknown application or command \"aps\"")),
            (
                vec!["deplyo", "api"],
                Err("unknown application or command \"deplyo\""),
            ),
            (
                vec!["api", "apps"],
                Err("expected exactly one application name"),
            ),
            (
                vec!["deploy", "api", "api"],
                Err("expected exactly one application name"),
            ),
        ] {
            let Action::Deploy(names) = parse(&args).unwrap().action else {
                panic!("{args:?} is not a deployment");
            };
            let config = config();

            match (find_app(&config, &names), expected) {
                (Ok((name, _)), Ok(expected)) => assert_eq!(name, expected),
                (Err(error), Err(expected)) => assert!(error.starts_with(expected), "{error}"),
                (result, _) => panic!("{args:?}: {:?}", result.map(|(name, _)| name)),
            }
        }
    }

    #[test]
    fn keeps_only_the_last_lines_of_long_output() {
        let output: String = (1..=60).map(|line| format!("line {line}\n")).collect();
        let tail = last_lines(output.as_bytes(), false);

        assert!(tail.starts_with("line 11\n"), "{tail}");
        assert!(tail.ends_with("line 60"), "{tail}");
        assert_eq!(last_lines(b"cut off\nwhole\n", true), "whole");
        assert_eq!(last_lines(b"one long line", true), "one long line");
        assert_eq!(last_lines(b"", false), "");
    }

    // The shells used in tests do not show these problems, so only the script and the setting
    // can be checked.
    #[test]
    fn keeps_the_protections_that_depend_on_the_environment() {
        let server = Server {
            host: "example.com".into(),
            port: 22,
            user: "deploy".into(),
            auth: Auth::Key,
            identity_file: None,
        };

        let app = config().apps.remove("api").unwrap();
        let command = remote_command("deploy", "api", &app, false);
        // Older bash prints the text of a killed command.
        assert!(command.contains("3<&-; } 2>/dev/null"), "{command}");
        // Older dash and BusyBox run the command instead of checking it.
        assert!(!command.contains("-n -c"), "{command}");
        // The csh family does not accept line breaks inside quotes and replaces ! there, and
        // fish joins two backslashes.
        assert!(!command.contains(['\n', '!']), "{command}");
        assert!(!command.contains("\\\\"), "{command}");
        // A check needs no command, which may contain secrets.
        assert!(!remote_command("status", "api", &app, false).contains("SECRET"));

        let asks_in_a_window = |has_terminal| {
            !ssh_command(&server, has_terminal)
                .get_envs()
                .any(|(name, value)| {
                    name == "SSH_ASKPASS_REQUIRE" && value.is_some_and(|value| value == "never")
                })
        };
        assert!(asks_in_a_window(true));
        assert!(!asks_in_a_window(false));

        let denied = "deploy@example.com: Permission denied (publickey).";
        assert!(connection_hint(denied, &server, false).contains("ssh-agent"));
        assert_eq!(connection_hint(denied, &server, true), "");
    }

    #[test]
    fn keeps_app_names_apart_and_ready_to_copy() {
        assert_eq!(server_name("My-app_1"), "My-app_1");
        assert_eq!(server_name("../a b"), "%2E%2E%2Fa%20b");

        for name in ["My-app_1", "../a b", "100%", "sklep żółty"] {
            assert_eq!(local_name(&server_name(name)), name);
        }

        let config: Config = toml::from_str(
            r#"
            [servers.test]
            host = "example.com"
            user = "deploy"
            auth = "key"
            [apps]
            api = { server = "test", directory = "/srv/api", command = "make" }
            "-a b" = { server = "test", directory = "/srv/api", command = "make" }
            elsewhere = { server = "other", directory = "/srv/api", command = "make" }
            [servers.other]
            host = "other.example.com"
            user = "deploy"
            auth = "key"
            "#,
        )
        .unwrap();
        let hint = |app_name: &str, config_path: Option<&str>| {
            let names = [app_name.to_string()];
            let target = find_target(&config, config_path.map(Path::new), &names).unwrap();
            command_hint("status", &target)
        };

        assert_eq!(hint("api", None), "deployraft status api");
        assert_eq!(hint("-a b", None), "deployraft status -- '-a b'");
        assert_eq!(
            hint("api", Some("./my config.toml")),
            "deployraft --config './my config.toml' status api"
        );

        // Another person may deploy an app of the group that this configuration does not have.
        let names = ["api".to_string()];
        let target = find_target(&config, None, &names).unwrap();

        for (blocker, next_step) in [
            ("busy-60--a%20b", "result: deployraft status -- '-a b'"),
            ("busy-60-elsewhere", "ask the person who deploys it"),
            ("busy-60-unknown", "ask the person who deploys it"),
            ("interrupted-60-api", "the log: deployraft logs api."),
            ("interrupted-60-unknown", "person who deploys unknown,"),
        ] {
            let message = Blocker::parse(blocker).unwrap().message(180, &target);

            assert!(message.contains(next_step), "{message}");
            assert!(message.contains("started 2 min ago"), "{message}");
        }
    }

    #[test]
    fn lists_apps_without_their_commands() {
        let list = |config: &Config| {
            let mut output = Vec::new();
            list_apps(config, Path::new("/config.toml"), &mut output).unwrap();
            String::from_utf8(output).unwrap()
        };

        assert_eq!(
            list(&config()),
            "APP  SERVER   DIRECTORY\n\
             api  missing  /srv/api  (deploy schedules it for 02:00 server time)\n"
        );
        assert_eq!(
            list(&toml::from_str("").unwrap()),
            "No applications configured. Add one to /config.toml\n"
        );
        assert_eq!(
            serde_json::to_string(&app_list(&config())).unwrap(),
            r#"{"apps":[{"name":"api","server":"missing","directory":"/srv/api","at":"02:00"}]}"#
        );
    }
}
