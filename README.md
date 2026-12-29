# deployraft

Run a deployment command on a server with one word. Describe your servers and apps once in a TOML file, then `deployraft website` connects over SSH, changes to the app's directory and runs its command, now or at a scheduled time.

```text
$ deployraft apps           # list the configured apps, nothing is run
$ deployraft website        # pull and rebuild the site now
$ deployraft api-nightly    # queue the API deploy for 02:00 server time
```

No agent on the server: it only needs SSH, `/bin/sh` and, for scheduling, `at`.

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

Passwords are never stored. SSH asks for them, and for key passphrases, in the terminal. Host keys are verified by OpenSSH as usual.

Without a terminal, for example in CI or when run by a coding agent, SSH never asks, also not in a desktop window. A missing password, passphrase or host key confirmation then ends the run at once and nothing starts. Load the key into `ssh-agent` and connect to a new server once in a terminal to confirm its key.

## Usage

```sh
deployraft apps                     # list the configured apps
deployraft deploy website           # run quietly, details go to the log
deployraft website                  # short form of the line above
deployraft --verbose deploy website # also print progress and remote output
deployraft deploy website --json    # print the result as JSON
deployraft --config ./deploy.toml deploy website
```

| Command | What it does | Changes the server |
| --- | --- | --- |
| `apps` | Lists each app with its server, directory and schedule. It does not connect to the server or show the command, which may contain secrets. | No |
| `deploy APP`, `APP` | Runs the app's command, or schedules it when the app has `at`. | Yes |

If an app has the same name as a command, for example `apps`, deploy it with `deployraft deploy apps`. In scripts, cron jobs and CI always use `deployraft deploy APP`, because a later version may add a command with the same name as your app.

When a deployment fails, deployraft prints the reason, the last lines of the output and the path of the full log. In CI these lines end up in the job's log, so keep secrets out of the output of your commands.

The exit status tells scripts and CI what happened:

| Exit status | Meaning | Is it safe to run it again? |
| --- | --- | --- |
| `0` | The command succeeded, or the job was scheduled. | It would run or schedule it again. |
| `1` | The command failed, or `at` did not accept the job. | Check the output first, some steps may have run. |
| `2` | Nothing started: wrong arguments or configuration, a syntax error in the command, no such directory or no `at` on the server, or a local problem, for example with the log. | Yes, after fixing the problem. |
| `3` | Nothing started: deployraft could not connect or log in. | Yes. |
| `4` | Unknown: the connection ended before the result was known. | Not before checking the server, the command may still be running. |

Any other exit status, or no JSON with `--json`, means that deployraft itself was interrupted, for example by a time limit or Ctrl+C. Treat it like `4`.

The command starts only after deployraft and the server confirm the connection to each other, so a connection lost before that never leaves a deployment running.

Commands run with `/bin/sh` in the app directory, without a terminal or standard input:

- **Chain steps with `&&`.** Only the exit status of the whole command counts, so `a; b` reports success when `a` fails and `b` succeeds.
- **No interactive prompts.** Commands that ask for input, including `sudo` with a password, will not work. Use `sudo -n` with a NOPASSWD rule if you need it.
- **The whole command must be valid from the start.** The server checks its syntax before running it. Put a command that first turns on special shell syntax, for example with `shopt -s extglob`, in a script on the server.
- **Redirect the output of background processes,** for example `server >/dev/null 2>&1 &`. Otherwise deployraft waits until they end.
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
| `result` | `success`, `scheduled`, `command_failed`, `config_error`, `connection_failed` or `unknown`. The exit status matches it, as in the table above. |
| `retry_safe` | `true` only when the command certainly did not start. |
| `message` | The result in words, with a hint what to do. |
| `log_path` | The full log, or `null` when the problem was found before creating it. |
| `log_tail` | The last 50 lines printed by SSH and the command, at most 16 KB, or `null`. |

`deployraft apps --json` prints `{"apps": [...]}`, each with `name`, `server`, `directory` and `at`, which is `null` when the app is not scheduled. A problem with the configuration is reported in the format above.

## AI agents

A coding agent that runs deployraft in your terminal can check things on its own and still ask you before every deployment. In the agent's permission settings, allow only the commands that do not change the server, now `deployraft apps`, and let it ask about everything else.

- **Do not allow `deployraft` or `deployraft --json` as a whole, and do not only block `deployraft deploy`.** The short form `deployraft website` deploys too.
- **Tell the agent to put `--json` after the command,** as in `deployraft apps --json`, so that the permission still matches. It then sees what happened, the last lines of the output and whether it may run the deployment again.
- **This prevents mistakes, not misuse.** An agent that can use your SSH key can connect to the server without deployraft.

## Scheduling

With `at = "HH:MM"`, deployraft submits the command to the server's `at` queue instead of running it. The job runs once, today or tomorrow if that time has already passed, in the server's timezone. The server's confirmation, including the chosen date, is saved in the log.

- deployraft only confirms that the job was queued, it does not wait for the result. Running the same app again queues another job.
- The job runs after you disconnect, so a forwarded SSH agent is gone by then. A `git pull` needs a deploy key on the server.
- Inspect or cancel queued jobs on the server with `atq` and `atrm`.

## Logs

Each deployment writes a log to `~/.local/state/deployraft/logs` (or `$XDG_STATE_HOME/deployraft/logs`): the app, server, directory, start and end time, SSH output and the result, `SUCCESS`, `FAILURE` or `SCHEDULED`. Log files are readable only by you and are kept until you delete them.

## License

[Apache License 2.0](LICENSE). Created by [Synframe Labs](https://synframe.eu).
