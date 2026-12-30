# Deployraft

A command-line tool that runs deployment commands on servers over SSH, now or at a scheduled time. `README.md` describes how it behaves for its users.

Everything in this repository and on its GitHub is in English: code, documentation, commits, pull requests, reviews and comments.

## Checks

CI runs these on Linux:

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
cargo package --locked
```

Check `src/remote.sh` with `shellcheck -s sh -e SC2154 src/remote.sh`.

Before committing, run `cargo package --locked --allow-dirty --target-dir target/package-check`. It refuses uncommitted changes without `--allow-dirty`, and in the shared target directory it makes later `cargo test` runs use an outdated program.

Never test with your own configuration, because an app name alone starts a deployment. Use `cargo run -- --config <test file> ...`.

## Rules

Safety:

- Values from the configuration and the command line are passed to `ssh` as separate arguments and to the remote shell in single quotes. None of them can become another command or an SSH option. The only text run as a command is one the user configured to be run.
- Commands that only check something, now `apps`, `status` and `logs`, never run the deployment command and never change anything on the server. Users give AI agents standing permission to run these commands.
- `apps`, the command that lists the configured apps, never runs the deployment command and does not connect to the server.
- The deployment command may contain secrets. Print it only with `--verbose`, together with the warning. Logs and other records of a deployment are readable only by their owner.
- Host keys are verified by OpenSSH. Do not weaken or bypass this.

Results:

- An unknown or interrupted result is never reported as success, and the message never suggests simply running the deployment again.
- A deployment does not depend on the connection. Losing it, Ctrl+C or a closed output ends only the waiting, and the result is saved on the server.
- "Running" comes from a live process, never only from a saved record.
- Deployments of one app, and of the apps in one group, never overlap, also when two start at the same moment. After an interrupted one the next starts only with `--ignore-interrupted`.
- Deployraft never repeats a deployment command on its own.
- A nonzero exit status always means that the deployment is not confirmed as successful.
- A retry is called safe only when the deployment command certainly did not start. A failed check never calls it safe.
- Machine-readable output is one valid document on standard output. Progress and warnings then go to standard error, and text from the server cannot break the format.

For features deployraft does not have yet:

- A restriction of access is enforced on the server, not only by the local configuration.

The pull request that adds such a feature moves its rule to the lists above.

Compatibility:

- `deployraft APP` keeps deploying the app, and existing configuration files keep working. A change that breaks a command, option, configuration field or documented exit status is marked with `!` in the commit and described in the pull request.
- The server needs only SSH, `/bin/sh` and `/proc` on Linux, and `at` for scheduling. The remote script, `src/remote.sh`, uses POSIX shell, not bash. A new version has to read the records of the older ones. A feature that needs more is optional and says what is missing before the deployment starts.
- The tool itself runs on Linux.

Code:

- Prefer the standard library. A new dependency needs a reason in the pull request.
- Argument parsing, validation, building the remote script and interpreting results need tests, including quotes, spaces and shell metacharacters in values. A bug fix needs a test that fails without it.
- Update `README.md`, the help text and `deployraft.example.toml` together with the behavior they describe.
- Mark a known limit left in the code with `shortcut: <the limit>, <when to upgrade>` and add a line to `docs/DEBT.md`.

## Pull requests

- Use the template from `.github/PULL_REQUEST_TEMPLATE.md`. The description has to be clear without access to any private issue tracker.
- A change outside the subject of the pull request is fine when the description lists it.

## Review priorities

- P1: a value from the configuration or the command line runs as an extra command or SSH option, a secret is printed without `--verbose` or readable by other users, or host key verification is weakened.
- P2: success reported for a failed or unknown deployment, a deployment run twice or started by a command that only checks, or a breaking change the description does not mention.
- A pull request that adds or changes one of the features deployraft did not have when these rules were written, that is machine-readable output, a lock and a restriction of access: breaking its rule is P2, and a restriction of access that can be bypassed is P1.
- P3: a missing test required above, behavior broken with a plain `/bin/sh`, or an unneeded dependency.
- P4: an outdated README, help text or example configuration.
