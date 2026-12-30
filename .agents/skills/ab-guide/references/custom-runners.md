<!-- Vendored from Autobuild and three-way merged on upgrade. Put repository policy in "## Repository Customizations" at the end of ../SKILL.md; change this file only to deliberately change a default. -->

# Custom Runners

Run any agent CLI as an Autobuild role without changing core: point a role at your own executable (`cmd:`) or shell command (`sh:`).
The adapter takes the prompt on stdin, runs the agent, and exits.
Optionally it prints `ab_event` JSON lines that give Mission Control live tool calls, token telemetry and interrupted-turn resume.

## When to Use It

- The agent CLI is not built in (`claude`, `codex`, `agy`), e.g. Pi, OpenCode or Gemini CLI.
- A built-in needs a wrapper: extra setup, a proxy, logging.
- Tests and demos need a deterministic fake agent.

The interactive Director (`ab director`) supports built-in CLIs only.
Use a custom runner for the reactive Director (`mode = "reactive"`) or any other role.

## Config Forms

| Form | Runs | Resume |
|---|---|---|
| `cmd:<path>` | `<path> <args...>` | never |
| `cmd+resume:<path>` | `<path> <args...>` | interrupted turns resume |
| `sh:<cmd>` | `sh -lc <cmd> sh <args...>` (args are `$1..$N`) | never |
| `sh+resume:<cmd>` | `sh -lc <cmd> sh <args...>` | interrupted turns resume |

```toml
[roles.default]
runner = "cmd+resume:/usr/local/bin/ab-pi-runner"
model = "<provider>/<id>"            # passed as AB_MODEL
args = ["--thinking", "low"]         # passed as argv[1..]
```

```toml
[director]
mode = "reactive"
runner = "sh:exec my-agent --headless"
```

Per role, per build or per job (`--ttl` is required repo-wide, optional with `--build`):

```sh
ab runner override coder --runner cmd+resume:/usr/local/bin/ab-pi-runner --model <provider>/<id> --ttl 2h --reason "<text>"
ab runner override --build <slug> lead --runner cmd+resume:/usr/local/bin/ab-pi-runner --model <provider>/<id>
ab spawn coder --prompt "<assignment>" --runner cmd+resume:/usr/local/bin/ab-pi-runner --model <provider>/<id>
```

An override that switches the runner never inherits `model` or `args` (a repo-wide override never inherits them at all): pass `--model`, or the adapter runs Pi's default model with `AB_MODEL` unset.

### Paths

- `cmd:` takes an absolute path, or a bare name found on `PATH` (Autobuild prepends the directory of `ab`).
- Avoid a relative path with `/` (`cmd:scripts/x`): Linux resolves it against the build worktree, macOS against the directory `ab up` runs in.
  It also fails in a worktree when the script is uncommitted or only configured in `.autobuild/local.toml`.
- For a script kept in the repository, go through `sh:` and `AB_REPO_ROOT` (the main checkout):

```toml
[roles.default]
runner = 'sh+resume:exec "$AB_REPO_ROOT/scripts/ab-pi-runner" "$@"'
```

`exec` keeps signals direct; `"$@"` forwards the configured `args`.

## Process Contract

| Aspect | Contract |
|---|---|
| stdin | The full UTF-8 turn prompt, then EOF. |
| cwd | The build worktree (repository root for the Director). |
| Exit code | `0` = succeeded; anything else = failed. |
| stdout | Plain text, or `ab_event` lines (below); both land in the transcript. |
| stderr | Kept in the transcript; shown in failure notices. |
| Timeout / cancel | SIGTERM to the whole process group, a grace period, then SIGKILL. |

Exit `0` is success, so the adapter must turn the wrapped CLI's in-stream failures (an errored or aborted final response, an auth error reported as an event) into a non-zero exit.
Otherwise a failed turn reads as succeeded: wakes complete, cursors advance, and Director failover and resume retries are skipped.

Environment (set on every turn, stale values removed):

| Variable | Value |
|---|---|
| `AB_ACTOR`, `AB_ROLE`, `AB_TURN_ID`, `AB_REPO_ROOT` | Turn identity and the main repository root. |
| `AB_BUILD`, `AB_BUILD_BRANCH`, `AB_TARGET_BRANCH` | Build-scoped turns only. |
| `AB_MODEL` | The role's `model`; unset when none is configured. |
| `AB_RUNNER` | The effective runner spec, after overrides and Director failover. |
| `AB_RESUME_SESSION_ID`, `AB_RESUME_FROM_TURN_ID` | Resumed turns only (see Resume). |

Built-in runners never see `AB_MODEL` or `AB_RUNNER`; they get the model as a flag.

## `ab_event` Lines

A stdout line that is a JSON object with a string `ab_event` is decoded into a structured event.

| `ab_event` | Required | Optional | Effect |
|---|---|---|---|
| `init` | `session_id` (non-empty) | `model` | Records the native session ID mid-turn, for resume. |
| `text` | `text` | `delta` (bool) | Assistant output. |
| `tool_use` | `name` | `input` (any JSON), `id`, `summary` | Live tool call; Mission Control shows `summary` (derived from `name` + `input` when omitted). |
| `tool_result` | none | `name`, `id`, `output`, `is_error`, `exit_code`, `duration_ms` | Tool outcome; a non-string `output` is stored as JSON text. |
| `usage` | one of `input_tokens`, `output_tokens`, `cached_tokens`, `total_tokens` | `final` (bool) | Token telemetry. |

```sh
printf '%s\n' '{"ab_event":"init","session_id":"sess-123"}'
printf '%s\n' '{"ab_event":"tool_use","name":"bash","id":"c1","input":{"command":"ls"},"summary":"ls"}'
printf '%s\n' '{"ab_event":"tool_result","name":"bash","id":"c1","output":"README.md","duration_ms":12}'
printf '%s\n' '{"ab_event":"text","text":"Done."}'
printf '%s\n' '{"ab_event":"usage","input_tokens":1200,"output_tokens":80,"cached_tokens":900}'
```

- **Usage:** usage events are increments and are summed. A `"final": true` event is the authoritative cumulative total and replaces the sum. A missing `total_tokens` is filled in as input + output. Counts are non-negative integers.
- **`null`** counts as absent.
- **Fallback:** invalid JSON, an unknown `ab_event`, a missing required field, or any wrong-typed field (including optional ones such as `delta` or `duration_ms`) keeps the whole line as plain text. Nothing is dropped and nothing fails the turn.
- **Legacy marker:** a plain `ab-session-id: <id>` line still records the session ID.

## Resume

A turn Autobuild interrupts (shutdown, lease loss, timeout) can continue its native session on the next run.

1. Use `cmd+resume:` or `sh+resume:`, and print `init` with the native session ID.
2. The resumed turn gets `AB_RESUME_SESSION_ID` (the ID you reported) and `AB_RESUME_FROM_TURN_ID`, plus a short continuation prompt on stdin instead of the full prompt.
3. Pass the ID to the CLI's resume flag.
   A non-zero exit counts as a rejected resume: Autobuild retries once with a fresh turn and the full prompt.

Resume happens only when the runner and model are unchanged, the worktree still exists, `[runtime] resume_interrupted` is on, and the chain of consecutive resumes is under `max_resume_chain` (see `config.md`).

## Minimal `sh:` Example

```toml
[roles.default]
runner = 'sh:cat > /dev/null; echo "would run $AB_ROLE with ${AB_MODEL:-default model}"'
```

## Reference Adapter: Pi

A complete adapter for the [Pi coding agent](https://pi.dev) in `--mode json`.
Copy it to `scripts/ab-pi-runner`, make it executable, commit it, and configure:

```toml
[roles.default]
runner = 'sh+resume:exec "$AB_REPO_ROOT/scripts/ab-pi-runner" "$@"'
model = "<provider>/<id>"
```

Installed outside the repository, use `runner = "cmd+resume:/usr/local/bin/ab-pi-runner"`, or `cmd+resume:ab-pi-runner` when it is on `PATH`.

It maps Pi events to `ab_event` lines:

| Pi record | `ab_event` |
|---|---|
| `session` header | `init` |
| `tool_execution_start` / `tool_execution_end` | `tool_use` / `tool_result` |
| assistant `message_end` | `text` and `usage` (per message, summed) |
| non-JSON line | echoed as plain text |

**Pi gotcha:** `pi --mode json` exits `0` even when the final response errored or was aborted.
The adapter checks the latest assistant `stopReason` (`error` or `aborted`), `agent_settled.aborted`, and whether any assistant reply arrived, and exits `1` otherwise.
Only the latest message counts, so an error that Pi's auto-retry recovered is still success.
Pi compaction usage is not counted.

```python
#!/usr/bin/env python3
"""Autobuild custom runner adapter for the Pi coding agent (`pi --mode json`).

Configure it as `runner = "cmd+resume:/abs/path/pi-runner"` (or through `sh+resume:`).
Autobuild writes the turn prompt to stdin and sets AB_MODEL and, on a resumed
turn, AB_RESUME_SESSION_ID. This script runs pi, translates its JSONL stream into
`ab_event` lines on stdout, and exits non-zero when the turn did not succeed.
"""

import json
import os
import subprocess
import sys

# Stop reasons that mean the final assistant response failed.
FAILED_STOPS = ("error", "aborted")


def emit(event, **fields):
    record = {"ab_event": event}
    record.update({k: v for k, v in fields.items() if v is not None})
    print(json.dumps(record), flush=True)


def text_parts(content):
    if not isinstance(content, list):
        return ""
    return "".join(
        part["text"]
        for part in content
        if isinstance(part, dict)
        and part.get("type") == "text"
        and isinstance(part.get("text"), str)
    )


def is_number(value):
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def tool_summary(args):
    if isinstance(args, dict):
        for key in ("command", "path", "file_path"):
            if isinstance(args.get(key), str):
                return args[key]
    return None


def main():
    cmd = ["pi", "--mode", "json"]
    if os.environ.get("AB_MODEL"):
        cmd += ["--model", os.environ["AB_MODEL"]]
    if os.environ.get("AB_RESUME_SESSION_ID"):
        cmd += ["--session", os.environ["AB_RESUME_SESSION_ID"]]
    cmd += sys.argv[1:]  # the role's configured `args`

    try:
        # stdin is inherited: pi reads the prompt straight from Autobuild.
        proc = subprocess.Popen(cmd, stdin=None, stdout=subprocess.PIPE)
    except FileNotFoundError:
        print("pi-runner: `pi` was not found on PATH", file=sys.stderr)
        return 127

    last_stop = None  # stopReason of the latest assistant message
    last_error = None
    settled_aborted = False

    # Pi frames records with LF only; split on bytes, not on Unicode line breaks.
    for raw in proc.stdout:
        line = raw.rstrip(b"\n").rstrip(b"\r").decode("utf-8", "replace")
        try:
            record = json.loads(line)
        except ValueError:
            print(line, flush=True)  # not JSON: Autobuild keeps it as raw output
            continue
        if not isinstance(record, dict):
            continue
        kind = record.get("type")

        if kind == "session" and isinstance(record.get("id"), str):
            emit("init", session_id=record["id"])
        elif kind == "tool_execution_start":
            args = record.get("args")
            emit(
                "tool_use",
                name=record.get("toolName") or "tool",
                id=record.get("toolCallId"),
                input=args,
                summary=tool_summary(args),
            )
        elif kind == "tool_execution_end":
            result = record.get("result")
            content = result.get("content") if isinstance(result, dict) else None
            duration = record.get("durationMs")
            emit(
                "tool_result",
                name=record.get("toolName"),
                id=record.get("toolCallId"),
                output=text_parts(content),
                is_error=bool(record.get("isError")),
                duration_ms=round(duration) if is_number(duration) else None,
            )
        elif kind == "message_end":
            message = record.get("message")
            if not isinstance(message, dict) or message.get("role") != "assistant":
                continue
            text = text_parts(message.get("content"))
            if text:
                emit("text", text=text)
            usage = message.get("usage")
            if isinstance(usage, dict):
                counts = {
                    "input_tokens": usage.get("input"),
                    "output_tokens": usage.get("output"),
                    "cached_tokens": usage.get("cacheRead"),
                    "total_tokens": usage.get("totalTokens"),
                }
                counts = {k: round(v) for k, v in counts.items() if is_number(v)}
                if counts:
                    emit("usage", **counts)
            last_stop = message.get("stopReason")
            last_error = message.get("errorMessage")
        elif kind == "agent_settled":
            settled_aborted = bool(record.get("aborted"))

    rc = proc.wait()
    if rc < 0:  # killed by a signal
        return 128 - rc
    if rc != 0:
        return rc

    # `pi --mode json` exits 0 even when the final response errored or was aborted,
    # and Autobuild treats exit 0 as success, so report those turns as failed. Only
    # the latest assistant message counts: an error that auto-retry recovered is fine.
    if last_stop in FAILED_STOPS:
        reason = f"stopReason={last_stop}"
        if last_error:
            reason += f": {last_error}"
    elif settled_aborted:
        reason = "aborted"
    elif last_stop is None:
        reason = "no assistant response"
    else:
        return 0
    print(f"pi-runner: pi turn failed ({reason})", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main())
```

Smoke check before configuring it:

```sh
printf 'Reply with exactly: OK' | AB_MODEL=<provider>/<id> scripts/ab-pi-runner
```

- Expect `init`, `text` and `usage` lines and exit `0`.
- Rerun with `AB_RESUME_SESSION_ID=<id>` from the `init` line to check resume.
- A bad model or an auth failure must exit non-zero.

## Adapting Other CLIs

1. Find the CLI's headless mode, structured output mode and resume flag (`<cli> --help`).
2. Read the prompt from stdin, or pass stdin through.
3. Pass `AB_MODEL` to its model flag, and the session ID to its resume flag when `AB_RESUME_SESSION_ID` is set.
4. Map its events to `ab_event` lines; print anything else verbatim.
5. Map in-stream terminal failures to a non-zero exit.
6. Start the CLI with `exec` (shell) or keep it in the process group, so SIGTERM reaches it.
7. Run the smoke check above, then one real build with `ab spawn --runner`.

## Managed Board context

Preserve `AB_BOARD_ID`, `AB_BOARD_STATE`, `AB_HOME`, profile-only `AB_PROFILE` and the optional pair `AB_REPO`, `AB_REPO_ROOT` for child commands. Keep the assigned cwd or a bound checkout. Profile hooks receive Board identity and nullable checkout fields in their envelope. Launch-only restart variables and agent credentials are removed from hooks.
