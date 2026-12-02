# Stopping processes on a shared host

Several builds' agents and the kernel's verify commands run side by side on
one host. A name or pattern kill matches every process with that name, so it
also stops other builds' work. The victim's verify check records an ordinary
failed attempt and spends verify budget, and nothing in its output tells the
kill apart from a real failure.

## Rule

Stop only processes your session started, by the PID or process group you
recorded when you started them.

## Forbidden

- `pkill`, `pkill -f`, `killall`, `kill $(pgrep …)`.
- Any selection by command name or pattern, including names that look like
  yours: `tsc`, `node`, `bun`, browsers, dev servers.

## Recipes

| Need | Do |
|---|---|
| Stop a background command | `cmd & pid=$!` when starting it, then `kill "$pid"` |
| Stop a process tree | `setsid cmd & pid=$!`, then `kill -TERM -- -"$pid"` |
| Bound a command's runtime | `timeout 300 cmd`, or the harness's own background-task stop |
| The PID was lost | Leave the process; it ends with the session's teardown. Never hunt for it by name. |

**Not yours:** the kernel's verify check commands and every other session's
processes, whatever their names.

## Reading a signal-killed verify report

A check command that dies from a signal names the signal on the first line
of its `verify-report:<step>` artifact, and its metadata carries `signal` and
`runnerShutdown`.

- `runnerShutdown: false` — the runner's own shutdown was not in effect, so
  another process sent the signal. Rerun the check before changing code, and
  record it with `ab observe` if it recurs.
- `runnerShutdown: true` — the runner stopped the check during its own
  shutdown. That is an orderly stop: not a failure, not counted, and the step
  reruns after relaunch.
