#!/usr/bin/env python3
"""Deterministic fake stdio NDJSON forge adapter for Autobuild T-63 tests (stdlib only).

State (`--state-file`, flock-protected JSON shared by every adapter process):
    {"prs": {"42": {number, url, title, state, head_branch, base_branch, head_sha,
                    mergeable, merged, merge_commit_sha}},
     "_counts": {...}}           # persistent --fail-count / --hang-count bookkeeping
`pr.merge` mutates it (marks the PR merged) so a later `pr.get` reflects the merge.
`pr.create` returns the open (or draft) PR for `head -> base` with `existing: true`, else
allocates the next number (`head_sha = sha1("head-" + head)`) and returns `existing: false`.

Capabilities (`watch`, `merge`, `validate`, `create_pr`) are all `true` by default.
`--disable-caps <csv>` advertises the listed ones as `false`; `--omit-caps <csv>` drops their
keys entirely (a legacy adapter that predates them).

`--trace-file`: one JSON line per received request, written BEFORE handling it:
    {"method": m, "id": id, "params": p}
plus {"emitted": method, "seq": n} after each notification and {"event": "stdin_eof"}.
Tests use these lines as barriers.

`--events-file` / `--events-cursor-file`: consume-once queue polled while watching. Lines:
    {"notify": "<method>", "params": {...}}   emit a notification
    {"action": "crash"}                       exit 42 immediately
    {"action": "oversized_line"}              emit a >64 MiB line
    {"action": "malformed_line"}              emit invalid JSON
    {"action": "sleep", "ms": N}              pause the emitter
The cursor is persisted atomically BEFORE acting on each line (a crash is never replayed).

`--pre-merge-exec <shell>`: runs `sh -c <shell>` synchronously before answering each `pr.merge`
(outside the state lock), so a test can mutate the Board while the RPC is outstanding. The hook's
stdout/stderr are captured (never inherited: stdout is the protocol channel), every inherited
`AB_*` variable is removed and `--pre-merge-env KEY=VALUE` pins the hook's environment (scratch
repo, actor). A non-zero exit answers `pr.merge` with an upstream error naming the hook.

`--merge-respond-delay-ms N`: after `pr.merge` has mutated the state (the PR is already marked
merged), sleep N ms before answering. Simulates "the merge landed but the response was slow or
lost" for host-timeout tests.

Exits cleanly on `shutdown` or stdin EOF (unless --hung-teardown).
"""

import argparse
import hashlib
import json
import os
import signal
import subprocess
import sys
import threading
import time

try:
    import fcntl
except ImportError:  # pragma: no cover
    fcntl = None

ERR_NOT_FOUND = -32001
ERR_UPSTREAM_ERROR = -32006
ERR_SHA_MISMATCH = -32007
ERR_NOT_MERGEABLE = -32008


class Writer:
    def __init__(self):
        self.lock = threading.Lock()

    def send(self, obj):
        line = json.dumps(obj, separators=(",", ":")) + "\n"
        with self.lock:
            sys.stdout.write(line)
            sys.stdout.flush()

    def raw(self, data: bytes):
        with self.lock:
            sys.stdout.flush()
            sys.stdout.buffer.write(data)
            sys.stdout.buffer.flush()


def append_line(path, obj):
    if not path:
        return
    with open(path, "a", encoding="utf-8") as f:
        if fcntl:
            fcntl.flock(f.fileno(), fcntl.LOCK_EX)
        f.write(json.dumps(obj, separators=(",", ":")) + "\n")
        f.flush()
        if fcntl:
            fcntl.flock(f.fileno(), fcntl.LOCK_UN)


class Store:
    def __init__(self, path):
        self.path = path
        self.lock_path = path + ".lock"

    def with_state(self, fn, write=False):
        with open(self.lock_path, "a+", encoding="utf-8") as lf:
            if fcntl:
                fcntl.flock(lf.fileno(), fcntl.LOCK_EX)
            try:
                data = {"prs": {}}
                if os.path.exists(self.path):
                    raw = open(self.path, encoding="utf-8").read().strip()
                    if raw:
                        data = json.loads(raw)
                data.setdefault("prs", {})
                data.setdefault("_counts", {})
                result = fn(data)
                if write:
                    tmp = f"{self.path}.tmp.{os.getpid()}"
                    with open(tmp, "w", encoding="utf-8") as f:
                        json.dump(data, f, indent=2)
                    os.replace(tmp, self.path)
                return result
            finally:
                if fcntl:
                    fcntl.flock(lf.fileno(), fcntl.LOCK_UN)

    def take_count(self, key, limit):
        """Returns True while the persistent counter for `key` is below `limit` (and bumps it).
        `limit=None` means unlimited."""

        def fn(data):
            used = int(data["_counts"].get(key, 0))
            if limit is not None and used >= limit:
                return False
            data["_counts"][key] = used + 1
            return True

        return self.with_state(fn, write=True)


def read_cursor(path):
    try:
        raw = open(path, encoding="utf-8").read().strip()
        return int(raw) if raw else 0
    except FileNotFoundError:
        return 0


def write_cursor(path, offset):
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        f.write(f"{offset}\n")
    os.replace(tmp, path)


def complete_lines(path, offset):
    try:
        with open(path, "rb") as f:
            f.seek(offset)
            data = f.read()
    except OSError:
        return []
    out, pos = [], 0
    while True:
        nl = data.find(b"\n", pos)
        if nl < 0:
            break
        out.append((data[pos:nl], offset + nl + 1))
        pos = nl + 1
    return out


def find_pr(data, params):
    prs = data["prs"]
    num = params.get("pr_number")
    if num is not None and str(num) in prs:
        return prs[str(num)]
    url = params.get("pr_url")
    if url:
        for pr in prs.values():
            if pr.get("url") == url:
                return pr
    branch = params.get("branch")
    if branch:
        for pr in prs.values():
            if pr.get("head_branch") == branch:
                return pr
    return None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--state-file", required=True)
    ap.add_argument("--remote-repo")
    ap.add_argument("--trace-file")
    ap.add_argument("--events-file")
    ap.add_argument("--events-cursor-file")
    ap.add_argument("--name", default="fake-forge")
    ap.add_argument("--version", default="0.1.0")
    ap.add_argument("--protocol-version", type=int, default=1)
    ap.add_argument("--disable-caps", default="")
    ap.add_argument("--omit-caps", default="")
    ap.add_argument("--init-warning", action="append", default=[])
    ap.add_argument("--fail-method", action="append", default=[])
    ap.add_argument("--fail-code", type=int, default=ERR_UPSTREAM_ERROR)
    ap.add_argument("--fail-count", type=int, default=None)
    ap.add_argument("--hang-method", action="append", default=[])
    ap.add_argument("--hang-count", type=int, default=None)
    ap.add_argument("--emit-after-method")
    ap.add_argument("--merge-mode", default="merged", choices=["merged", "queued", "not_mergeable", "unknown_status", "omitted_status"])
    ap.add_argument("--pre-merge-exec")
    ap.add_argument("--merge-respond-delay-ms", type=int, default=0)
    ap.add_argument("--pre-merge-env", action="append", default=[])
    ap.add_argument("--validate-fail", action="store_true")
    ap.add_argument("--hung-teardown", action="store_true")
    ap.add_argument("--pid-file")
    ap.add_argument("--spawn-descendant", action="store_true",
                    help="start a `sleep 300` child; --pid-file then holds `<pid> <child>`")
    args = ap.parse_args()

    disabled = {c.strip() for c in args.disable_caps.split(",") if c.strip()}
    omitted = {c.strip() for c in args.omit_caps.split(",") if c.strip()}
    caps = {k: k not in disabled
            for k in ("watch", "merge", "validate", "create_pr") if k not in omitted}
    writer = Writer()
    store = Store(args.state_file)
    stop = threading.Event()
    emit_gate = threading.Event()
    if not args.emit_after_method:
        emit_gate.set()
    seq = [0]
    watch_thread = [None]

    descendant = None
    if args.spawn_descendant:
        descendant = subprocess.Popen(["sleep", "300"])
    if args.pid_file:
        with open(args.pid_file, "w", encoding="utf-8") as f:
            if descendant is not None:
                f.write(f"{os.getpid()} {descendant.pid}\n")
            else:
                f.write(f"{os.getpid()}\n")

    def result(rid, res):
        writer.send({"jsonrpc": "2.0", "id": rid, "result": res})

    def error(rid, code, msg, data=None):
        err = {"code": code, "message": msg}
        if data is not None:
            err["data"] = data
        writer.send({"jsonrpc": "2.0", "id": rid, "error": err})

    def notify(method, params):
        writer.send({"jsonrpc": "2.0", "method": method, "params": params})
        seq[0] += 1
        append_line(args.trace_file, {"emitted": method, "seq": seq[0]})

    def run_pre_merge_hook():
        """Returns None on success, else a short failure description."""
        env = {k: v for k, v in os.environ.items() if not k.startswith("AB_")}
        for pair in args.pre_merge_env:
            key, _, value = pair.partition("=")
            env[key] = value
        proc = subprocess.run(["sh", "-c", args.pre_merge_exec], env=env,
                              stdin=subprocess.DEVNULL, capture_output=True, text=True)
        if proc.returncode != 0:
            return f"pre-merge-exec exited {proc.returncode}: {proc.stderr.strip()[-500:]}"
        return None

    def run_watch():
        cursor = args.events_cursor_file
        offset = read_cursor(cursor) if cursor else 0
        while not stop.is_set():
            if not emit_gate.is_set() or not args.events_file:
                stop.wait(0.03)
                continue
            for raw, end in complete_lines(args.events_file, offset):
                if stop.is_set():
                    return
                if cursor:
                    write_cursor(cursor, end)
                offset = end
                line = raw.decode("utf-8").strip()
                if not line:
                    continue
                ev = json.loads(line)
                action = ev.get("action")
                if action == "crash":
                    sys.stderr.write("fake-forge crash requested\n")
                    sys.stderr.flush()
                    os._exit(42)
                elif action == "oversized_line":
                    chunk = b"z" * (1024 * 1024)
                    with writer.lock:
                        sys.stdout.flush()
                        for _ in range(64):
                            sys.stdout.buffer.write(chunk)
                        sys.stdout.buffer.write(b"overflow\n")
                        sys.stdout.buffer.flush()
                elif action == "malformed_line":
                    writer.raw(b"{not json\n")
                elif action == "sleep":
                    time.sleep(ev.get("ms", 0) / 1000.0)
                elif "notify" in ev:
                    notify(ev["notify"], ev.get("params", {}))
            stop.wait(0.03)

    def hung_teardown():
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        child = subprocess.Popen(["sleep", "300"])
        if args.pid_file:
            with open(args.pid_file, "w", encoding="utf-8") as f:
                f.write(f"{os.getpid()} {child.pid}\n")
        while True:
            time.sleep(1)

    try:
        while True:
            raw = sys.stdin.readline()
            if raw == "":
                append_line(args.trace_file, {"event": "stdin_eof"})
                break
            line = raw.strip()
            if not line:
                continue
            req = json.loads(line)
            rid = req.get("id")
            method = req.get("method", "")
            params = req.get("params") or {}
            append_line(args.trace_file, {"method": method, "id": rid, "params": params})

            if args.emit_after_method and method == args.emit_after_method:
                emit_gate.set()

            if method in args.hang_method and store.take_count(f"hang:{method}", args.hang_count):
                continue  # keep reading stdin and emitting events; never answer this request
            if method in args.fail_method and store.take_count(f"fail:{method}", args.fail_count):
                error(rid, args.fail_code, f"injected failure for {method}")
                continue

            if method == "initialize":
                result(rid, {
                    "protocol_version": args.protocol_version,
                    "name": args.name,
                    "version": args.version,
                    "capabilities": caps,
                    "warnings": list(args.init_warning),
                })
            elif method == "watch.start":
                stop.clear()
                result(rid, {"watching": True})
                t = threading.Thread(target=run_watch, daemon=True)
                t.start()
                watch_thread[0] = t
                if args.hung_teardown:
                    hung_teardown()
            elif method == "watch.set_tracked":
                result(rid, {"tracked_count": len(params.get("tracked") or [])})
            elif method == "watch.stop":
                stop.set()
                result(rid, {"watching": False})
            elif method == "pr.get":
                pr = store.with_state(lambda d: find_pr(d, params))
                response = {"pr": pr, "diagnostics": []}
                if params.get("include_merge_status") and pr and "merge_status" in pr:
                    response["merge_status"] = pr["merge_status"]
                result(rid, response)
            elif method == "pr.create":
                def do_create(data):
                    head, base = params.get("head"), params.get("base")
                    for pr in data["prs"].values():
                        if (pr.get("head_branch") == head and pr.get("base_branch") == base
                                and pr.get("state") in ("open", "draft")):
                            return {"number": pr["number"], "url": pr.get("url", ""),
                                    "head_sha": pr.get("head_sha", ""), "state": pr["state"],
                                    "existing": True}
                    number = max((int(n) for n in data["prs"]), default=0) + 1
                    pr = {
                        "number": number,
                        "url": f"https://forge.example/o/r/pull/{number}",
                        "title": params.get("title", ""),
                        "state": "draft" if params.get("draft") else "open",
                        "head_branch": head,
                        "base_branch": base,
                        "head_sha": hashlib.sha1(f"head-{head}".encode()).hexdigest(),
                        "mergeable": True,
                        "merged": False,
                        "merge_commit_sha": None,
                    }
                    if args.remote_repo:
                        pr["head_sha"] = subprocess.check_output(
                            ["git", "-C", args.remote_repo, "rev-parse", "refs/heads/" + head],
                            text=True).strip()
                    data["prs"][str(number)] = pr
                    return {"number": number, "url": pr["url"], "head_sha": pr["head_sha"],
                            "state": pr["state"], "existing": False}

                result(rid, store.with_state(do_create, write=True))
            elif method == "pr.merge":
                if args.pre_merge_exec:
                    failure = run_pre_merge_hook()
                    if failure is not None:
                        error(rid, ERR_UPSTREAM_ERROR, failure)
                        continue

                def do_merge(data):
                    pr = find_pr(data, params)
                    if pr is None:
                        return ("err", ERR_NOT_FOUND, "pull request not found", None)
                    if pr.get("merged") or pr.get("state") == "merged":
                        return ("ok", {"status": "already_merged",
                                       "merge_commit_sha": pr.get("merge_commit_sha"),
                                       "diagnostics": []})
                    if params.get("head_sha") != pr.get("head_sha"):
                        return ("err", ERR_SHA_MISMATCH,
                                f"head {pr.get('head_sha')} does not match {params.get('head_sha')}",
                                {"remote_head_sha": pr.get("head_sha")})
                    if args.merge_mode == "not_mergeable":
                        return ("err", ERR_NOT_MERGEABLE,
                                "required status check `ci` is failing", None)
                    if args.merge_mode == "unknown_status":
                        return ("ok", {"status": "future_status", "diagnostics": []})
                    if args.merge_mode == "omitted_status":
                        return ("ok", {})
                    if args.merge_mode == "queued":
                        pr["queued"] = True
                        return ("ok", {"status": "queued", "message": "auto-merge enabled",
                                       "diagnostics": []})
                    sha = pr.get("merge_commit_sha_on_merge") or hashlib.sha1(
                        f"merge-{pr.get('number')}-{pr.get('head_sha')}".encode()).hexdigest()
                    pr["merged"] = True
                    pr["state"] = "merged"
                    pr["merge_commit_sha"] = sha
                    return ("ok", {"status": "merged", "merge_commit_sha": sha,
                                   "diagnostics": []})

                out = store.with_state(do_merge, write=True)
                if args.merge_respond_delay_ms > 0:
                    time.sleep(args.merge_respond_delay_ms / 1000.0)
                if out[0] == "ok":
                    result(rid, out[1])
                else:
                    error(rid, out[1], out[2], out[3])
            elif method == "forge.validate":
                if args.validate_fail:
                    result(rid, {"ok": False, "errors": ["token lacks repo scope"],
                                 "warnings": ["gh CLI not found on PATH"]})
                else:
                    result(rid, {"ok": True, "errors": [], "warnings": ["fake forge warning"]})
            elif method == "shutdown":
                stop.set()
                result(rid, {"ok": True})
                break
            else:
                error(rid, -32601, f"method not found: {method}")
    finally:
        stop.set()


if __name__ == "__main__":
    main()
