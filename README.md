# deployraft

Run a deployment command on a server with one word. Describe your servers and apps once in a TOML file, then `deployraft website` connects over SSH, changes to the app's directory and runs its command, now or at a scheduled time.

```text
$ deployraft apps             # list the configured apps, nothing is run
$ deployraft website          # pull and rebuild the site now
$ deployraft status website   # is it still running, how did it end
$ deployraft api-nightly      # queue the API deploy for 02:00 server time
```

A deployment goes on when the connection is lost, and its result and log wait for you on the server. A second one of the same app cannot start in the meantime.

No agent on the server: it only needs SSH, `/bin/sh`, `/proc`, a home directory the account can write to, with support for hard links, and, for scheduling, `at`.

## Installation

Requires Rust and local OpenSSH. Runs on Linux, deploys to Linux servers.

```sh
cargo install deployraft
```

Make sure `~/.cargo/bin` is on your `PATH`. A short alias helps: `alias dr=deployraft`.

## Configuration

Put the configuration in `~/.config/deployraft/config.toml` (or `$XDG_CONFIG_HOME/deployraft/config.toml`), or pass another file with `--config PATH`.

```toml
[servers.production]
host = "example.com"
user = "deploy"
auth = "key"

[servers.staging]
host = "staging.example.com"
port = 2222
user = "deploy"
auth = "password"

# Static site: pull and rebuild
[apps.website]
server = "production"
directory = "/srv/website"
command = "git pull --ff-only && npm ci && npm run build"

# Laravel API, deployed at night when traffic is low
[apps.api-nightly]
server = "production"
directory = "/srv/api"
command = "git pull --ff-only && composer install --no-dev && php artisan migrate --force"
at = "02:00"

# Docker Compose stack on staging
[apps.preview]
server = "staging"
directory = "/srv/preview"
command = "git pull --ff-only && docker compose up -d --build"

# Nightly database dump, kept in the app directory
[apps.db-backup]
server = "production"
directory = "/srv/api"
command = "mkdir -p backups && pg_dump app | gzip > backups/$(date +%F).sql.gz"
at = "03:30"
```

| Field | Meaning |
| --- | --- |
| `host`, `user` | SSH host and account, required |
| `port` | SSH port, default `22` |
| `auth` | `key` for SSH keys or the agent, `password` to be prompted by SSH |
| `identity_file` | Extra private key for `auth = "key"`, absolute path |
| `server` | Name of a server entry |
| `directory` | Absolute path on the server where the command runs |
| `command` | Shell command to run, required |
| `at` | Schedule the command at `HH:MM` server time instead of running it now |
| `group` | Any name. Apps with the same `group`, server and account are never deployed at the same time, for example because they share a directory |

Passwords are never stored. SSH asks for them, and for key passphrases, in the terminal. Host keys are verified by OpenSSH as usual.

Without a terminal, for example in CI or when run by a coding agent, SSH never asks, also not in a desktop window. A missing password, passphrase or host key confirmation then ends the run at once and nothing starts. Load the key into `ssh-agent` and connect to a new server once in a terminal to confirm its key.

## Usage

```sh
deployraft apps                     # list the configured apps
deployraft deploy website           # run quietly, details go to the log
deployraft website                  # short form of the line above
deployraft --verbose deploy website # also print progress and remote output
deployraft status website           # show whether it is running and how it ended
deployraft logs website             # print the full log of the last deployment
deployraft deploy website --json    # print the result as JSON
deployraft --config ./deploy.toml deploy website
```

| Command | What it does | Changes the server |
| --- | --- | --- |
| `apps` | Lists each app with its server, directory and schedule. It does not connect to the server or show the command, which may contain secrets. | No |
| `status APP` | Shows the last deployment: whether it is running, its result, start, end and commit. | No |
| `logs APP` | Prints the full log of the last deployment that started, also while it is running. | No |
| `deploy APP`, `APP` | Runs the app's command, or schedules it when the app has `at`. | Yes |

If an app has the same name as a command, for example `status`, deploy it with `deployraft deploy status`. In scripts, cron jobs and CI always use `deployraft deploy APP`, because a later version may add a command with the same name as your app.

When a deployment fails, deployraft prints the reason, the last lines of the output and the path of the full log. In CI these lines end up in the job's log, so keep secrets out of the output of your commands.

The exit status tells scripts and CI what happened. `status` uses the same numbers for the last deployment:

| Exit status | Meaning | Is it safe to run it again? |
| --- | --- | --- |
| `0` | The command succeeded, or `deploy` scheduled the job. | It would run or schedule it again. |
| `1` | The command failed, `at` did not accept the job, or `status` found a deployment that did not start. | Check the output first, some steps may have run. |
| `2` | Wrong arguments or configuration, a syntax error in the command, no such directory, no `at` or no place for the record on the server, or a local problem, for example with the log. `deploy` started nothing. | After `deploy` yes, when the problem is fixed. |
| `3` | deployraft could not connect or log in, or was stopped before that. `deploy` started nothing. | After `deploy` yes. |
| `4` | Unknown: deployraft stopped waiting, the deployment was interrupted on the server or a scheduled job is late. `deploy` also ends with it, without starting anything, when the last deployment was interrupted. For `status` also: the server has no record of a deployment. | Not before checking `deployraft status`, the command may still be running. |
| `5` | `status`: the deployment is running or waits for its time. `deploy`: another deployment of the app or its group is running, nothing was started. | Wait for the result of the one that is running. After that yes. |

Any other exit status, or no JSON with `--json`, means that deployraft itself was interrupted. After Ctrl+C it is `130`, so that a loop in a shell does not go on to the next deployment. Treat it like `4`.

The command starts only after deployraft and the server confirm the connection to each other, so a connection lost before that never leaves a deployment running.

### When the connection is lost

The deployment runs on the server and does not need the connection. After Ctrl+C, a closed terminal or a broken connection it goes on, and `deployraft status website` shows its state:

```text
$ deployraft status website
SUCCESS: the last deployment of website succeeded 5 min ago
Started: 2026-12-29 18:03:12 CET
Finished: 2026-12-29 18:06:20 CET
Commit: 1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b
```

| State | Meaning |
| --- | --- |
| `RUNNING` | The command is still running. |
| `SUCCESS`, `FAILURE` | The command ended, with this result. |
| `INTERRUPTED` | The deployment stopped before it saved a result, for example because the server restarted. Some steps may have run, check the server. |
| `SCHEDULED` | The job waits in the `at` queue. |
| `NOT STARTED` | The connection was lost just before the start, or the scheduled job was removed from the queue, could not open the directory, could not save its record or its lock, or found another deployment running or interrupted. |
| `NO RECORD` | The server knows no deployment of this app, for example before the first one with this version of deployraft. |
| `UNKNOWN` | The time of a scheduled job has passed, but it did not start. Check that the `at` service, `atd`, is running. |

- **Ctrl+C does not stop a deployment.** To stop it, end its processes on the server. It then counts as interrupted, or as failed when its command ended first.
- **A forwarded SSH agent is gone after a disconnection.** A later `git pull` then fails, use a deploy key on the server.
- **`INTERRUPTED` after every disconnection** means that the server ends all processes of a user who logs out, `KillUserProcesses=yes` in systemd. Ask its administrator to add your account to `KillExcludeUsers=` in `/etc/systemd/logind.conf`, for example `KillExcludeUsers=root deploy`, and to restart `systemd-logind`. Until then stay connected or schedule the deployment.

### One deployment at a time

While a deployment of an app is running, another one of the same app is refused and nothing starts:

```text
$ deployraft deploy website
BUSY: a deployment of website is already running, it started 2 min ago. Nothing was started now. Wait for its result: deployraft status website
```

Apps that must not be deployed at the same time, for example because they share a directory or a database, can have the same `group`:

```toml
[apps.website]
server = "production"
directory = "/srv/website"
command = "git pull --ff-only && npm ci && npm run build"
group = "website"

[apps.website-content]
server = "production"
directory = "/srv/website"
command = "git pull --ff-only"
group = "website"
```

- **An interrupted deployment stops the next ones,** also those of its group, because nobody knows which of its steps have run. Check the server and `deployraft logs website`, then use `deployraft deploy website --ignore-interrupted` once.
- **A failed one does not.** Its command has ended, and the log says how.
- **This works per server and SSH account.** Deployments with another account, without deployraft or with a version of it that does not know `group` are not noticed, so everyone should update it.
- **Everyone needs the same `group`.** It is a part of your configuration file, so a colleague whose file does not have it is stopped only by a deployment of the same app.

### Commands on the server

Commands run with `/bin/sh` in the app directory, without a terminal or standard input:

- **Chain steps with `&&`.** Only the exit status of the whole command counts, so `a; b` reports success when `a` fails and `b` succeeds.
- **No interactive prompts.** Commands that ask for input, including `sudo` with a password, will not work. Use `sudo -n` with a NOPASSWD rule if you need it.
- **The whole command must be valid from the start.** The server checks its syntax before running it. Put a command that first turns on special shell syntax, for example with `shopt -s extglob`, in a script on the server.
- **Redirect the output of background processes,** for example `server >/dev/null 2>&1 &`. deployraft does not wait for them, and what they print later still goes to the log of this deployment.
- **No accounts restricted to another command.** If the server replaces the command, for example with `command="..."` in `authorized_keys`, deployraft cannot confirm the result and does not know whether the replacement ran, even when it reports that your command was not started.
- **Nothing on the server may take over the session.** The account's startup files must not read standard input, and standard error must stay separate from standard output. Otherwise deployraft waits without an end and the command does not start.
- **Keep secrets out of commands.** Commands appear in process lists and, with `--verbose`, in the log. Some shells also quote a command in their error messages, for example when one of its steps is killed, and deployraft shows these messages.

## JSON output

With `--json`, standard output contains exactly one JSON object, also when the arguments or the configuration are wrong. When you add `--verbose`, progress goes to standard error.

```json
{
  "result": "command_failed",
  "retry_safe": false,
  "message": "the command failed with exit status 1. Some of its steps may have run, check the output before running it again",
  "log_path": "/home/you/.local/state/deployraft/logs/website-1767052800-000000000-4242.log",
  "log_tail": "npm error code ENOSPC"
}
```

| Field | Meaning |
| --- | --- |
| `result` | `success`, `scheduled`, `command_failed`, `config_error`, `connection_failed`, `unknown`, `busy` when another deployment is running, or `interrupted` when the last one was interrupted. `status` never gives `busy` and adds `running`, `not_started` and `no_record`. The exit status matches it, as in the table above. |
| `retry_safe` | `true` only when the command certainly did not start and nothing has to be checked first. With `busy` wait until the other deployment ends. After a failed `status` or `logs` it is always `false`, because the deployment may be running. |
| `message` | The result in words, with a hint what to do. |
| `log_path` | The log on your computer, or `null` when there is none, as always for `status`. After a lost connection the full log is only on the server. |
| `log_tail` | The last 50 lines printed by SSH and the command, at most 16 KB, or `null`. |

`deployraft status APP --json` adds these fields when the server has answered, each `null` when it is not known. A failed check leaves them out:

| Field | Meaning |
| --- | --- |
| `started_at`, `finished_at` | Start and end in Unix seconds, by the clock of the server. |
| `exit_status` | The exit status of the command. |
| `commit` | The commit in the app directory after the command ended, when it is a git repository. |
| `scheduled_for` | The date of the next scheduled job, as `at` prints it, in the server's timezone. A date in the past means that the job is late and can still start. |

`logs` prints only text. `deployraft apps --json` prints `{"apps": [...]}`, each with `name`, `server`, `directory` and `at`, which is `null` when the app is not scheduled. A problem with the configuration is reported in the format above.

## AI agents

A coding agent that runs deployraft in your terminal can check things on its own and still ask you before every deployment. In the agent's permission settings, allow only the commands that do not change the server, `deployraft apps`, `deployraft status` and `deployraft logs`, and let it ask about everything else.

- **Do not allow `deployraft` or `deployraft --json` as a whole, and do not only block `deployraft deploy`.** The short form `deployraft website` deploys too.
- **Tell the agent to put `--json` after the command,** as in `deployraft apps --json`, so that the permission still matches. It then sees what happened, the last lines of the output and whether it may run the deployment again.
- **A time limit of the agent does not stop a deployment.** Tell the agent to use `deployraft status APP --json` until the exit status is not `5`, and never to deploy again because the first run took too long.
- **`--ignore-interrupted` is a decision for a person.** Tell the agent to ask you before using it, also when it may deploy on its own.
- **The agent sees what your commands print.** `status` and `logs` show it the output of the deployment, so keep secrets out of it.
- **This prevents mistakes, not misuse.** An agent that can use your SSH key can connect to the server without deployraft.

## Scheduling

With `at = "HH:MM"`, deployraft submits the command to the server's `at` queue instead of running it. The job runs once, today or tomorrow if that time has already passed, in the server's timezone. The server's confirmation, including the chosen date, is saved in the log.

- `deploy` only confirms that the job was queued. `deployraft status APP` shows the planned date and later the result, `deployraft logs APP` the log. Running the same app again queues another job.
- A job does not wait. When another deployment of the app or its group is running at that time, or the last one was interrupted, the job does not start, also not later, and `deployraft status APP` says why. Give the apps of one group times that are far enough apart.
- A job queued by a version of deployraft without `status` leaves no record.
- The output goes to the record, so `at` does not send it by mail.
- The job runs after you disconnect, so a forwarded SSH agent is gone by then. A `git pull` needs a deploy key on the server.
- Inspect or cancel queued jobs on the server with `atq` and `atrm`.

## Logs

The server keeps a record of each deployment in `~/.local/state/deployraft/deployments` of the SSH account: the start and end time, the commit, the result and the full output of the command. The last 50 records of each app are kept.

- Only this account can read the records, because the output may contain confidential data.
- Records belong to the name of the app and the SSH account. Everyone who deploys an app under the same name with the same account sees the same records, so give different apps different names.
- A deployment does not start when its record cannot be saved, for example on a full disk.

Next to the records, in `~/.local/state/deployraft/locks`, the server keeps who deployed last, so that two deployments cannot overlap. There is nothing to clean up there, also after a restart of the server.

On your computer each deployment writes a log to `~/.local/state/deployraft/logs` (or `$XDG_STATE_HOME/deployraft/logs`): the app, server, directory, start and end time, SSH output and the result. It ends where the connection ended, the log on the server is complete. These files are readable only by you and are kept until you delete them.

## License

[Apache License 2.0](LICENSE). Created by [Synframe Labs](https://synframe.eu).
