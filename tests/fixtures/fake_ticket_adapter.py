#!/usr/bin/env python3
"""Deterministic standalone fake stdio NDJSON ticket adapter for Autobuild 2.0 tests.

Uses only Python 3 standard library modules and exercises cross-language JSON-RPC 2.0
NDJSON interoperability over stdin/stdout (with stderr for diagnostics).
Exits cleanly on `shutdown` OR `stdin` EOF.

`--events-file PATH` is polled during `watch` and each NDJSON line is acted on (emit a
notification, simulate a crash, etc.). By default every adapter process reads it from byte 0,
so a restarted adapter replays every event. Pass `--events-cursor-file PATH` to give the events
file consume-once (queue) semantics across adapter restarts: only complete (newline-terminated)
lines are read, and the byte offset just past each line is persisted atomically to the cursor
file *before* the event is acted on, so e.g. a `crash` event is never replayed by the restarted
adapter. Cursor persistence failures abort the adapter instead of executing the event.
"""

import argparse
import datetime
import fcntl
import json
import os
import sys
import threading
import time

JSONRPC_VERSION = "2.0"
MAX_NDJSON_LINE_BYTES = 64 * 1024 * 1024

ERR_NOT_FOUND = -32001
ERR_INVALID_INPUT = -32002
ERR_UPSTREAM_ERROR = -32006


class StdoutWriter:
    def __init__(self):
        self._lock = threading.Lock()

    def send_json(self, obj):
        line = json.dumps(obj, separators=(",", ":")) + "\n"
        with self._lock:
            sys.stdout.write(line)
            sys.stdout.flush()

    def send_raw_bytes(self, data: bytes):
        with self._lock:
            sys.stdout.flush()
            sys.stdout.buffer.write(data)
            sys.stdout.buffer.flush()


def append_trace(trace_file, entry):
    if not trace_file:
        return
    os.makedirs(os.path.dirname(os.path.abspath(trace_file)), exist_ok=True)
    with open(trace_file, "a", encoding="utf-8") as f:
        fcntl.flock(f.fileno(), fcntl.LOCK_EX)
        try:
            f.write(entry + "\n")
            f.flush()
        finally:
            fcntl.flock(f.fileno(), fcntl.LOCK_UN)


def read_events_cursor(cursor_file) -> int:
    try:
        with open(cursor_file, "r", encoding="utf-8") as f:
            raw = f.read().strip()
    except FileNotFoundError:
        return 0
    return int(raw) if raw else 0


def write_events_cursor(cursor_file, offset: int):
    # Atomic replace so a crash mid-write never leaves a torn cursor. Errors propagate: the
    # caller must not act on an event whose consumption was not durably recorded.
    tmp = f"{cursor_file}.tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        f.write(f"{offset}\n")
        f.flush()
    os.replace(tmp, cursor_file)


def read_complete_event_lines(events_file, offset: int):
    """Return [(line_bytes, end_offset)] for complete lines starting at `offset`."""
    try:
        with open(events_file, "rb") as ef:
            ef.seek(offset)
            data = ef.read()
    except OSError:
        return []
    out = []
    pos = 0
    while True:
        nl = data.find(b"\n", pos)
        if nl < 0:
            break  # Partial trailing line (writer mid-append): pick it up on the next poll.
        out.append((data[pos:nl], offset + nl + 1))
        pos = nl + 1
    return out


def format_ts(seq: int) -> str:
    base = datetime.datetime(2026, 12, 1, 0, 0, 0, tzinfo=datetime.timezone.utc)
    dt = base + datetime.timedelta(seconds=seq)
    return dt.isoformat().replace("+00:00", "Z")


def normalize_id(raw: str) -> str:
    s = raw.strip()
    if s.startswith("gh#"):
        s = s[3:]
    if s.startswith("#"):
        s = s[1:]
    if s.isdigit():
        return f"#{int(s)}"
    return raw.strip()


def merge_labels_ci(explicit, defaults):
    out = []
    seen = set()
    for lbl in list(explicit or []) + list(defaults or []):
        t = str(lbl).strip()
        if not t:
            continue
        k = t.lower()
        if k not in seen:
            seen.add(k)
            out.append(t)
    return out


class StateStore:
    def __init__(self, path: str, base_branch: str):
        self.path = path
        self.base_branch = base_branch
        os.makedirs(os.path.dirname(os.path.abspath(path)), exist_ok=True)
        self.lock_path = path + ".lock"

    def _default_state(self):
        return {"next_id": 1, "ts_seq": 100, "tickets": {}}

    def _read_unlocked(self):
        if not os.path.exists(self.path):
            return self._default_state()
        with open(self.path, "r", encoding="utf-8") as f:
            raw = f.read().strip()
            if not raw:
                return self._default_state()
            return json.loads(raw)

    def _write_unlocked(self, data):
        tmp = f"{self.path}.tmp.{os.getpid()}.{threading.get_ident()}"
        with open(tmp, "w", encoding="utf-8") as f:
            json.dump(data, f, indent=2)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp, self.path)

    def _recompute_blockers(self, data):
        tickets = data["tickets"]
        for t in tickets.values():
            unresolved = []
            for bid in t.get("blocked_by", []):
                bt = tickets.get(bid)
                if bt is None or bt.get("status") != "done":
                    unresolved.append(bid)
            t["unresolved_blockers"] = unresolved
            t["blockers_resolved"] = len(unresolved) == 0

    def with_state(self, fn, write=False):
        with open(self.lock_path, "a+", encoding="utf-8") as lock_f:
            fcntl.flock(
                lock_f.fileno(),
                fcntl.LOCK_EX if write else fcntl.LOCK_SH,
            )
            try:
                data = self._read_unlocked()
                result = fn(data)
                if write:
                    self._recompute_blockers(data)
                    self._write_unlocked(data)
                return result
            finally:
                fcntl.flock(lock_f.fileno(), fcntl.LOCK_UN)

    def next_ts(self, data) -> str:
        data["ts_seq"] = int(data.get("ts_seq", 100)) + 1
        return format_ts(data["ts_seq"])


def main():
    parser = argparse.ArgumentParser(description="Fake stdio NDJSON ticket adapter")
    parser.add_argument("--state-file", required=True)
    parser.add_argument("--events-file", default=None)
    parser.add_argument(
        "--events-cursor-file",
        default=None,
        help=(
            "Persist the --events-file byte offset here (atomically, before acting on each "
            "event) so restarted adapters resume instead of replaying consumed events."
        ),
    )
    parser.add_argument("--trace-file", default=None)
    parser.add_argument("--name", default="fake")
    parser.add_argument("--version", default="0.1.0")
    parser.add_argument("--protocol-version", type=int, default=1)
    parser.add_argument("--disable-caps", default="")
    parser.add_argument("--init-warning", action="append", default=[])
    parser.add_argument("--fail-method", action="append", default=[])
    parser.add_argument("--fail-code", type=int, default=ERR_UPSTREAM_ERROR)
    parser.add_argument("--hang-method", action="append", default=[])
    parser.add_argument(
        "--gate-method",
        action="append",
        default=[],
        metavar="METHOD=DIR",
        help="On METHOD (after tracing it): append `<pid>` to DIR/entered, then wait for "
        "DIR/release (10 ms polls, at most 25 s, below the host's 30 s RPC timeout) before "
        "handling the request normally (repeatable).",
    )
    parser.add_argument(
        "--fail-create-after",
        type=int,
        default=None,
        metavar="N",
        help="Fail every `ticket.create` once N creates have succeeded (counted in the state "
        "file's `_create_successes`, so the count survives adapter restarts).",
    )
    parser.add_argument("--timeout-after-write-method", default=None)
    parser.add_argument("--timeout-after-write-status", default=None)
    parser.add_argument("--validate-fail", action="store_true")
    parser.add_argument("--crash-on-watch", action="store_true")
    parser.add_argument("--crash-after-events", type=int, default=None)
    parser.add_argument("--emit-stderr-lines", type=int, default=0)
    parser.add_argument("--emit-malformed-line", action="store_true")
    parser.add_argument("--emit-oversized-line", action="store_true")
    parser.add_argument("--env-dump-file", default=None)
    parser.add_argument(
        "--fail-update-count",
        type=int,
        default=0,
        help="Fail the first N `ticket.update` calls (persistent across adapter processes).",
    )
    parser.add_argument("--pid-file", default=None)
    parser.add_argument(
        "--pid-log",
        default=None,
        help="Append `<pid> [<descendant>]` per adapter process (multi-process tests).",
    )
    parser.add_argument(
        "--spawn-descendant",
        action="store_true",
        help="Spawn a `sleep 300` child sharing stdout/stderr (recorded in --pid-file).",
    )
    parser.add_argument(
        "--list-diagnostic",
        action="append",
        default=[],
        help="Append TEXT to every `ticket.list` result's diagnostics (repeatable).",
    )
    parser.add_argument(
        "--search-diagnostic",
        action="append",
        default=[],
        help="Append TEXT to every `ticket.search` result's diagnostics (repeatable).",
    )
    parser.add_argument(
        "--get-diagnostic",
        action="append",
        default=[],
        help="Append TEXT to every `ticket.get` result's diagnostics (repeatable).",
    )
    parser.add_argument(
        "--get-null",
        action="append",
        default=[],
        help="Force `ticket.get` to return `ticket: null` for this id (repeatable).",
    )
    parser.add_argument(
        "--get-not-found-error",
        action="store_true",
        help="`ticket.get` on a missing id returns a not_found RPC error.",
    )
    parser.add_argument(
        "--authenticated-user",
        default=None,
        help="Login returned as `InitializeResult.authenticated_user`, only when "
        "`config.ready_assignee == \"me\"` (the contract). Omitted otherwise. NB: `ticket.list` "
        "never filters by assignee, so its output is not evidence of ready_assignee filtering.",
    )
    args = parser.parse_args()

    if args.pid_file or args.spawn_descendant or args.pid_log:
        pids = [str(os.getpid())]
        if args.spawn_descendant:
            import subprocess

            child = subprocess.Popen(["sleep", "300"])
            pids.append(str(child.pid))
        if args.pid_file:
            with open(args.pid_file, "w", encoding="utf-8") as pf:
                pf.write(" ".join(pids) + "\n")
        if args.pid_log:
            with open(args.pid_log, "a", encoding="utf-8") as pf:
                pf.write(" ".join(pids) + "\n")

    if args.env_dump_file:
        # Record every inherited `AB_*` variable (one JSON object per adapter process) so tests
        # can prove the host never leaks repo/build/actor/turn context into adapter children.
        leaked = {k: v for k, v in os.environ.items() if k.startswith("AB_")}
        with open(args.env_dump_file, "a", encoding="utf-8") as ef:
            ef.write(json.dumps(leaked, sort_keys=True) + "\n")

    gates = {}
    for spec in args.gate_method:
        gate_method, _, gate_dir = spec.partition("=")
        gates[gate_method] = gate_dir

    disabled = {c.strip() for c in args.disable_caps.split(",") if c.strip()}
    caps = {
        "watch": "watch" not in disabled,
        "priority": "priority" not in disabled,
        "assignees": "assignees" not in disabled,
        "blockers": "blockers" not in disabled,
        "integration_tree": "integration_tree" not in disabled,
        "validate": "validate" not in disabled,
        "search": "search" not in disabled,
    }

    writer = StdoutWriter()
    store = None
    init_config = {}
    base_branch = "main"
    stop_watch_event = threading.Event()
    watch_thread = None

    def send_result(req_id, result):
        writer.send_json({"jsonrpc": JSONRPC_VERSION, "id": req_id, "result": result})

    def send_error(req_id, code, message, data=None):
        err = {"code": code, "message": message}
        if data is not None:
            err["data"] = data
        writer.send_json({"jsonrpc": JSONRPC_VERSION, "id": req_id, "error": err})

    def send_notification(method, params):
        writer.send_json({"jsonrpc": JSONRPC_VERSION, "method": method, "params": params})

    def run_watch():
        emitted = 0
        if args.emit_stderr_lines > 0:
            for i in range(args.emit_stderr_lines):
                sys.stderr.write(f"fake-adapter stderr line {i}\n")
            sys.stderr.flush()

        if args.crash_on_watch:
            sys.stderr.write("fake-adapter simulated watch crash\n")
            sys.stderr.flush()
            os._exit(42)

        # Emit initial snapshot from state store
        tickets = store.with_state(lambda d: list(d["tickets"].values()), write=False)
        send_notification("event.snapshot", {"tickets": tickets, "diagnostics": []})
        emitted += 1

        if args.emit_malformed_line:
            writer.send_raw_bytes(b"{not-valid-json\n")

        if args.emit_oversized_line:
            # Emit a line strictly exceeding MAX_NDJSON_LINE_BYTES (64 MiB),
            # followed immediately by a valid notification to test recovery.
            chunk = b"a" * (1024 * 1024)
            with writer._lock:
                sys.stdout.flush()
                for _ in range(64):
                    sys.stdout.buffer.write(chunk)
                sys.stdout.buffer.write(b"extra-overflow-bytes\n")
                sys.stdout.buffer.flush()

        if args.crash_after_events is not None and emitted >= args.crash_after_events:
            sys.stderr.write("fake-adapter crash-after-events triggered\n")
            sys.stderr.flush()
            os._exit(42)

        cursor_file = args.events_cursor_file
        offset = read_events_cursor(cursor_file) if cursor_file else 0
        while not stop_watch_event.is_set():
            if args.events_file and os.path.exists(args.events_file):
                if cursor_file:
                    # Consume-once mode: complete lines only, each with its end offset.
                    entries = read_complete_event_lines(args.events_file, offset)
                else:
                    try:
                        with open(args.events_file, "r", encoding="utf-8") as ef:
                            ef.seek(offset)
                            lines = ef.readlines()
                            offset = ef.tell()
                    except OSError:
                        lines = []
                    entries = [(raw, None) for raw in lines]
                for raw, end_offset in entries:
                    if stop_watch_event.is_set():
                        return
                    if cursor_file:
                        # Commit consumption BEFORE acting (e.g. before a simulated crash).
                        try:
                            write_events_cursor(cursor_file, end_offset)
                        except OSError as e:
                            sys.stderr.write(f"fake-adapter FATAL: events cursor persist failed: {e}\n")
                            sys.stderr.flush()
                            os._exit(70)
                        offset = end_offset
                        raw = raw.decode("utf-8")
                    line = raw.strip()
                    if not line:
                        continue
                    ev = json.loads(line)
                    kind = ev.get("kind")
                    if kind == "crash":
                        sys.stderr.write("fake-adapter crash requested via events file\n")
                        sys.stderr.flush()
                        os._exit(42)
                    elif kind == "malformed":
                        writer.send_raw_bytes(b"{bad json from queue\n")
                    elif kind == "oversized":
                        chunk = b"b" * (1024 * 1024)
                        with writer._lock:
                            sys.stdout.flush()
                            for _ in range(64):
                                sys.stdout.buffer.write(chunk)
                            sys.stdout.buffer.write(b"overflow\n")
                            sys.stdout.buffer.flush()
                    elif kind == "snapshot_from_state":
                        cur_tickets = store.with_state(
                            lambda d: list(d["tickets"].values()), write=False
                        )
                        send_notification(
                            "event.snapshot",
                            {
                                "tickets": cur_tickets,
                                "diagnostics": ev.get("diagnostics", []),
                            },
                        )
                        emitted += 1
                    elif "method" in ev:
                        send_notification(ev["method"], ev.get("params", {}))
                        emitted += 1

                    if args.crash_after_events is not None and emitted >= args.crash_after_events:
                        sys.stderr.write("fake-adapter crash-after-events triggered\n")
                        sys.stderr.flush()
                        os._exit(42)

            stop_watch_event.wait(0.03)

    try:
        while True:
            raw_line = sys.stdin.readline()
            if raw_line == "":
                # Clean exit on stdin EOF (required when spawned in isolated process group).
                append_trace(args.trace_file, "stdin_eof")
                stop_watch_event.set()
                break

            line = raw_line.strip()
            if not line:
                continue

            req = json.loads(line)
            req_id = req.get("id")
            method = req.get("method", "")
            params = req.get("params") or {}
            append_trace(args.trace_file, method)

            if method in args.hang_method:
                time.sleep(60)
                continue

            if method in gates:
                gate_dir = gates[method]
                os.makedirs(gate_dir, exist_ok=True)
                with open(os.path.join(gate_dir, "entered"), "a", encoding="utf-8") as gf:
                    gf.write(f"{os.getpid()}\n")
                    gf.flush()
                release_path = os.path.join(gate_dir, "release")
                gate_deadline = time.monotonic() + 25.0
                while not os.path.exists(release_path) and time.monotonic() < gate_deadline:
                    time.sleep(0.01)

            if method in args.fail_method:
                send_error(req_id, args.fail_code, f"injected failure for {method}")
                continue

            if method == "initialize":
                base_branch = params.get("base_branch") or "main"
                init_config = params.get("config") or {}
                store = StateStore(args.state_file, base_branch)
                init_result = {
                    "protocol_version": args.protocol_version,
                    "name": args.name,
                    "version": args.version,
                    "capabilities": caps,
                    "warnings": list(args.init_warning),
                }
                if args.authenticated_user is not None and init_config.get("ready_assignee") == "me":
                    init_result["authenticated_user"] = args.authenticated_user
                send_result(req_id, init_result)
            elif method == "ticket.list":
                status_filter = params.get("status")
                include_closed = bool(params.get("include_closed", False))

                def do_list(data):
                    out = list(data["tickets"].values())
                    if status_filter is not None:
                        out = [t for t in out if t["status"] == status_filter]
                    elif not include_closed:
                        out = [t for t in out if t["status"] not in ("done", "closed")]
                    return out

                tickets = store.with_state(do_list, write=False)
                send_result(
                    req_id, {"tickets": tickets, "diagnostics": list(args.list_diagnostic)}
                )
            elif method == "ticket.search":
                terms = [t.lower() for t in (params.get("query") or "").split()]
                status_filter = params.get("status")
                limit = params.get("limit") or 30

                def matches(t):
                    fields = [t["id"], t.get("title", ""), t.get("body", "")] + list(
                        t.get("labels", [])
                    )
                    fields = [f.lower() for f in fields]
                    return all(any(term in f for f in fields) for term in terms)

                def id_key(t):
                    digits = "".join(c for c in t["id"] if c.isdigit())
                    return int(digits) if digits else 0

                def do_search(data):
                    out = [t for t in data["tickets"].values() if matches(t)]
                    if status_filter is not None:
                        out = [t for t in out if t["status"] == status_filter]
                    # Deliberately not id-ascending: callers must keep adapter order.
                    out.sort(key=id_key, reverse=True)
                    return out[:limit]

                tickets = store.with_state(do_search, write=False)
                send_result(
                    req_id, {"tickets": tickets, "diagnostics": list(args.search_diagnostic)}
                )
            elif method == "ticket.get":
                tid = normalize_id(params.get("id", ""))
                if tid in {normalize_id(n) for n in args.get_null}:
                    ticket = None
                else:
                    ticket = store.with_state(lambda d: d["tickets"].get(tid), write=False)
                if ticket is None and args.get_not_found_error and tid not in {
                    normalize_id(n) for n in args.get_null
                }:
                    send_error(req_id, ERR_NOT_FOUND, f"no such ticket {tid}")
                    continue
                send_result(
                    req_id,
                    {
                        "ticket": ticket,
                        "diagnostics": list(args.get_diagnostic),
                        "resolved_id": tid,
                    },
                )
            elif method == "ticket.create":
                if args.fail_create_after is not None:
                    def create_budget_spent(data):
                        return int(data.get("_create_successes", 0)) >= args.fail_create_after

                    if store.with_state(create_budget_spent, write=False):
                        send_error(req_id, ERR_UPSTREAM_ERROR, "injected ticket.create failure")
                        continue

                def do_create(data):
                    data["_create_successes"] = int(data.get("_create_successes", 0)) + 1
                    nid = int(data.get("next_id", 1))
                    data["next_id"] = nid + 1
                    tid = f"#{nid}"
                    ts = store.next_ts(data)
                    labels = merge_labels_ci(
                        params.get("labels", []), init_config.get("create_labels", [])
                    )
                    assignees = list(params.get("assignees") or [])
                    if not assignees and init_config.get("create_assignee"):
                        assignees = [init_config["create_assignee"]]
                    blocked_by = [normalize_id(b) for b in (params.get("blocked_by") or [])]
                    parent_id = params.get("parent_id")
                    if parent_id is not None:
                        parent_id = normalize_id(parent_id)
                    ticket = {
                        "id": tid,
                        "title": params["title"],
                        "body": params.get("body", ""),
                        "status": params["status"],
                        "target_branch": params.get("target_branch") or base_branch,
                        "labels": labels,
                        "priority": params.get("priority") or "normal",
                        "assignees": assignees,
                        "blocked_by": blocked_by,
                        "blockers_resolved": True,
                        "unresolved_blockers": [],
                        "kind": params.get("kind") or "work",
                        "parent_id": parent_id,
                        "external_url": f"https://example.test/issues/{nid}",
                        "created_at": ts,
                        "updated_at": ts,
                    }
                    data["tickets"][tid] = ticket
                    store._recompute_blockers(data)
                    return data["tickets"][tid]

                created = store.with_state(do_create, write=True)
                send_result(req_id, {"ticket": created, "diagnostics": []})
            elif method == "ticket.update":
                tid = normalize_id(params.get("id", ""))
                if args.fail_update_count > 0:
                    def take_failure(data):
                        used = int(data.get("_update_failures", 0))
                        if used >= args.fail_update_count:
                            return False
                        data["_update_failures"] = used + 1
                        return True

                    if store.with_state(take_failure, write=True):
                        send_error(req_id, ERR_UPSTREAM_ERROR, "injected ticket.update failure")
                        continue

                def do_update(data):
                    t = data["tickets"].get(tid)
                    if t is None:
                        return None
                    if "title" in params and params["title"] is not None:
                        t["title"] = params["title"]
                    if "body" in params and params["body"] is not None:
                        t["body"] = params["body"]
                    if "status" in params and params["status"] is not None:
                        t["status"] = params["status"]
                    if "target_branch" in params and params["target_branch"] is not None:
                        t["target_branch"] = params["target_branch"]
                    if "labels" in params and params["labels"] is not None:
                        t["labels"] = list(params["labels"])
                    if "priority" in params and params["priority"] is not None:
                        t["priority"] = params["priority"]
                    if "assignees" in params and params["assignees"] is not None:
                        t["assignees"] = list(params["assignees"])
                    if "kind" in params and params["kind"] is not None:
                        t["kind"] = params["kind"]
                    if "parent_id" in params:
                        pid = params["parent_id"]
                        t["parent_id"] = None if pid is None else normalize_id(pid)
                    t["updated_at"] = store.next_ts(data)
                    store._recompute_blockers(data)
                    return dict(t)

                updated = store.with_state(do_update, write=True)
                if updated is None:
                    send_error(req_id, ERR_NOT_FOUND, f"ticket not found: {tid}")
                    continue

                if args.timeout_after_write_method == method and (
                    args.timeout_after_write_status is None
                    or params.get("status") == args.timeout_after_write_status
                ):
                    # Mutated upstream state already persisted; now close abruptly without
                    # replying to simulate an ambiguous transport failure after write.
                    sys.stderr.write("fake-adapter simulated transport drop after write\n")
                    sys.stderr.flush()
                    os._exit(3)

                send_result(req_id, {"ticket": updated, "diagnostics": []})
            elif method == "ticket.add_blocker":
                tid = normalize_id(params.get("id", ""))
                bid = normalize_id(params.get("blocker_id", ""))

                def do_add_blocker(data):
                    t = data["tickets"].get(tid)
                    if t is None:
                        return None
                    if bid not in t["blocked_by"]:
                        t["blocked_by"].append(bid)
                    t["updated_at"] = store.next_ts(data)
                    store._recompute_blockers(data)
                    return dict(t)

                updated = store.with_state(do_add_blocker, write=True)
                if updated is None:
                    send_error(req_id, ERR_NOT_FOUND, f"ticket not found: {tid}")
                else:
                    send_result(req_id, {"ticket": updated})
            elif method == "ticket.remove_blocker":
                tid = normalize_id(params.get("id", ""))
                bid = normalize_id(params.get("blocker_id", ""))

                def do_rm_blocker(data):
                    t = data["tickets"].get(tid)
                    if t is None:
                        return None
                    t["blocked_by"] = [b for b in t["blocked_by"] if b != bid]
                    t["updated_at"] = store.next_ts(data)
                    store._recompute_blockers(data)
                    return dict(t)

                updated = store.with_state(do_rm_blocker, write=True)
                if updated is None:
                    send_error(req_id, ERR_NOT_FOUND, f"ticket not found: {tid}")
                else:
                    send_result(req_id, {"ticket": updated})
            elif method == "ticket.validate":
                if args.validate_fail:
                    send_result(
                        req_id,
                        {
                            "ok": False,
                            "errors": ["token missing repo scope"],
                            "warnings": ["check rate limits"],
                        },
                    )
                else:
                    send_result(
                        req_id,
                        {
                            "ok": True,
                            "errors": [],
                            "warnings": ["fake adapter validation warning"],
                        },
                    )
            elif method == "watch.start":
                stop_watch_event.clear()
                send_result(req_id, {"watching": True})
                watch_thread = threading.Thread(target=run_watch, daemon=True)
                watch_thread.start()
            elif method == "watch.stop":
                stop_watch_event.set()
                if watch_thread is not None:
                    watch_thread.join(timeout=2.0)
                    watch_thread = None
                send_result(req_id, {"watching": False})
            elif method == "shutdown":
                stop_watch_event.set()
                if watch_thread is not None:
                    watch_thread.join(timeout=2.0)
                    watch_thread = None
                send_result(req_id, {"ok": True})
                break
            else:
                send_error(req_id, -32601, f"method not found: {method}")
    finally:
        stop_watch_event.set()
        if watch_thread is not None:
            watch_thread.join(timeout=2.0)


if __name__ == "__main__":
    main()
