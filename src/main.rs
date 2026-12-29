use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

const HELP: &str = "Deployraft - run a deployment over SSH

Usage: deployraft [OPTIONS] COMMAND

Commands that only read:
  apps           List the configured applications, without connecting to a server

Commands that change the server:
  deploy APP     Run or schedule the deployment of APP
  APP            Short form of deploy APP

Options:
  --config PATH  Configuration file (default: ~/.config/deployraft/config.toml)
  --verbose      Print progress, output and the full command (may expose secrets)
  --json         Print the result as one JSON object, progress goes to standard error
  --             End options and commands, the next argument is APP
  -h, --help     Show this help

Exit status:
  0  The command succeeded, or the job was scheduled
  1  The command failed, some of its steps may have run
  2  Nothing started, fix the arguments, configuration or setup first
  3  Nothing started, cannot connect or log in to the server
  4  Unknown result, check the server before running it again
  Any other status means that deployraft was interrupted, treat it like 4

An absolute XDG_CONFIG_HOME overrides ~/.config.
";

// The remote script prints these lines on standard error. The deployment command cannot,
// because its own standard error goes to standard output.
const READY: &str = "deployraft: ready";
const REFUSED: &str = "deployraft: refused ";
const FINISHED: &str = "deployraft: finished ";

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
}

#[derive(Debug, PartialEq)]
struct Arguments {
    action: Action,
    config_path: Option<PathBuf>,
    verbose: bool,
    json: bool,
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
}

impl Outcome {
    fn exit_code(self) -> u8 {
        match self {
            Outcome::Success | Outcome::Scheduled => 0,
            Outcome::CommandFailed => 1,
            Outcome::ConfigError => 2,
            Outcome::ConnectionFailed => 3,
            Outcome::Unknown => 4,
        }
    }

    /// True only when the deployment command certainly did not start.
    fn retry_safe(self) -> bool {
        matches!(self, Outcome::ConfigError | Outcome::ConnectionFailed)
    }
}

#[derive(Serialize)]
struct Report {
    result: Outcome,
    retry_safe: bool,
    message: String,
    log_path: Option<String>,
    log_tail: Option<String>,
}

impl Report {
    fn new(result: Outcome, message: String) -> Self {
        Report {
            result,
            retry_safe: result.retry_safe(),
            message,
            log_path: None,
            log_tail: None,
        }
    }

    fn print(&self, json: bool) -> io::Result<()> {
        if json {
            return print_json(self);
        }

        if self.result.exit_code() == 0 {
            return Ok(());
        }

        let mut stderr = io::stderr().lock();
        writeln!(stderr, "FAILURE: {}", self.message)?;

        if let Some(tail) = self.log_tail.as_ref().filter(|tail| !tail.is_empty()) {
            writeln!(stderr, "\nLast lines of the output:\n{tail}")?;
        }

        if let Some(path) = &self.log_path {
            writeln!(stderr, "\nFull log: {path}")?;
        }

        Ok(())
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

    let report = match run(args) {
        Ok(Some(report)) => report,
        Ok(None) => return ExitCode::SUCCESS,
        // Every error returned here happens before the deployment command can start.
        Err(error) => Report::new(Outcome::ConfigError, error.to_string()),
    };

    // The exit status still tells the result when nobody reads the output any more.
    let _ = report.print(json);

    ExitCode::from(report.result.exit_code())
}

fn parse_arguments(args: impl IntoIterator<Item = OsString>) -> Result<Arguments, String> {
    let mut args = args.into_iter();
    let mut command = None;
    let mut app_names = Vec::new();
    let mut config_path = None;
    let mut verbose = false;
    let mut json = false;
    let mut parse_options = true;

    while let Some(arg) = args.next() {
        if parse_options && (arg == "-h" || arg == "--help") {
            return Ok(Arguments {
                action: Action::Help,
                config_path,
                verbose,
                json,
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
        } else if parse_options && arg.to_string_lossy().starts_with('-') {
            return Err(format!("unknown option: {}", arg.to_string_lossy()));
        } else if parse_options
            && command.is_none()
            && app_names.is_empty()
            && (arg == "apps" || arg == "deploy")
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

    let action = if command.is_some_and(|command| command == "apps") {
        Action::Apps
    } else if app_names.is_empty() {
        return Err(format!("application name is required\n\n{HELP}"));
    } else {
        Action::Deploy(app_names)
    };

    Ok(Arguments {
        action,
        config_path,
        verbose,
        json,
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

    let config_path = match arguments.config_path {
        Some(path) => path,
        None => default_config_path()?,
    };
    let config = load_config(&config_path)?;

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
            run_deployment(&app_names, &config, arguments.verbose, arguments.json).map(Some)
        }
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
            "unknown application or command {app_name:?}. {available}. Available commands: apps, deploy"
        )
    })?;

    if app_names.len() > 1 {
        return Err("expected exactly one application name".into());
    }

    Ok((app_name, app))
}

fn run_deployment(
    app_names: &[String],
    config: &Config,
    verbose: bool,
    json: bool,
) -> Result<Report, Box<dyn Error>> {
    let (app_name, app) = find_app(config, app_names)?;
    let server = config
        .servers
        .get(&app.server)
        .ok_or_else(|| format!("unknown server: {:?}", app.server))?;

    validate(server, app)?;

    let progress = match (verbose, json) {
        (false, _) => Progress::Hidden,
        (true, false) => Progress::Stdout,
        (true, true) => Progress::Stderr,
    };
    let log = create_log(app_name, progress)?;
    let mut output_start = None;
    let result = write_header(app_name, server, app, &log)
        .and_then(|()| log.len())
        .map_err(|error| format!("cannot write the output or the log: {error}").into())
        .and_then(|start| {
            output_start = Some(start);
            deploy(server, app, &log)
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

    // The result is known by now, a problem with the log must not hide it.
    if let Err(error) = write_footer(&report, &log) {
        report
            .message
            .push_str(&format!(". The log is incomplete: {error}"));
    }

    Ok(report)
}

fn write_header(
    app_name: &str,
    server: &Server,
    app: &App,
    mut output: &LogOutput,
) -> io::Result<()> {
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
    let label = match report.result {
        Outcome::Success => "SUCCESS",
        Outcome::Scheduled => "SCHEDULED",
        _ => "FAILURE",
    };
    let mut last_byte = *b"\n";

    if let Some(last) = output.len()?.checked_sub(1) {
        output.file.read_exact_at(&mut last_byte, last)?;
    }

    if last_byte != *b"\n" {
        writeln!(output)?;
    }

    writeln!(output, "{label}: {}", report.message)?;
    writeln!(output, "Finished: {} (Unix seconds)", unix_seconds()?)?;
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

/// Builds the script that waits for a line on standard input before it starts the command.
///
/// Without that line nothing starts, so a connection lost earlier is safe to retry.
/// A one-way message from the server could get lost after the command has already started.
fn remote_script(app: &App) -> String {
    let directory = shell_quote(&app.directory);
    let command = shell_quote(&app.command);
    let refuse = |reason: &str| format!("{{ echo '{REFUSED}{reason}' >&2; exit 1; }}");
    // Read from standard input, because older dash and BusyBox ignore -n together with -c and run
    // the command. The shell's own message is hidden, because bash quotes the command, which may
    // contain secrets.
    let check_syntax = format!(
        "printf '%s\\n' {command} | /bin/sh -n 2>/dev/null || {}",
        refuse("syntax")
    );

    let (check, run) = match &app.at {
        None => (
            format!("cd -- {directory} || {}", refuse("directory")),
            format!("/bin/sh -c {command} </dev/null 2>&1"),
        ),
        Some(at) => {
            let job = format!("cd -- {directory} && exec /bin/sh -c {command}");

            (
                format!(
                    "command -v at >/dev/null || {}; (cd -- {directory}) || {}",
                    refuse("at"),
                    refuse("directory")
                ),
                format!(
                    "printf '%s\\n' {} | at -v {} 2>&1",
                    shell_quote(&job),
                    shell_quote(at)
                ),
            )
        }
    };

    // Kept on one line, because not every login shell accepts line breaks inside quotes.
    // The group hides what the waiting shell says itself: older bash prints the whole command,
    // which may contain secrets, when a signal kills it.
    format!(
        "{check}; {check_syntax}; echo '{READY}' >&2; read -r start || exit 1; {{ {run}; }} 2>/dev/null; echo \"{FINISHED}$?\" >&2"
    )
}

#[derive(Debug, PartialEq)]
enum Stage {
    NotStarted,
    Refused(String),
    Started,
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
                    stage = Stage::Refused(reason.into());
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

                // Keep reading after a failed write, the result is still to come.
                let _ = output.write_all(&line);
            }
        }
    }
}

/// Runs the deployment. An error means that the command did not start.
fn deploy(
    server: &Server,
    app: &App,
    output: &LogOutput,
) -> Result<(Outcome, String), Box<dyn Error>> {
    let has_terminal = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .is_ok();
    let mut ssh = ssh_command(server, has_terminal);
    let stdout = match output.progress {
        Progress::Hidden => Stdio::from(output.file.try_clone()?),
        _ => Stdio::piped(),
    };
    let mut child = ssh
        .arg("--")
        .arg(&server.host)
        .arg(format!("/bin/sh -c {}", shell_quote(&remote_script(app))))
        .stdin(Stdio::piped())
        .stdout(stdout)
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            format!("cannot start ssh: {error}. Check that OpenSSH is installed and on PATH")
        })?;
    let remote_input = child.stdin.take().ok_or("cannot write to ssh")?;
    let messages = child.stderr.take().ok_or("cannot read from ssh")?;
    let command_output = child.stdout.take();

    let followed = thread::scope(|scope| {
        if let Some(mut command_output) = command_output {
            // A failed write closes the pipe, which can stop the command when it prints more.
            scope.spawn(move || io::copy(&mut command_output, &mut &*output));
        }

        follow(BufReader::new(messages), remote_input, output)
    });
    let status = child.wait();
    let (stage, connection_messages) =
        followed.map_err(|error| format!("cannot write the output or the log: {error}"))?;

    Ok(interpret(
        &stage,
        &status,
        server,
        app,
        &connection_hint(&connection_messages, server, has_terminal),
    ))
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
    server: &Server,
    app: &App,
    connection_hint: &str,
) -> (Outcome, String) {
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
            "job accepted. Future command output and failures are not monitored".into(),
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
        (Stage::Refused(reason), _) if reason == "at" => (
            Outcome::ConfigError,
            "at is not installed on the server. Nothing was started".into(),
        ),
        (Stage::Refused(reason), _) if reason == "syntax" => (
            Outcome::ConfigError,
            "the configured command has a syntax error, check its quotes and brackets. Nothing was started"
                .into(),
        ),
        (Stage::Refused(_), _) => (
            Outcome::ConfigError,
            format!(
                "cannot open the directory {} on the server. Nothing was started",
                app.directory
            ),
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
        (Stage::Started, None) => (
            Outcome::Unknown,
            format!(
                "the connection ended before the result was known (ssh {ssh_status}). The command may still be running or may have finished. Check the server before running it again"
            ),
        ),
        (Stage::Started, Some(_)) => (
            Outcome::Unknown,
            format!(
                "the connection ended before the result was known (ssh {ssh_status}). The job may already be queued. Check atq on the server before running it again"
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
            };

            assert_eq!(parse(&args).unwrap(), expected, "{args:?}");
        }
    }

    #[test]
    fn rejects_invalid_arguments() {
        for (args, expected) in [
            (vec![], "application name is required"),
            (vec!["deploy"], "application name is required"),
            (vec!["apps", "api"], "apps takes no arguments"),
            (vec!["apps", "--", "api"], "apps takes no arguments"),
            (vec!["apps", "--jsn"], "unknown option: --jsn"),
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
        let mut app = config().apps.remove("api").unwrap();
        let server = Server {
            host: "example.com".into(),
            port: 22,
            user: "deploy".into(),
            auth: Auth::Key,
            identity_file: None,
        };

        for at in [app.at.take(), None] {
            app.at = at;
            let script = remote_script(&app);
            // Older bash prints the text of a killed command.
            assert!(script.contains("2>&1; } 2>/dev/null;"), "{script}");
            // Older dash and BusyBox run the command instead of checking it.
            assert!(!script.contains("-n -c"), "{script}");
        }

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
