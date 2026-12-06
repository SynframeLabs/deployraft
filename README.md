# deployraft

Run a deployment command on a server with one word. Describe your servers and apps once in a TOML file, then `deployraft website` connects over SSH, changes to the app's directory and runs its command, now or at a scheduled time.

```text
$ deployraft website        # pull and rebuild the site now
$ deployraft api-nightly    # queue the API deploy for 02:00 server time
```

No agent on the server: it only needs SSH, `/bin/sh` and, for scheduling, `at`.

## Installation

Requires Rust and local OpenSSH. Runs on Linux and macOS, deploys to Linux servers.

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

## Usage

```sh
deployraft website                  # run quietly, details go to the log
deployraft --verbose website        # also print progress and remote output
deployraft --config ./deploy.toml website
```

The exit status is zero on success and nonzero on failure, so deployraft works in scripts and CI.

Commands run with `/bin/sh` in the app directory, without a terminal or standard input:

- **Chain steps with `&&`.** Only the exit status of the whole command counts, so `a; b` reports success when `a` fails and `b` succeeds.
- **No interactive prompts.** Commands that ask for input, including `sudo` with a password, will not work. Use `sudo -n` with a NOPASSWD rule if you need it.
- **Keep secrets out of commands.** Commands appear in process lists and, with `--verbose`, in the log.
- **Retry with care.** If the connection drops mid-run, the command may already have finished on the server. Check before running it again.

## Scheduling

With `at = "HH:MM"`, deployraft submits the command to the server's `at` queue instead of running it. The job runs once, today or tomorrow if that time has already passed, in the server's timezone. The server's confirmation, including the chosen date, is saved in the log.

- deployraft only confirms that the job was queued, it does not wait for the result. Running the same app again queues another job.
- The job runs after you disconnect, so a forwarded SSH agent is gone by then. A `git pull` needs a deploy key on the server.
- Inspect or cancel queued jobs on the server with `atq` and `atrm`.

## Logs

Each run writes a log to `~/.local/state/deployraft/logs` (or `$XDG_STATE_HOME/deployraft/logs`): the app, server, directory, start and end time, SSH output and the result, `SUCCESS`, `FAILURE` or `SCHEDULED`. Log files are readable only by you and are kept until you delete them.

## License

[Apache License 2.0](LICENSE). Created by [Synframe Labs](https://synframe.eu).
