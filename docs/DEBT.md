# Known limits

Limits left in the code on purpose, each marked there with a `shortcut:` comment.

- `src/main.rs`, `interpret`: a connection lost during a forced command of the account is reported as a failed login, which is safe to retry, although the forced command may have run. Recognize a finished login when such accounts have to be supported.
- `src/main.rs`, `follow`: there is no time limit on the ready line, so deployraft waits forever when the server joins standard error with standard output or reads standard input before the command. Add a limit after the login when such servers have to be supported.
