# Known limits

Limits left in the code on purpose, each marked there with a `shortcut:` comment.

- `src/main.rs`, `interpret`: a connection lost during a forced command of the account is reported as a failed login, which is safe to retry, although the forced command may have run. Recognize a finished login when such accounts have to be supported.
- `src/main.rs`, `follow`: there is no time limit on the ready line, so deployraft waits forever when the server joins standard error with standard output or reads standard input before the command. Add a limit after the login when such servers have to be supported.
- `src/remote.sh`, `dr_inspect`: a deployment counts as interrupted when the shell that waits for its command is gone, although the command may have outlived it, for example after `kill -9` of that shell. With `--ignore-interrupted` another deployment can then start next to it. Check the whole process group when that happens.
- `src/remote.sh`, `dr_take`: when the home directory on the server does not support hard links, every deployment is refused with the message about a record that cannot be saved. Take the number of the lock in another way when such a server has to be supported.
- `src/remote.sh`, before `deployraft: ready`: when the network fails in the moment between that line and its answer, the deployment has not started, but it blocks the next ones until the server notices the lost connection, which can take hours. End the wait after a minute when that blocks somebody.
- `src/remote.sh`, `dr_inspect`: a waiting job whose number cannot be read from the answer of `at` counts as waiting for up to 25 hours also after it left the queue. Read the number in another way when a server with a different `at` has to be supported.
- `src/main.rs`, `deploy`: with `--verbose`, a time limit does not end deployraft while the program that reads its output has stopped reading without closing it, only a second Ctrl+C does. The deployment itself is not affected. Write without blocking when agents or CI run into it.
