# Known limits

Limits left in the code on purpose, each marked there with a `shortcut:` comment.

- `src/main.rs`, `interpret`: a connection lost during a forced command of the account is reported as a failed login, which is safe to retry, although the forced command may have run. Recognize a finished login when such accounts have to be supported.
- `src/main.rs`, `follow`: there is no time limit on the ready line, so deployraft waits forever when the server joins standard error with standard output or reads standard input before the command. Add a limit after the login when such servers have to be supported.
- `src/remote.sh`, `dr_inspect`: a deployment counts as interrupted when the shell that waits for its command is gone, although the command may have outlived it, for example after `kill -9` of that shell. Check the whole process group when that happens.
- `src/remote.sh`, `dr_inspect`: a waiting job whose number cannot be read from the answer of `at` counts as waiting for up to 25 hours also after it left the queue. Read the number in another way when a server with a different `at` has to be supported.
- `src/remote.sh`, `dr_create`: records are ordered by the clock of the server, so after the clock was set back `status` and `logs` can show an older deployment. Number the records when that happens.
- `src/main.rs`, `deploy`: with `--verbose`, a time limit does not end deployraft while the program that reads its output has stopped reading without closing it, only a second Ctrl+C does. The deployment itself is not affected. Write without blocking when agents or CI run into it.
