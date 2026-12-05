use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{OnceLock, mpsc as std_mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader as AsyncBufReader};
use tokio::net::TcpStream;

use autobuild::board::{Board, CommandResultRecord, TurnUsage};
use autobuild::config::{artifacts_dir, board_db_path};
use autobuild::service::{BuildStartOptions, Service};
use autobuild::stream::{STREAM_MARKER, TRANSCRIPT_FORMAT_V2, TRANSCRIPT_HEADER_PREFIX};
use autobuild::web::{
    RunningWebServer, UiAssetSource, WebServerConfig, spawn_web_server,
    spawn_web_server_with_options,
};

mod support;

// --- Minimal Self-Contained Async HTTP/1.1 + Chunked + SSE Test Client ---

#[derive(Debug)]
struct HttpResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| {
            panic!(
                "failed to parse JSON (status={}): {e}\nbody={}",
                self.status,
                self.text()
            )
        })
    }
}

async fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> HttpResponse {
    let mut stream = TcpStream::connect(addr)
        .await
        .expect("connect to local web server");

    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(b) = body {
        req.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    req.push_str("\r\n");

    stream.write_all(req.as_bytes()).await.unwrap();
    if let Some(b) = body {
        stream.write_all(b).await.unwrap();
    }
    stream.flush().await.unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();

    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or_else(|| {
            panic!(
                "malformed HTTP response (missing CRLFCRLF): {}",
                String::from_utf8_lossy(&raw)
            )
        });
    let head_str = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = head_str.split("\r\n");
    let status_line = lines.next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status code");

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let raw_body = &raw[header_end + 4..];
    let body = if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        decode_chunked(raw_body)
    } else {
        raw_body.to_vec()
    };

    HttpResponse {
        status,
        headers,
        body,
    }
}

fn decode_chunked(mut src: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let pos = src
            .windows(2)
            .position(|w| w == b"\r\n")
            .expect("chunk size CRLF");
        let size_str = std::str::from_utf8(&src[..pos])
            .expect("utf8 chunk size")
            .split(';')
            .next()
            .unwrap()
            .trim();
        let size = usize::from_str_radix(size_str, 16).expect("hex chunk size");
        src = &src[pos + 2..];
        if size == 0 {
            break;
        }
        assert!(src.len() >= size + 2, "truncated chunked body");
        out.extend_from_slice(&src[..size]);
        assert_eq!(&src[size..size + 2], b"\r\n");
        src = &src[size + 2..];
    }
    out
}

#[derive(Debug, Clone)]
struct SseEvent {
    id: Option<String>,
    event: String,
    data: String,
}

struct SseClient {
    reader: AsyncBufReader<TcpStream>,
    chunked: bool,
    chunk_remaining: usize,
    eof: bool,
    line_buf: Vec<u8>,
}

impl SseClient {
    async fn connect(addr: SocketAddr, path: &str) -> (u16, HashMap<String, String>, Self) {
        let mut stream = TcpStream::connect(addr).await.expect("connect SSE");
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: text/event-stream\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();

        let mut reader = AsyncBufReader::new(stream);
        let mut status_line = String::new();
        reader.read_line(&mut status_line).await.unwrap();
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .expect("status code")
            .parse()
            .expect("numeric status");

        let mut headers = HashMap::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            if line == "\r\n" || line == "\n" || line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        let chunked = headers
            .get("transfer-encoding")
            .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));

        (
            status,
            headers,
            Self {
                reader,
                chunked,
                chunk_remaining: 0,
                eof: false,
                line_buf: Vec::new(),
            },
        )
    }

    async fn read_decoded_bytes(&mut self, dst: &mut [u8]) -> usize {
        if self.eof {
            return 0;
        }
        if !self.chunked {
            let n = self.reader.read(dst).await.unwrap();
            if n == 0 {
                self.eof = true;
            }
            return n;
        }
        loop {
            if self.chunk_remaining > 0 {
                let to_read = dst.len().min(self.chunk_remaining);
                let n = self.reader.read(&mut dst[..to_read]).await.unwrap();
                if n == 0 {
                    self.eof = true;
                    return 0;
                }
                self.chunk_remaining -= n;
                if self.chunk_remaining == 0 {
                    let mut crlf = [0u8; 2];
                    self.reader.read_exact(&mut crlf).await.unwrap();
                }
                return n;
            }
            let mut size_line = String::new();
            let n = self.reader.read_line(&mut size_line).await.unwrap();
            if n == 0 {
                self.eof = true;
                return 0;
            }
            let trimmed = size_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let size_hex = trimmed.split(';').next().unwrap().trim();
            let size = usize::from_str_radix(size_hex, 16).unwrap_or_else(|e| {
                panic!("bad chunk size `{size_hex}`: {e}");
            });
            if size == 0 {
                // Consume trailing CRLF after zero chunk.
                let mut trailer = String::new();
                let _ = self.reader.read_line(&mut trailer).await;
                self.eof = true;
                return 0;
            }
            self.chunk_remaining = size;
        }
    }

    async fn next_line(&mut self) -> Option<String> {
        loop {
            if let Some(pos) = self.line_buf.iter().position(|&b| b == b'\n') {
                let mut line: Vec<u8> = self.line_buf.drain(..=pos).collect();
                if line.ends_with(b"\n") {
                    line.pop();
                }
                if line.ends_with(b"\r") {
                    line.pop();
                }
                return Some(String::from_utf8_lossy(&line).into_owned());
            }
            let mut tmp = [0u8; 4096];
            let n = self.read_decoded_bytes(&mut tmp).await;
            if n == 0 {
                if !self.line_buf.is_empty() {
                    let line = std::mem::take(&mut self.line_buf);
                    return Some(String::from_utf8_lossy(&line).into_owned());
                }
                return None;
            }
            self.line_buf.extend_from_slice(&tmp[..n]);
        }
    }

    async fn next_event(&mut self, timeout: Duration) -> Option<SseEvent> {
        tokio::time::timeout(timeout, async {
            let mut id: Option<String> = None;
            let mut event: Option<String> = None;
            let mut data_lines: Vec<String> = Vec::new();

            while let Some(line) = self.next_line().await {
                if line.is_empty() {
                    if event.is_some() || !data_lines.is_empty() {
                        return Some(SseEvent {
                            id: id.take(),
                            event: event.take().unwrap_or_else(|| "message".to_string()),
                            data: data_lines.join("\n"),
                        });
                    }
                    continue;
                }
                if line.starts_with(':') {
                    continue;
                }
                if let Some(val) = line.strip_prefix("event:") {
                    event = Some(val.trim_start().to_string());
                } else if let Some(val) = line.strip_prefix("data:") {
                    data_lines.push(val.trim_start().to_string());
                } else if let Some(val) = line.strip_prefix("id:") {
                    id = Some(val.trim_start().to_string());
                }
            }
            if event.is_some() || !data_lines.is_empty() {
                Some(SseEvent {
                    id,
                    event: event.unwrap_or_else(|| "message".to_string()),
                    data: data_lines.join("\n"),
                })
            } else {
                None
            }
        })
        .await
        .expect("timed out waiting for SSE event")
    }
}

// --- Test Repo Helpers ---

fn init_temp_git_repo() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .output()
            .expect("git command");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-b", "main-v2"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test User"]);
    fs::write(dir.path().join("README.md"), "# temp repo\n").unwrap();
    run(&["add", "README.md"]);
    run(&["commit", "-m", "init"]);

    let svc = Service::for_repo(dir.path().to_path_buf(), "user".to_string(), None).unwrap();
    svc.init(false).unwrap();
    dir
}

fn start_test_server(repo_root: &Path) -> RunningWebServer {
    spawn_web_server_with_options(
        WebServerConfig {
            repo_root: repo_root.to_path_buf(),
            host: "127.0.0.1".to_string(),
            port: 0,
            ui_dir: None,
        },
        UiAssetSource::FallbackSetupPage,
        Duration::from_secs(2),
    )
    .expect("spawn test web server")
}

// --- 1. Overview, Build Detail, Messages, Post + Wakes, Ack & Extractor Rejections ---

#[tokio::test]
async fn overview_build_detail_messages_post_wakes_ack_and_extractor_rejections() {
    let repo = init_temp_git_repo();
    let db_path = board_db_path(repo.path());
    let mut board = Board::open_and_init(&db_path).unwrap();

    let ticket = board
        .create_ticket("Implement API", "Full ticket body", "ready", "main-v2")
        .unwrap();
    let build = board
        .create_build(
            "api-srv",
            Some(&ticket.id),
            "main-v2",
            "ab/api-srv",
            "/tmp/wt/api-srv",
            Some("deadbeef1234"),
            20,
        )
        .unwrap();
    board
        .set_pinned_summary("build-api-srv", "Pinned rolling status")
        .unwrap();

    let job = board
        .enqueue_specialist_job(&build.id, "coder", None, "implement", true, false)
        .unwrap();
    let run = board
        .start_turn_run(
            Some("trn_active_1"),
            "lead:api-srv",
            Some(&build.id),
            "claude",
            Some("sonnet"),
            None,
        )
        .unwrap();

    let m_gen_1 = board
        .post_message("general", None, "director", "Hello @user check this", &[])
        .unwrap();
    let _m_gen_2 = board
        .post_message("general", Some(m_gen_1.id), "director", "Thread reply", &[])
        .unwrap();
    let _m_esc = board
        .post_message("escalations", None, "lead:api-srv", "Need help @user", &[])
        .unwrap();
    let _m_mrg = board
        .post_message("merges", None, "lead:api-srv", "Ready to merge", &[])
        .unwrap();
    let m_bld = board
        .post_message("build-api-srv", None, "lead:api-srv", "Kickoff note", &[])
        .unwrap();

    let server = start_test_server(repo.path());

    // 1. GET /api/overview
    let res = http_request(server.addr, "GET", "/api/overview", &[], None).await;
    assert_eq!(res.status, 200);
    assert_eq!(res.header("x-content-type-options"), Some("nosniff"));
    let ov = res.json();
    assert_eq!(ov["base_branch"], "main-v2");
    assert_eq!(ov["director_mode"], "reactive");
    assert_eq!(ov["builds"].as_array().unwrap().len(), 1);
    assert_eq!(ov["builds"][0]["slug"], "api-srv");
    assert_eq!(ov["tickets"].as_array().unwrap().len(), 1);
    assert_eq!(ov["active_turn_runs"].as_array().unwrap().len(), 1);
    assert_eq!(ov["active_turn_runs"][0]["id"], run.id);
    assert!(ov["pending_wake_count"].as_u64().unwrap() >= 2);

    let channels = ov["channels"].as_array().unwrap();
    let ch_ids: Vec<&str> = channels.iter().map(|c| c["id"].as_str().unwrap()).collect();
    assert_eq!(
        ch_ids,
        vec![
            "general",
            "intake",
            "merges",
            "escalations",
            "build-api-srv"
        ]
    );

    let ch_by_id = |id: &str| channels.iter().find(|c| c["id"] == id).unwrap();
    assert_eq!(ch_by_id("general")["unread_count"], 2);
    assert_eq!(ch_by_id("general")["mention_count"], 1);
    assert_eq!(ch_by_id("general")["attention"], true);
    assert_eq!(ch_by_id("general")["attention_reasons"], json!(["mention"]));

    assert_eq!(ch_by_id("escalations")["unread_count"], 1);
    assert_eq!(ch_by_id("escalations")["mention_count"], 1);
    assert_eq!(ch_by_id("escalations")["attention"], true);
    assert_eq!(
        ch_by_id("escalations")["attention_reasons"],
        json!(["escalation", "mention"])
    );

    assert_eq!(ch_by_id("merges")["unread_count"], 1);
    assert_eq!(ch_by_id("merges")["attention"], true);
    assert_eq!(ch_by_id("merges")["attention_reasons"], json!(["merge"]));

    assert_eq!(ch_by_id("build-api-srv")["unread_count"], 1);
    assert_eq!(ch_by_id("build-api-srv")["attention"], false);

    // 2. GET /api/builds/{slug} & 404
    let res = http_request(server.addr, "GET", "/api/builds/api-srv", &[], None).await;
    assert_eq!(res.status, 200);
    let bd = res.json();
    assert_eq!(bd["build"]["id"], build.id);
    assert_eq!(bd["ticket"]["id"], ticket.id);
    assert_eq!(bd["channel"]["id"], "build-api-srv");
    assert_eq!(bd["specialist_jobs"][0]["id"], job.id);
    assert_eq!(bd["turn_runs"][0]["id"], run.id);

    let res = http_request(server.addr, "GET", "/api/builds/missing", &[], None).await;
    assert_eq!(res.status, 404);
    assert!(
        res.header("content-type")
            .unwrap()
            .contains("application/json")
    );
    assert!(res.json()["error"].as_str().unwrap().contains("missing"));

    // 3. GET /api/channels/{id}/messages with filters, %23 encoding, 404 & 400 JSON rejections
    let res = http_request(
        server.addr,
        "GET",
        "/api/channels/%23build-api-srv/messages",
        &[],
        None,
    )
    .await;
    assert_eq!(res.status, 200);
    let cm = res.json();
    assert_eq!(cm["pinned_summary"], "Pinned rolling status");
    assert_eq!(cm["messages"].as_array().unwrap().len(), 1);
    assert_eq!(cm["messages"][0]["id"], m_bld.id);

    let res = http_request(
        server.addr,
        "GET",
        &format!("/api/channels/general/messages?thread={}", m_gen_1.id),
        &[],
        None,
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(res.json()["messages"].as_array().unwrap().len(), 2);

    let res = http_request(
        server.addr,
        "GET",
        &format!(
            "/api/channels/general/messages?since={}&limit=1",
            m_gen_1.id
        ),
        &[],
        None,
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(res.json()["messages"].as_array().unwrap().len(), 1);

    // Unknown/cross-channel ?thread= -> 404
    let res = http_request(
        server.addr,
        "GET",
        &format!("/api/channels/general/messages?thread={}", m_bld.id),
        &[],
        None,
    )
    .await;
    assert_eq!(res.status, 404);
    let res = http_request(
        server.addr,
        "GET",
        "/api/channels/general/messages?thread=999999",
        &[],
        None,
    )
    .await;
    assert_eq!(res.status, 404);

    // Invalid query params -> 400 JSON ApiError (never 422 / text/plain)
    for bad_q in [
        "/api/channels/general/messages?limit=abc",
        "/api/channels/general/messages?limit=0",
        "/api/channels/general/messages?since=-1",
        "/api/channels/general/messages?thread=abc",
        "/api/channels/general/messages?thread=0",
    ] {
        let r = http_request(server.addr, "GET", bad_q, &[], None).await;
        assert_eq!(r.status, 400, "expected 400 for {bad_q}, got {}", r.status);
        assert!(
            r.header("content-type")
                .unwrap()
                .contains("application/json"),
            "expected JSON content-type for {bad_q}"
        );
        assert!(r.json()["error"].is_string());
    }

    // 4. POST /api/channels/{id}/messages — extractor rejections + user-only post + wakes
    for bad_payload in [
        "{not json",
        r#"{"body": 123}"#,
        r#"{}"#,
        r#"{"body": "   "}"#,
        &format!(r#"{{"body":"hi","thread_id":{}}}"#, m_bld.id),
        r#"{"body":"hi","thread_id":999999}"#,
        r#"{"body":"hi","thread_id":0}"#,
    ] {
        let r = http_request(
            server.addr,
            "POST",
            "/api/channels/general/messages",
            &[("Content-Type", "application/json")],
            Some(bad_payload.as_bytes()),
        )
        .await;
        assert_eq!(
            r.status,
            400,
            "expected 400 (not 422) for payload {bad_payload}, got {} ({})",
            r.status,
            r.text()
        );
        assert!(
            r.header("content-type")
                .unwrap()
                .contains("application/json")
        );
        assert!(r.json()["error"].is_string());
    }

    let r = http_request(
        server.addr,
        "POST",
        "/api/channels/nonexistent/messages",
        &[("Content-Type", "application/json")],
        Some(br#"{"body":"hello"}"#),
    )
    .await;
    assert_eq!(r.status, 404);

    // Valid post with spoofed actor field ignored -> posted strictly as `user` and enqueues wake.
    let wakes_before = board
        .list_pending_wakes(Some("lead:api-srv"))
        .unwrap()
        .len();
    let r = http_request(
        server.addr,
        "POST",
        "/api/channels/build-api-srv/messages",
        &[("Content-Type", "application/json")],
        Some(
            format!(
                r#"{{"body":"@lead please proceed","thread_id":{},"actor":"director"}}"#,
                m_bld.id
            )
            .as_bytes(),
        ),
    )
    .await;
    assert_eq!(r.status, 201);
    let posted = r.json();
    assert_eq!(posted["author"], "user");
    assert_eq!(posted["channel_id"], "build-api-srv");
    assert_eq!(posted["thread_id"], m_bld.id);

    let wakes_after = board
        .list_pending_wakes(Some("lead:api-srv"))
        .unwrap()
        .len();
    assert_eq!(wakes_after, wakes_before + 1);

    // Reply-to-reply flattens to root thread_id.
    let posted_id = posted["id"].as_i64().unwrap();
    let r2 = http_request(
        server.addr,
        "POST",
        "/api/channels/build-api-srv/messages",
        &[("Content-Type", "application/json")],
        Some(format!(r#"{{"body":"nested reply","thread_id":{posted_id}}}"#).as_bytes()),
    )
    .await;
    assert_eq!(r2.status, 201);
    assert_eq!(r2.json()["thread_id"], m_bld.id);

    // 5. POST /api/channels/{id}/ack (empty body, {}, explicit, clamping, 400, 404)
    let bad_ack = http_request(
        server.addr,
        "POST",
        "/api/channels/general/ack",
        &[("Content-Type", "application/json")],
        Some(b"{bad"),
    )
    .await;
    assert_eq!(bad_ack.status, 400);
    assert!(bad_ack.json()["error"].is_string());

    let neg_ack = http_request(
        server.addr,
        "POST",
        "/api/channels/general/ack",
        &[("Content-Type", "application/json")],
        Some(br#"{"last_message_id": -5}"#),
    )
    .await;
    assert_eq!(neg_ack.status, 400);

    let miss_ack = http_request(server.addr, "POST", "/api/channels/nope/ack", &[], None).await;
    assert_eq!(miss_ack.status, 404);

    // Huge last_message_id is clamped to latest_message_id.
    let latest_gen = board.latest_message_id("general").unwrap();
    let clamp_ack = http_request(
        server.addr,
        "POST",
        "/api/channels/general/ack",
        &[("Content-Type", "application/json")],
        Some(format!(r#"{{"last_message_id": {}}}"#, i64::MAX).as_bytes()),
    )
    .await;
    assert_eq!(clamp_ack.status, 200);
    let ack_json = clamp_ack.json();
    assert_eq!(ack_json["actor"], "user");
    assert_eq!(ack_json["last_read_message_id"], latest_gen);
    assert_eq!(ack_json["unread_count"], 0);

    // Empty body (no Content-Type) acks escalations cleanly.
    let empty_ack = http_request(
        server.addr,
        "POST",
        "/api/channels/escalations/ack",
        &[],
        None,
    )
    .await;
    assert_eq!(empty_ack.status, 200);
    assert_eq!(empty_ack.json()["unread_count"], 0);

    // `{}` acks merges cleanly.
    let obj_ack = http_request(
        server.addr,
        "POST",
        "/api/channels/merges/ack",
        &[("Content-Type", "application/json")],
        Some(b"{}"),
    )
    .await;
    assert_eq!(obj_ack.status, 200);
    assert_eq!(obj_ack.json()["unread_count"], 0);

    // Overview now shows zero attention across acked channels.
    let ov2 = http_request(server.addr, "GET", "/api/overview", &[], None)
        .await
        .json();
    for id in ["general", "escalations", "merges"] {
        let ch = ov2["channels"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == id)
            .unwrap();
        assert_eq!(ch["unread_count"], 0, "expected 0 unread on {id}");
        assert_eq!(ch["attention"], false, "expected no attention on {id}");
    }

    server.shutdown_and_join().unwrap();
}

// --- 2. Receipts Completeness (>9 MiB Streaming Regression) & Artifact Containment ---

#[tokio::test]
async fn receipts_full_streaming_over_9mib_and_artifact_containment() {
    let repo = init_temp_git_repo();
    let db_path = board_db_path(repo.path());
    let mut board = Board::open_and_init(&db_path).unwrap();

    let build = board
        .create_build(
            "rcpt-test",
            None,
            "main-v2",
            "ab/rcpt-test",
            "/tmp/wt/rcpt-test",
            Some("abc123"),
            10,
        )
        .unwrap();

    let verify_dir = artifacts_dir(repo.path()).join("verify");
    fs::create_dir_all(&verify_dir).unwrap();

    // Build a >9 MiB verification log with start/middle/end sentinels, multi-byte UTF-8, and JSON escapes.
    let mut big_log = String::with_capacity(9_600_000);
    big_log.push_str("=== START-SENTINEL \"quoted\" \\path\\to\\file \t\r\n");
    let line = "0123456789abcdef \"verify\" \\ é € 🚀 line output\n";
    while big_log.len() < 4_800_000 {
        big_log.push_str(line);
    }
    big_log.push_str("=== MIDDLE-SENTINEL-MARKER ===\n");
    while big_log.len() < 9_500_000 {
        big_log.push_str(line);
    }
    big_log.push_str("=== END-SENTINEL-FINAL-OK ===\n");
    assert!(big_log.len() > 9 * 1024 * 1024);

    let big_rel = "verify/big_9mib.log";
    fs::write(artifacts_dir(repo.path()).join(big_rel), &big_log).unwrap();

    let receipt = board
        .record_verify_receipt(
            &build.id,
            "commit111",
            "tree111",
            true,
            true,
            &[CommandResultRecord {
                cmd: "cargo test".to_string(),
                exit_code: 0,
                duration_ms: 420,
            }],
            big_rel,
        )
        .unwrap();

    // Traversal receipt (tampered DB log_path).
    let bad_traversal = board
        .record_verify_receipt(
            &build.id,
            "commit222",
            "tree222",
            true,
            true,
            &[],
            "../board.db",
        )
        .unwrap();

    // Symlink escape receipt.
    let outside = TempDir::new().unwrap();
    let secret_file = outside.path().join("outside_secret.txt");
    fs::write(&secret_file, "TOP_SECRET").unwrap();
    #[cfg(unix)]
    let bad_symlink = {
        std::os::unix::fs::symlink(&secret_file, verify_dir.join("escape.log")).unwrap();
        Some(
            board
                .record_verify_receipt(
                    &build.id,
                    "commit333",
                    "tree333",
                    true,
                    true,
                    &[],
                    "verify/escape.log",
                )
                .unwrap(),
        )
    };

    let server = start_test_server(repo.path());

    // Fetch complete >9 MiB receipt and verify exact byte-for-byte equality (no truncation).
    let res = http_request(
        server.addr,
        "GET",
        &format!("/api/receipts/{}", receipt.id),
        &[],
        None,
    )
    .await;
    assert_eq!(res.status, 200);
    assert!(
        res.header("content-type")
            .unwrap()
            .contains("application/json")
    );
    let parsed = res.json();
    assert_eq!(parsed["receipt"]["id"], receipt.id);
    assert_eq!(parsed["log_available"], true);
    let returned_log = parsed["log"].as_str().expect("string log");
    assert_eq!(returned_log.len(), big_log.len());
    assert_eq!(returned_log, big_log);

    // 404 on unknown receipt.
    let miss = http_request(server.addr, "GET", "/api/receipts/vfy_missing", &[], None).await;
    assert_eq!(miss.status, 404);

    // 403 on ../ traversal.
    let trav = http_request(
        server.addr,
        "GET",
        &format!("/api/receipts/{}", bad_traversal.id),
        &[],
        None,
    )
    .await;
    assert_eq!(trav.status, 403);

    // 403 on symlink escape.
    #[cfg(unix)]
    if let Some(sym_rcpt) = bad_symlink {
        let sym = http_request(
            server.addr,
            "GET",
            &format!("/api/receipts/{}", sym_rcpt.id),
            &[],
            None,
        )
        .await;
        assert_eq!(sym.status, 403);
    }

    // Stalled / non-reading client mid-way through streaming >9 MiB receipt must not hang shutdown.
    let mut stalled_stream = TcpStream::connect(server.addr).await.unwrap();
    let req = format!(
        "GET /api/receipts/{} HTTP/1.1\r\nHost: {}\r\n\r\n",
        receipt.id, server.addr
    );
    stalled_stream.write_all(req.as_bytes()).await.unwrap();
    stalled_stream.flush().await.unwrap();
    let mut hdr = [0u8; 128];
    let n = tokio::time::timeout(Duration::from_secs(3), stalled_stream.read(&mut hdr))
        .await
        .expect("receipt header timeout")
        .unwrap();
    assert!(n > 0);
    assert!(String::from_utf8_lossy(&hdr[..n]).starts_with("HTTP/1.1 200"));
    tokio::time::sleep(Duration::from_millis(150)).await;

    let (done_tx, done_rx) = std_mpsc::sync_channel::<Result<(), String>>(1);
    thread::spawn(move || {
        let _ = done_tx.send(server.shutdown_and_join().map_err(|e| format!("{e:#}")));
    });
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("receipt file-stream shutdown hung past 5s watchdog")
        .unwrap();
    drop(stalled_stream);
}

// --- 3. Run Detail & Live SSE Turn Streaming ---

#[tokio::test]
async fn run_detail_and_live_sse_turn_streaming() {
    let repo = init_temp_git_repo();
    let db_path = board_db_path(repo.path());
    let mut board = Board::open_and_init(&db_path).unwrap();

    let run = board
        .start_turn_run(
            Some("trn_live_sse"),
            "coder:web",
            None,
            "claude",
            Some("sonnet"),
            Some("runs/trn_live_sse.log"),
        )
        .unwrap();

    let bad_run = board
        .start_turn_run(
            Some("trn_escape"),
            "coder:web",
            None,
            "claude",
            None,
            Some("../board.db"),
        )
        .unwrap();

    let server = start_test_server(repo.path());

    // Transcript not yet created -> transcript_available: false.
    let pre = http_request(
        server.addr,
        "GET",
        &format!("/api/runs/{}", run.id),
        &[],
        None,
    )
    .await;
    assert_eq!(pre.status, 200);
    assert_eq!(pre.json()["transcript_available"], false);

    // Invalid ?raw= -> 400 JSON.
    let bad_q = http_request(
        server.addr,
        "GET",
        &format!("/api/runs/{}?raw=notabool", run.id),
        &[],
        None,
    )
    .await;
    assert_eq!(bad_q.status, 400);
    assert!(bad_q.json()["error"].is_string());

    // 403 on escaped transcript_path for both REST and SSE.
    assert_eq!(
        http_request(
            server.addr,
            "GET",
            &format!("/api/runs/{}", bad_run.id),
            &[],
            None
        )
        .await
        .status,
        403
    );
    assert_eq!(
        http_request(
            server.addr,
            "GET",
            &format!("/api/runs/{}/stream", bad_run.id),
            &[],
            None
        )
        .await
        .status,
        403
    );

    // 404 on unknown turn_id.
    assert_eq!(
        http_request(server.addr, "GET", "/api/runs/trn_missing", &[], None)
            .await
            .status,
        404
    );
    assert_eq!(
        http_request(
            server.addr,
            "GET",
            "/api/runs/trn_missing/stream",
            &[],
            None
        )
        .await
        .status,
        404
    );

    // Write initial v2 transcript header + 1 initial event before SSE connects.
    let runs_dir = artifacts_dir(repo.path()).join("runs");
    fs::create_dir_all(&runs_dir).unwrap();
    let log_file = runs_dir.join("trn_live_sse.log");
    let init_line = r#"{"type":"system","subtype":"init","session_id":"sess-1","model":"sonnet"}"#;
    fs::write(
        &log_file,
        format!("{TRANSCRIPT_HEADER_PREFIX}\n{TRANSCRIPT_FORMAT_V2}\n{STREAM_MARKER}\nout| {init_line}\n"),
    )
    .unwrap();

    // Connect SSE while turn is active.
    let (status, headers, mut sse) =
        SseClient::connect(server.addr, &format!("/api/runs/{}/stream", run.id)).await;
    assert_eq!(status, 200);
    assert!(
        headers
            .get("content-type")
            .unwrap()
            .contains("text/event-stream")
    );

    // 1. Offset-0 replay event arrives.
    let ev1 = sse
        .next_event(Duration::from_secs(5))
        .await
        .expect("init turn_event");
    assert_eq!(ev1.event, "turn_event");
    assert_eq!(ev1.id.as_deref(), Some("1"));
    let ev1_json: Value = serde_json::from_str(&ev1.data).unwrap();
    assert_eq!(ev1_json["kind"], "init");

    // 2. Append live assistant text line while SSE is connected.
    {
        let mut f = OpenOptions::new().append(true).open(&log_file).unwrap();
        writeln!(
            f,
            r#"out| {{"type":"assistant","message":{{"content":[{{"type":"text","text":"Working live..."}}]}}}}"#
        )
        .unwrap();
        f.flush().unwrap();
    }
    let ev2 = sse
        .next_event(Duration::from_secs(5))
        .await
        .expect("live text turn_event");
    assert_eq!(ev2.event, "turn_event");
    assert_eq!(ev2.id.as_deref(), Some("2"));
    let ev2_json: Value = serde_json::from_str(&ev2.data).unwrap();
    assert_eq!(ev2_json["kind"], "text");
    assert_eq!(ev2_json["text"], "Working live...");

    // 3. Append final result line and mark turn finished -> final event + turn_done + EOF.
    {
        let mut f = OpenOptions::new().append(true).open(&log_file).unwrap();
        writeln!(
            f,
            r#"out| {{"type":"result","subtype":"success","result":"All done","duration_ms":321}}"#
        )
        .unwrap();
        f.flush().unwrap();
    }
    board
        .finish_turn_run(&run.id, Some(0), 321, Some("runs/trn_live_sse.log"), None)
        .unwrap();

    let ev3 = sse
        .next_event(Duration::from_secs(5))
        .await
        .expect("result turn_event");
    assert_eq!(ev3.event, "turn_event");
    assert_eq!(ev3.id.as_deref(), Some("3"));
    let ev3_json: Value = serde_json::from_str(&ev3.data).unwrap();
    assert_eq!(ev3_json["kind"], "result");

    let done = sse
        .next_event(Duration::from_secs(5))
        .await
        .expect("turn_done");
    assert_eq!(done.event, "turn_done");
    let done_json: Value = serde_json::from_str(&done.data).unwrap();
    assert_eq!(done_json["events_emitted"], 3);
    assert!(done_json["turn_run"]["ended_at"].is_string());

    // Stream closes cleanly after turn_done.
    assert!(sse.next_event(Duration::from_secs(3)).await.is_none());

    // 4. Reconnect to finished turn -> replays all 3 events + immediate turn_done + EOF.
    let (status2, _, mut sse2) =
        SseClient::connect(server.addr, &format!("/api/runs/{}/stream", run.id)).await;
    assert_eq!(status2, 200);
    let mut replayed = Vec::new();
    while let Some(ev) = sse2.next_event(Duration::from_secs(5)).await {
        replayed.push(ev);
    }
    assert_eq!(replayed.len(), 4);
    assert_eq!(replayed[0].event, "turn_event");
    assert_eq!(replayed[1].event, "turn_event");
    assert_eq!(replayed[2].event, "turn_event");
    assert_eq!(replayed[3].event, "turn_done");

    // 5. GET /api/runs/{turn_id}?raw=false and ?raw=true.
    let detail = http_request(
        server.addr,
        "GET",
        &format!("/api/runs/{}", run.id),
        &[],
        None,
    )
    .await
    .json();
    assert_eq!(detail["transcript_available"], true);
    assert_eq!(detail["events"].as_array().unwrap().len(), 3);
    assert!(detail["raw_log"].is_null());

    let detail_raw = http_request(
        server.addr,
        "GET",
        &format!("/api/runs/{}?raw=true", run.id),
        &[],
        None,
    )
    .await
    .json();
    assert_eq!(detail_raw["transcript_available"], true);
    assert_eq!(detail_raw["events"].as_array().unwrap().len(), 3);
    assert_eq!(
        detail_raw["raw_log"].as_str().unwrap(),
        fs::read_to_string(&log_file).unwrap()
    );

    // 6. Revalidate transcript containment on subsequent SSE polls (symlink created after connect -> stream_error).
    #[cfg(unix)]
    {
        let swap_run = board
            .start_turn_run(
                Some("trn_symlink_swap"),
                "coder:web",
                None,
                "claude",
                None,
                Some("runs/trn_symlink_swap.log"),
            )
            .unwrap();
        let (st, _, mut swap_sse) =
            SseClient::connect(server.addr, &format!("/api/runs/{}/stream", swap_run.id)).await;
        assert_eq!(st, 200);

        let outside = TempDir::new().unwrap();
        let secret = outside.path().join("secret.log");
        fs::write(&secret, "SECRET").unwrap();
        std::os::unix::fs::symlink(&secret, runs_dir.join("trn_symlink_swap.log")).unwrap();

        let err_ev = swap_sse
            .next_event(Duration::from_secs(5))
            .await
            .expect("expected stream_error event on symlink swap");
        assert_eq!(err_ev.event, "stream_error");
        let err_json: Value = serde_json::from_str(&err_ev.data).unwrap();
        assert!(err_json["error"].as_str().unwrap().contains("escapes"));
        assert!(swap_sse.next_event(Duration::from_secs(3)).await.is_none());
    }

    server.shutdown_and_join().unwrap();
}

// --- 4. Board Events SSE Delta Stream, Config Edits & Active Turn Older Than 50 Runs ---

#[tokio::test]
async fn board_events_sse_deltas_config_edits_and_active_turn_older_than_50_runs() {
    let repo = init_temp_git_repo();
    let db_path = board_db_path(repo.path());
    let mut board = Board::open_and_init(&db_path).unwrap();

    let build = board
        .create_build(
            "sse-bld",
            None,
            "main-v2",
            "ab/sse-bld",
            "/tmp/wt/sse-bld",
            Some("sha0"),
            10,
        )
        .unwrap();

    // Start an active turn BEFORE creating 55 newer finished runs so it falls outside
    // `list_turn_runs(None, 50)`!
    let old_active = board
        .start_turn_run(
            Some("trn_old_active"),
            "lead:sse-bld",
            Some(&build.id),
            "claude",
            None,
            None,
        )
        .unwrap();
    for i in 0..55 {
        let r = board
            .start_turn_run(
                Some(&format!("trn_newer_{i:03}")),
                "coder:sse-bld",
                Some(&build.id),
                "codex",
                None,
                None,
            )
            .unwrap();
        board
            .finish_turn_run(&r.id, Some(0), 10, None, None)
            .unwrap();
    }

    // Confirm `trn_old_active` is indeed outside the recent-50 window.
    let recent50 = board.list_turn_runs(None, 50).unwrap();
    assert!(!recent50.iter().any(|r| r.id == old_active.id));

    let server = start_test_server(repo.path());

    let (status, _, mut sse) = SseClient::connect(server.addr, "/api/events").await;
    assert_eq!(status, 200);

    // 1. Post a message -> expect `message` and `board_update` including "messages".
    let post = http_request(
        server.addr,
        "POST",
        "/api/channels/general/messages",
        &[("Content-Type", "application/json")],
        Some(br#"{"body":"Hello live board!"}"#),
    )
    .await;
    assert_eq!(post.status, 201);
    let posted_id = post.json()["id"].as_i64().unwrap();

    let mut saw_message = false;
    let mut saw_board_messages = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while (!saw_message || !saw_board_messages) && Instant::now() < deadline {
        let ev = sse
            .next_event(Duration::from_secs(3))
            .await
            .expect("SSE event");
        let val: Value = serde_json::from_str(&ev.data).unwrap();
        if ev.event == "message" && val["id"] == posted_id {
            saw_message = true;
        }
        if ev.event == "board_update"
            && val["reasons"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r == "messages")
        {
            saw_board_messages = true;
        }
    }
    assert!(saw_message && saw_board_messages);

    // 2. Rapid same-timestamp update to builds.summary & blocked_reason -> board_update("builds").
    board
        .conn()
        .execute(
            "UPDATE builds SET summary = 'Rapid edit', blocked_reason = 'needs check' WHERE id = ?1",
            rusqlite::params![build.id],
        )
        .unwrap();
    let mut saw_builds = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !saw_builds && Instant::now() < deadline {
        let ev = sse
            .next_event(Duration::from_secs(3))
            .await
            .expect("SSE event");
        if ev.event == "board_update" {
            let val: Value = serde_json::from_str(&ev.data).unwrap();
            if val["reasons"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r == "builds")
            {
                saw_builds = true;
            }
        }
    }
    assert!(saw_builds);

    // 3. Edit director.mode in autobuild.toml -> board_update("config").
    let cfg_path = repo.path().join("autobuild.toml");
    let raw_cfg = fs::read_to_string(&cfg_path).unwrap();
    let updated_cfg = raw_cfg.replace("mode = \"reactive\"", "mode = \"interactive\"");
    assert_ne!(raw_cfg, updated_cfg);
    fs::write(&cfg_path, updated_cfg).unwrap();

    let mut saw_config = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !saw_config && Instant::now() < deadline {
        let ev = sse
            .next_event(Duration::from_secs(3))
            .await
            .expect("SSE event");
        if ev.event == "board_update" {
            let val: Value = serde_json::from_str(&ev.data).unwrap();
            if val["reasons"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r == "config")
            {
                saw_config = true;
            }
        }
    }
    assert!(saw_config);

    // 4. Finish `trn_old_active` (outside the recent-50 window) -> must emit turn_update with ended_at != null!
    board
        .finish_turn_run(&old_active.id, Some(0), 5000, None, None)
        .unwrap();

    let mut saw_old_turn_done = false;
    let mut saw_turns_reason = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while (!saw_old_turn_done || !saw_turns_reason) && Instant::now() < deadline {
        let ev = sse
            .next_event(Duration::from_secs(3))
            .await
            .expect("SSE event");
        let val: Value = serde_json::from_str(&ev.data).unwrap();
        if ev.event == "turn_update" && val["id"] == old_active.id && val["ended_at"].is_string() {
            saw_old_turn_done = true;
        }
        if ev.event == "board_update"
            && val["reasons"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r == "turns")
        {
            saw_turns_reason = true;
        }
    }
    assert!(
        saw_old_turn_done,
        "expected terminal turn_update for active turn older than 50 newer runs"
    );
    assert!(
        saw_turns_reason,
        "expected board_update with reason `turns`"
    );

    // Server shutdown promptly closes active /api/events SSE stream.
    let trigger = server.shutdown_trigger();
    let _ = trigger.send(true);
    let closed = tokio::time::timeout(Duration::from_secs(4), async {
        while sse.next_event(Duration::from_secs(3)).await.is_some() {}
    })
    .await;
    assert!(
        closed.is_ok(),
        "SSE stream should close promptly on shutdown"
    );
    server.shutdown_and_join().unwrap();
}

#[tokio::test]
async fn board_events_sse_baseline_never_misses_immediate_post() {
    let repo = init_temp_git_repo();
    let db_path = board_db_path(repo.path());
    let mut board = Board::open_and_init(&db_path).unwrap();
    let server = start_test_server(repo.path());

    // Across multiple back-to-back subscriptions, write directly to SQLite immediately
    // upon receiving HTTP 200 headers (zero delay) so any post-headers baseline query
    // would race and swallow the write. Every immediate mutation must be emitted.
    for iter in 0..8 {
        let (status, _, mut sse) = SseClient::connect(server.addr, "/api/events").await;
        assert_eq!(status, 200);

        let body = format!("Immediate post after headers #{iter}");
        let msg = board
            .post_message("general", None, "user", &body, &[])
            .unwrap();

        let mut saw_message = false;
        let mut saw_board_messages = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while (!saw_message || !saw_board_messages) && Instant::now() < deadline {
            let ev = sse
                .next_event(Duration::from_secs(3))
                .await
                .expect("expected SSE event for immediate post");
            let val: Value = serde_json::from_str(&ev.data).unwrap();
            if ev.event == "message" && val["id"] == msg.id && val["body"] == body {
                saw_message = true;
            }
            if ev.event == "board_update"
                && val["reasons"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r == "messages")
            {
                saw_board_messages = true;
            }
        }
        assert!(
            saw_message && saw_board_messages,
            "iteration {iter}: missed immediate post (msg={saw_message}, board_update={saw_board_messages})"
        );
    }

    server.shutdown_and_join().unwrap();
}

// --- 5. Clean Shutdown Under SSE Backpressure (Stalled / Non-Reading Client) ---

#[tokio::test]
async fn clean_shutdown_under_sse_backpressure_with_non_reading_client() {
    let repo = init_temp_git_repo();
    let db_path = board_db_path(repo.path());
    let mut board = Board::open_and_init(&db_path).unwrap();

    let run = board
        .start_turn_run(
            Some("trn_backpressure"),
            "coder:heavy",
            None,
            "claude",
            None,
            Some("runs/trn_backpressure.log"),
        )
        .unwrap();

    // Write ~6 MiB of events (~1500 events x ~4 KiB each) so both the bounded mpsc(64)
    // channel AND OS TCP socket buffers fill completely when the client stops reading.
    let runs_dir = artifacts_dir(repo.path()).join("runs");
    fs::create_dir_all(&runs_dir).unwrap();
    let log_path = runs_dir.join("trn_backpressure.log");
    {
        let mut f = fs::File::create(&log_path).unwrap();
        writeln!(f, "{TRANSCRIPT_HEADER_PREFIX}").unwrap();
        writeln!(f, "{TRANSCRIPT_FORMAT_V2}").unwrap();
        writeln!(f, "{STREAM_MARKER}").unwrap();
        let big_payload = "X".repeat(4096);
        for i in 0..1500 {
            writeln!(
                f,
                r#"out| {{"type":"assistant","message":{{"content":[{{"type":"text","text":"ev-{i}-{big_payload}"}}]}}}}"#
            )
            .unwrap();
        }
        f.flush().unwrap();
    }

    // Run both explicit `shutdown_and_join()` and `Drop` checks with bounded outer watchdogs.
    for use_drop in [false, true] {
        let server = spawn_web_server_with_options(
            WebServerConfig {
                repo_root: repo.path().to_path_buf(),
                host: "127.0.0.1".to_string(),
                port: 0,
                ui_dir: None,
            },
            UiAssetSource::FallbackSetupPage,
            Duration::from_millis(600),
        )
        .unwrap();

        let mut raw_stream = TcpStream::connect(server.addr).await.unwrap();
        let req = format!(
            "GET /api/runs/{}/stream HTTP/1.1\r\nHost: {}\r\nAccept: text/event-stream\r\n\r\n",
            run.id, server.addr
        );
        raw_stream.write_all(req.as_bytes()).await.unwrap();
        raw_stream.flush().await.unwrap();

        // Read ONLY the first small chunk containing HTTP response headers, then STOP reading
        // while keeping the TCP socket open.
        let mut hdr_buf = [0u8; 256];
        let n = tokio::time::timeout(Duration::from_secs(3), raw_stream.read(&mut hdr_buf))
            .await
            .expect("header read timeout")
            .unwrap();
        assert!(n > 0);
        let hdr_str = String::from_utf8_lossy(&hdr_buf[..n]);
        assert!(
            hdr_str.starts_with("HTTP/1.1 200"),
            "unexpected SSE response: {hdr_str}"
        );

        // Give the producer a moment to saturate the channel and TCP send buffer.
        tokio::time::sleep(Duration::from_millis(250)).await;

        // Run shutdown/drop on a dedicated thread guarded by an outer watchdog so a
        // regression can never hang the test runner.
        let (done_tx, done_rx) = std_mpsc::sync_channel::<Result<(), String>>(1);
        let started = Instant::now();
        thread::spawn(move || {
            let res = if use_drop {
                drop(server);
                Ok(())
            } else {
                server.shutdown_and_join().map_err(|e| format!("{e:#}"))
            };
            let _ = done_tx.send(res);
        });

        let outcome = done_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| {
                panic!(
                    "server shutdown (use_drop={use_drop}) hung past 5s watchdog with non-reading SSE client!"
                )
            });
        outcome.unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "shutdown exceeded bounded deadline"
        );
        drop(raw_stream);
    }
}

// --- 6. Static `--ui-dir`, Embedded Assets, Fallback Setup Page & Traversal Protection ---

#[tokio::test]
async fn static_ui_dir_embedded_fallback_and_traversal_protection() {
    let repo = init_temp_git_repo();

    // 1. External --ui-dir serving + SPA fallback + missing-asset 404 + traversal & symlink-escape 403.
    let ui_tmp = TempDir::new().unwrap();
    let ui_dir = ui_tmp.path().join("dist");
    let outside = ui_tmp.path().join("outside");
    fs::create_dir_all(ui_dir.join("assets")).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(
        ui_dir.join("index.html"),
        "<!doctype html><div id=\"app\">SPA</div>",
    )
    .unwrap();
    fs::write(ui_dir.join("assets").join("app.js"), "console.log('ok');").unwrap();
    fs::write(ui_dir.join("assets").join("style.css"), "body{color:black}").unwrap();
    fs::write(outside.join("secret.txt"), "SHOULD_NOT_LEAK").unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.join("secret.txt"), ui_dir.join("sym_secret.txt"))
            .unwrap();
        std::os::unix::fs::symlink(&outside, ui_dir.join("escape_dir")).unwrap();
    }

    let server = spawn_web_server(WebServerConfig {
        repo_root: repo.path().to_path_buf(),
        host: "127.0.0.1".to_string(),
        port: 0,
        ui_dir: Some(ui_dir.clone()),
    })
    .unwrap();

    let root = http_request(server.addr, "GET", "/", &[], None).await;
    assert_eq!(root.status, 200);
    assert_eq!(
        root.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(root.header("cache-control"), Some("no-cache"));
    assert_eq!(root.header("x-content-type-options"), Some("nosniff"));
    assert!(root.text().contains("SPA"));

    let js = http_request(server.addr, "GET", "/assets/app.js", &[], None).await;
    assert_eq!(js.status, 200);
    assert_eq!(
        js.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );
    assert_eq!(
        js.header("cache-control"),
        Some("public, max-age=31536000, immutable")
    );
    assert_eq!(js.text(), "console.log('ok');");

    let css = http_request(server.addr, "GET", "/assets/style.css", &[], None).await;
    assert_eq!(css.status, 200);
    assert_eq!(css.header("content-type"), Some("text/css; charset=utf-8"));

    // SPA fallback on regular and dotted build slug routes.
    for spa_route in ["/builds/my-slug", "/builds/v2.0", "/channels/general"] {
        let r = http_request(server.addr, "GET", spa_route, &[], None).await;
        assert_eq!(r.status, 200, "expected SPA fallback 200 for {spa_route}");
        assert!(r.text().contains("SPA"));
    }

    // Missing static asset extension -> 404 (not SPA HTML).
    let miss_js = http_request(server.addr, "GET", "/assets/missing.js", &[], None).await;
    assert_eq!(miss_js.status, 404);

    // Unmatched /api route -> JSON 404 (never SPA HTML).
    for api_miss in ["/api", "/api/nonexistent", "/api/builds/a/b/c"] {
        let r = http_request(server.addr, "GET", api_miss, &[], None).await;
        assert_eq!(r.status, 404, "expected 404 for {api_miss}");
        assert!(
            r.header("content-type")
                .unwrap()
                .contains("application/json")
        );
        assert!(r.json()["error"].is_string());
    }

    // Path traversal, mixed percent-encoded dot segments, encoded separators & symlink escapes -> 403.
    let mut forbidden_paths = vec![
        "/../secret",
        "/%2e%2e/secret",
        "/.%2e/secret",
        "/%2e./secret",
        "/%2e%2e%2fsecret",
        "/assets%2f..%2fsecret",
        "/foo%5csecret",
    ];
    #[cfg(unix)]
    {
        forbidden_paths.push("/sym_secret.txt");
        // Non-existent file under symlinked escape dir must be 403, NOT SPA fallback 200!
        forbidden_paths.push("/escape_dir/not_yet_created");
    }
    for p in forbidden_paths {
        let r = http_request(server.addr, "GET", p, &[], None).await;
        assert_eq!(
            r.status,
            403,
            "expected 403 Forbidden for `{p}`, got {} ({})",
            r.status,
            r.text()
        );
    }
    server.shutdown_and_join().unwrap();

    // 2. Embedded asset source path (`UiAssetSource::Embedded`).
    static EMBEDDED_FIXTURE: &[(&str, &[u8])] = &[
        ("assets/bundle.js", b"export const ok = true;"),
        ("index.html", b"<!doctype html><title>Embedded SPA</title>"),
    ];
    let emb_server = spawn_web_server_with_options(
        WebServerConfig {
            repo_root: repo.path().to_path_buf(),
            host: "127.0.0.1".to_string(),
            port: 0,
            ui_dir: None,
        },
        UiAssetSource::Embedded(EMBEDDED_FIXTURE),
        Duration::from_secs(2),
    )
    .unwrap();

    let r_idx = http_request(emb_server.addr, "GET", "/", &[], None).await;
    assert_eq!(r_idx.status, 200);
    assert!(r_idx.text().contains("Embedded SPA"));

    let r_js = http_request(emb_server.addr, "GET", "/assets/bundle.js", &[], None).await;
    assert_eq!(r_js.status, 200);
    assert_eq!(
        r_js.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );
    assert_eq!(r_js.text(), "export const ok = true;");

    let r_spa = http_request(emb_server.addr, "GET", "/builds/v2.0", &[], None).await;
    assert_eq!(r_spa.status, 200);
    assert!(r_spa.text().contains("Embedded SPA"));

    assert_eq!(
        http_request(emb_server.addr, "GET", "/assets/missing.js", &[], None)
            .await
            .status,
        404
    );
    assert_eq!(
        http_request(emb_server.addr, "GET", "/.%2e/secret", &[], None)
            .await
            .status,
        403
    );
    emb_server.shutdown_and_join().unwrap();

    // 3. Fallback setup page when no UI dir and no embedded assets.
    let fb_server = start_test_server(repo.path());
    let fb = http_request(fb_server.addr, "GET", "/", &[], None).await;
    assert_eq!(fb.status, 200);
    assert_eq!(fb.header("content-type"), Some("text/html; charset=utf-8"));
    let fb_html = fb.text();
    assert!(fb_html.contains("/api/overview"));
    assert!(fb_html.contains("npm run build"));
    assert!(fb_html.contains("--ui-dir"));
    assert_eq!(
        http_request(fb_server.addr, "GET", "/%2e%2e/secret", &[], None)
            .await
            .status,
        403
    );
    fb_server.shutdown_and_join().unwrap();
}

// --- 7. Binary Smoke (`ab ui --web --port 0`, `AB_UI_DIR` precedence, `ab up --web --ui-port 0` / `--no-ui`) ---

const SUBPROCESS_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

fn ab_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ab"))
}

fn send_sigint(pid: u32) {
    let status = Command::new("kill")
        .args(["-INT", &pid.to_string()])
        .status()
        .expect("send SIGINT via kill");
    assert!(status.success(), "kill -INT {pid} failed");
}

/// RAII wrapper around a spawned `ab` child process so failed assertions, panics, or
/// banner timeouts never leak a running background server/supervisor.
struct ChildGuard {
    child: Option<std::process::Child>,
}

impl ChildGuard {
    fn new(child: std::process::Child) -> Self {
        Self { child: Some(child) }
    }

    fn take_stderr(&mut self) -> std::process::ChildStderr {
        self.child
            .as_mut()
            .expect("child already reaped")
            .stderr
            .take()
            .expect("child stderr piped")
    }

    fn try_wait(&mut self) -> Option<std::process::ExitStatus> {
        self.child
            .as_mut()
            .expect("child already reaped")
            .try_wait()
            .expect("try_wait on subprocess")
    }

    /// Sends `SIGINT` and waits up to `timeout` for clean exit. Kills and reaps the
    /// child on timeout so a shutdown regression fails clearly instead of hanging.
    fn stop_and_wait_bounded(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let mut child = self.child.take().expect("child already reaped");
        let pid = child.id();
        send_sigint(pid);
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!(
                            "subprocess (pid={pid}) did not exit within {timeout:?} after SIGINT (killed)"
                        );
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("try_wait failed on subprocess (pid={pid}): {err}");
                }
            }
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if matches!(child.try_wait(), Ok(None) | Err(_)) {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }
}

/// Returns a cached directory containing failing stubs for real CLI runners (`claude`, `codex`,
/// `agy`) so isolated `ab` subprocess tests never silently invoke a host LLM CLI.
fn failing_runner_stub_dir() -> &'static Path {
    static STUB_DIR: OnceLock<TempDir> = OnceLock::new();
    STUB_DIR
        .get_or_init(|| {
            let dir = TempDir::new().expect("create failing runner stub dir");
            for name in ["claude", "codex", "agy"] {
                let path = dir.path().join(name);
                fs::write(
                    &path,
                    "#!/bin/sh\necho \"ERROR: real CLI runner '$0' invoked unexpectedly during isolated test\" >&2\nexit 97\n",
                )
                .expect("write failing runner stub");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mut perms = fs::metadata(&path).unwrap().permissions();
                    perms.set_mode(0o755);
                    fs::set_permissions(&path, perms).unwrap();
                }
            }
            dir
        })
        .path()
}

/// Builds an `ab` subprocess command fully isolated from any inherited `AB_*` environment
/// variables (including `AB_REPO_ROOT`, `AB_BUILD`, `AB_ACTOR`, `AB_UI_DIR`, etc.),
/// binding both `current_dir` and `AB_REPO_ROOT` explicitly to canonical `repo_root`.
fn build_isolated_ab_command_from_env<I, K, V>(
    repo_root: &Path,
    args: &[&str],
    parent_env: I,
    extra_env: &[(&str, &OsStr)],
) -> Command
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    let canonical_repo = fs::canonicalize(repo_root).expect("canonicalize temp repo root");
    let mut cmd = support::sanitized_command_from_env(ab_bin(), parent_env);
    let parent_path: Option<OsString> = cmd
        .get_envs()
        .find(|(k, _)| *k == OsStr::new("PATH"))
        .and_then(|(_, v)| v.map(OsStr::to_os_string));
    let stub_dir = failing_runner_stub_dir();
    let guarded_path = match parent_path {
        Some(existing) if !existing.is_empty() => {
            let mut paths = vec![stub_dir.to_path_buf()];
            paths.extend(std::env::split_paths(&existing));
            std::env::join_paths(paths).expect("join guarded PATH")
        }
        _ => stub_dir.as_os_str().to_os_string(),
    };
    cmd.args(args)
        .current_dir(&canonical_repo)
        .env("PATH", guarded_path)
        .env("AB_REPO_ROOT", &canonical_repo);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.stdout(Stdio::null()).stderr(Stdio::piped());
    cmd
}

fn spawn_isolated_ab(repo_root: &Path, args: &[&str], extra_env: &[(&str, &OsStr)]) -> ChildGuard {
    let mut cmd =
        build_isolated_ab_command_from_env(repo_root, args, std::env::vars_os(), extra_env);
    ChildGuard::new(cmd.spawn().expect("spawn isolated ab subprocess"))
}

fn parse_listening_addr(line: &str, prefix: &str) -> Option<SocketAddr> {
    let rest = line.split(prefix).nth(1)?.trim();
    let url = rest.strip_prefix("http://")?;
    url.parse::<SocketAddr>().ok()
}

fn spawn_stderr_collector(
    stderr: std::process::ChildStderr,
) -> (std_mpsc::Receiver<String>, thread::JoinHandle<Vec<String>>) {
    let (tx, rx) = std_mpsc::channel();
    let handle = thread::spawn(move || {
        let mut all = Vec::new();
        let reader = BufReader::new(stderr);
        for line in reader.lines().map_while(Result::ok) {
            let _ = tx.send(line.clone());
            all.push(line);
        }
        all
    });
    (rx, handle)
}

fn wait_for_stderr_match<T, F>(
    child: &mut ChildGuard,
    rx: &std_mpsc::Receiver<String>,
    timeout: Duration,
    mut matcher: F,
) -> T
where
    F: FnMut(&str) -> Option<T>,
{
    let deadline = Instant::now() + timeout;
    let mut seen = Vec::new();
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(line) => {
                if let Some(matched) = matcher(&line) {
                    return matched;
                }
                seen.push(line);
            }
            Err(std_mpsc::RecvTimeoutError::Timeout) => {
                if let Some(status) = child.try_wait() {
                    while let Ok(line) = rx.try_recv() {
                        if let Some(matched) = matcher(&line) {
                            return matched;
                        }
                        seen.push(line);
                    }
                    panic!(
                        "subprocess exited early ({status}) before expected stderr banner; stderr={seen:?}"
                    );
                }
            }
            Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                panic!("subprocess stderr closed before expected banner; stderr={seen:?}");
            }
        }
    }
    panic!("timed out after {timeout:?} waiting for expected stderr banner; stderr={seen:?}");
}

#[tokio::test]
async fn binary_smoke_ab_ui_ab_up_and_env_precedence() {
    let repo = init_temp_git_repo();
    // Pin interactive director mode so Part A's user post to `#general` does not trigger a
    // reactive `claude` turn when Parts C & D run `ab up` against this repo.
    fs::write(
        repo.path().join("autobuild.toml"),
        "[director]\nmode = \"interactive\"\n",
    )
    .unwrap();
    let canonical_repo = fs::canonicalize(repo.path()).unwrap();
    let canonical_repo_str = canonical_repo.to_string_lossy().into_owned();

    let env_dir = TempDir::new().unwrap();
    fs::write(env_dir.path().join("index.html"), "FROM_AB_UI_DIR").unwrap();
    let cli_dir = TempDir::new().unwrap();
    fs::write(cli_dir.path().join("index.html"), "FROM_CLI_UI_DIR").unwrap();

    // A. `ab ui --web --port 0` with AB_UI_DIR and AB_ACTOR=director (posts must still be authored as `user`).
    {
        let mut child = spawn_isolated_ab(
            repo.path(),
            &["ui", "--web", "--port", "0"],
            &[
                ("AB_UI_DIR", env_dir.path().as_os_str()),
                ("AB_ACTOR", OsStr::new("director")),
            ],
        );

        let (rx, stderr_handle) = spawn_stderr_collector(child.take_stderr());
        let addr = wait_for_stderr_match(&mut child, &rx, Duration::from_secs(10), |line| {
            parse_listening_addr(line, "[ab ui] web UI listening on ")
        });

        let idx = http_request(addr, "GET", "/", &[], None).await;
        assert_eq!(idx.status, 200);
        assert_eq!(idx.text(), "FROM_AB_UI_DIR");

        let ov = http_request(addr, "GET", "/api/overview", &[], None).await;
        assert_eq!(ov.status, 200);
        assert_eq!(
            ov.json()["repo_root"],
            canonical_repo_str,
            "ab ui must serve the isolated temp repo, not an inherited host repo"
        );

        let post = http_request(
            addr,
            "POST",
            "/api/channels/general/messages",
            &[("Content-Type", "application/json")],
            Some(br#"{"body":"Hello from smoke test"}"#),
        )
        .await;
        assert_eq!(post.status, 201);
        let post_json = post.json();
        assert_eq!(post_json["author"], "user");
        let posted_id = post_json["id"].as_i64().unwrap();

        // Confirm the message was persisted in this temp repo's Board.
        let board = Board::open(&board_db_path(&canonical_repo)).unwrap();
        let msgs = board
            .read_messages(Some("general"), None, None, 50)
            .unwrap();
        assert!(
            msgs.iter().any(|m| {
                m.id == posted_id && m.author == "user" && m.body == "Hello from smoke test"
            }),
            "expected posted smoke message #{posted_id} in temp repo Board, found: {msgs:?}"
        );

        let status = child.stop_and_wait_bounded(SUBPROCESS_SHUTDOWN_TIMEOUT);
        assert!(
            status.success(),
            "ab ui should exit cleanly on SIGINT: {status}"
        );
        let _ = stderr_handle.join();
    }

    // B. `--ui-dir` overrides `AB_UI_DIR`.
    {
        let mut child = spawn_isolated_ab(
            repo.path(),
            &[
                "ui",
                "--web",
                "--port",
                "0",
                "--ui-dir",
                cli_dir.path().to_str().unwrap(),
            ],
            &[("AB_UI_DIR", env_dir.path().as_os_str())],
        );

        let (rx, stderr_handle) = spawn_stderr_collector(child.take_stderr());
        let addr = wait_for_stderr_match(&mut child, &rx, Duration::from_secs(10), |line| {
            parse_listening_addr(line, "[ab ui] web UI listening on ")
        });

        let ov = http_request(addr, "GET", "/api/overview", &[], None).await;
        assert_eq!(ov.status, 200);
        assert_eq!(ov.json()["repo_root"], canonical_repo_str);

        let idx = http_request(addr, "GET", "/", &[], None).await;
        assert_eq!(idx.status, 200);
        assert_eq!(idx.text(), "FROM_CLI_UI_DIR");

        let status = child.stop_and_wait_bounded(SUBPROCESS_SHUTDOWN_TIMEOUT);
        assert!(status.success());
        let _ = stderr_handle.join();
    }

    // C. `ab up --web --ui-port 0` starts web UI and shuts down cleanly on SIGINT.
    {
        let mut child = spawn_isolated_ab(repo.path(), &["up", "--web", "--ui-port", "0"], &[]);

        let (rx, stderr_handle) = spawn_stderr_collector(child.take_stderr());
        let addr = wait_for_stderr_match(&mut child, &rx, Duration::from_secs(10), |line| {
            parse_listening_addr(line, "[ab up] web UI listening on ")
        });

        let ov = http_request(addr, "GET", "/api/overview", &[], None).await;
        assert_eq!(ov.status, 200);
        assert_eq!(
            ov.json()["repo_root"],
            canonical_repo_str,
            "ab up must supervise the isolated temp repo"
        );

        let status = child.stop_and_wait_bounded(SUBPROCESS_SHUTDOWN_TIMEOUT);
        assert!(
            status.success(),
            "ab up should exit cleanly on SIGINT: {status}"
        );
        let _ = stderr_handle.join();
    }

    // D. `ab up --no-ui` emits no web UI listening line and supervises the temp repo.
    {
        let mut child = spawn_isolated_ab(repo.path(), &["up", "--no-ui"], &[]);

        let (rx, stderr_handle) = spawn_stderr_collector(child.take_stderr());
        let supervising_line =
            wait_for_stderr_match(&mut child, &rx, Duration::from_secs(10), |line| {
                line.contains("[ab up] supervising ")
                    .then(|| line.to_string())
            });
        assert!(
            supervising_line.contains(&canonical_repo_str),
            "expected [ab up] supervising temp repo `{canonical_repo_str}`, got: {supervising_line}"
        );

        let status = child.stop_and_wait_bounded(SUBPROCESS_SHUTDOWN_TIMEOUT);
        assert!(status.success());
        let lines = stderr_handle.join().unwrap();
        assert!(
            !lines.iter().any(|l| l.contains("web UI listening")),
            "expected no web UI listening banner with --no-ui, got: {lines:?}"
        );
    }
}

#[tokio::test]
async fn binary_subprocess_isolation_strips_inherited_ab_env_and_protects_decoy_repo() {
    let decoy_repo = init_temp_git_repo();
    let target_repo = init_temp_git_repo();
    let decoy_canonical = fs::canonicalize(decoy_repo.path()).unwrap();
    let target_canonical = fs::canonicalize(target_repo.path()).unwrap();
    let target_canonical_str = target_canonical.to_string_lossy().into_owned();

    let decoy_ui_dir = TempDir::new().unwrap();
    fs::write(decoy_ui_dir.path().join("index.html"), "DECOY_UI_CONTENT").unwrap();

    // Simulate a parent environment containing inherited AB_* vars pointing at the
    // temporary decoy repo (never referencing the actual host repo).
    let mut simulated_parent_env: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(k, _)| !k.to_string_lossy().starts_with("AB_"))
        .collect();
    simulated_parent_env.push((
        OsString::from("AB_REPO_ROOT"),
        decoy_canonical.as_os_str().to_os_string(),
    ));
    simulated_parent_env.push((OsString::from("AB_BUILD"), OsString::from("decoy-build")));
    simulated_parent_env.push((OsString::from("AB_ACTOR"), OsString::from("director")));
    simulated_parent_env.push((
        OsString::from("AB_UI_DIR"),
        decoy_ui_dir.path().as_os_str().to_os_string(),
    ));
    simulated_parent_env.push((
        OsString::from("AB_EXTRA_MARKER"),
        OsString::from("must-be-stripped"),
    ));

    let mut cmd = build_isolated_ab_command_from_env(
        target_repo.path(),
        &["ui", "--web", "--port", "0"],
        simulated_parent_env,
        &[],
    );

    // Directly verify the Command environment map stripped every decoy AB_* var
    // and bound AB_REPO_ROOT to canonical target_repo.
    let child_envs: HashMap<String, Option<OsString>> = cmd
        .get_envs()
        .map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(OsStr::to_os_string)))
        .collect();
    assert_eq!(
        child_envs.get("AB_REPO_ROOT").and_then(|v| v.as_deref()),
        Some(target_canonical.as_os_str())
    );
    for stripped in ["AB_BUILD", "AB_ACTOR", "AB_UI_DIR", "AB_EXTRA_MARKER"] {
        assert!(
            !child_envs.contains_key(stripped),
            "expected inherited {stripped} to be stripped from isolated subprocess env"
        );
    }

    let mut child = ChildGuard::new(cmd.spawn().expect("spawn isolated ab ui against target"));
    let (rx, stderr_handle) = spawn_stderr_collector(child.take_stderr());
    let addr = wait_for_stderr_match(&mut child, &rx, Duration::from_secs(10), |line| {
        parse_listening_addr(line, "[ab ui] web UI listening on ")
    });

    // Overview must report target_repo, never decoy_repo.
    let ov = http_request(addr, "GET", "/api/overview", &[], None).await;
    assert_eq!(ov.status, 200);
    assert_eq!(ov.json()["repo_root"], target_canonical_str);
    assert_ne!(
        ov.json()["repo_root"],
        decoy_canonical.to_string_lossy().as_ref()
    );

    // Stripped AB_UI_DIR must not serve DECOY_UI_CONTENT.
    let idx = http_request(addr, "GET", "/", &[], None).await;
    assert_eq!(idx.status, 200);
    assert!(
        !idx.text().contains("DECOY_UI_CONTENT"),
        "inherited AB_UI_DIR leaked into subprocess"
    );

    // Post a message and verify it lands ONLY in target_repo's Board while decoy_repo stays untouched.
    let post = http_request(
        addr,
        "POST",
        "/api/channels/general/messages",
        &[("Content-Type", "application/json")],
        Some(br#"{"body":"Isolated target message"}"#),
    )
    .await;
    assert_eq!(post.status, 201);
    assert_eq!(post.json()["author"], "user");
    let posted_id = post.json()["id"].as_i64().unwrap();

    let status = child.stop_and_wait_bounded(SUBPROCESS_SHUTDOWN_TIMEOUT);
    assert!(
        status.success(),
        "isolated ab ui should exit cleanly on SIGINT: {status}"
    );
    let _ = stderr_handle.join();

    let target_board = Board::open(&board_db_path(&target_canonical)).unwrap();
    let target_msgs = target_board
        .read_messages(Some("general"), None, None, 50)
        .unwrap();
    assert!(
        target_msgs
            .iter()
            .any(|m| m.id == posted_id && m.body == "Isolated target message"),
        "expected message #{posted_id} in target repo Board, found: {target_msgs:?}"
    );

    let decoy_board = Board::open(&board_db_path(&decoy_canonical)).unwrap();
    let decoy_msgs = decoy_board
        .read_messages(Some("general"), None, None, 50)
        .unwrap();
    assert!(
        decoy_msgs.is_empty(),
        "decoy repo Board must remain completely untouched, found: {decoy_msgs:?}"
    );
}

#[tokio::test]
async fn overview_includes_build_telemetry_aggregates() {
    let repo = init_temp_git_repo();
    let db_path = board_db_path(repo.path());
    let mut board = Board::open_and_init(&db_path).unwrap();

    let build_a = board
        .create_build(
            "telemetry-a",
            None,
            "main-v2",
            "ab/telemetry-a",
            "/tmp/wt/telemetry-a",
            Some("aaaa1111"),
            20,
        )
        .unwrap();
    let build_b = board
        .create_build(
            "telemetry-b",
            None,
            "main-v2",
            "ab/telemetry-b",
            "/tmp/wt/telemetry-b",
            Some("bbbb2222"),
            20,
        )
        .unwrap();
    let build_empty = board
        .create_build(
            "telemetry-empty",
            None,
            "main-v2",
            "ab/telemetry-empty",
            "/tmp/wt/telemetry-empty",
            Some("cccc3333"),
            20,
        )
        .unwrap();

    // Build A: two completed turns with tokens (one missing cached_tokens) + one active turn (NULL duration/tokens).
    let a1 = board
        .start_turn_run(
            Some("trn_tel_a1"),
            "planner:telemetry-a",
            Some(&build_a.id),
            "agy",
            Some("gemini"),
            None,
        )
        .unwrap();
    board
        .finish_turn_run(
            &a1.id,
            Some(0),
            1250,
            None,
            Some(&TurnUsage {
                input_tokens: Some(1000),
                output_tokens: Some(250),
                cached_tokens: Some(400),
                total_tokens: Some(1250),
            }),
        )
        .unwrap();

    let a2 = board
        .start_turn_run(
            Some("trn_tel_a2"),
            "coder:telemetry-a",
            Some(&build_a.id),
            "codex",
            Some("gpt-5"),
            None,
        )
        .unwrap();
    board
        .finish_turn_run(
            &a2.id,
            Some(0),
            2750,
            None,
            Some(&TurnUsage {
                input_tokens: Some(2000),
                output_tokens: Some(500),
                cached_tokens: None,
                total_tokens: Some(2500),
            }),
        )
        .unwrap();

    // Active turn for build A (duration_ms = NULL, tokens = NULL -> contributes 0 duration, +1 turn_count).
    let _a3 = board
        .start_turn_run(
            Some("trn_tel_a3"),
            "code-reviewer:telemetry-a",
            Some(&build_a.id),
            "claude",
            Some("sonnet"),
            None,
        )
        .unwrap();

    // Build B: one completed turn with duration only (all token fields NULL).
    let b1 = board
        .start_turn_run(
            Some("trn_tel_b1"),
            "lead:telemetry-b",
            Some(&build_b.id),
            "agy",
            None,
            None,
        )
        .unwrap();
    board
        .finish_turn_run(&b1.id, Some(0), 900, None, None)
        .unwrap();

    // Director turn (build_id = NULL) must not appear in build_telemetry.
    let d1 = board
        .start_turn_run(Some("trn_tel_dir"), "director", None, "agy", None, None)
        .unwrap();
    board
        .finish_turn_run(
            &d1.id,
            Some(0),
            500,
            None,
            Some(&TurnUsage {
                input_tokens: Some(99),
                output_tokens: Some(1),
                cached_tokens: None,
                total_tokens: Some(100),
            }),
        )
        .unwrap();

    let server = start_test_server(repo.path());
    let res = http_request(server.addr, "GET", "/api/overview", &[], None).await;
    assert_eq!(res.status, 200);
    let ov = res.json();
    let telemetry = ov["build_telemetry"]
        .as_object()
        .expect("build_telemetry object in /api/overview");

    // Build A aggregates across completed + active runs.
    let tel_a = &telemetry[&build_a.id];
    assert_eq!(tel_a["turn_count"], 3);
    assert_eq!(tel_a["total_duration_ms"], 4000);
    assert_eq!(tel_a["input_tokens"], 3000);
    assert_eq!(tel_a["output_tokens"], 750);
    assert_eq!(tel_a["cached_tokens"], 400);
    assert_eq!(tel_a["total_tokens"], 3750);

    // Build B has duration recorded, but nullable tokens stay null.
    let tel_b = &telemetry[&build_b.id];
    assert_eq!(tel_b["turn_count"], 1);
    assert_eq!(tel_b["total_duration_ms"], 900);
    assert!(tel_b["input_tokens"].is_null());
    assert!(tel_b["output_tokens"].is_null());
    assert!(tel_b["cached_tokens"].is_null());
    assert!(tel_b["total_tokens"].is_null());

    // Build with zero runs is omitted from build_telemetry; director turn is excluded.
    assert!(!telemetry.contains_key(&build_empty.id));
    assert_eq!(telemetry.len(), 2);
}

#[tokio::test]
async fn ticket_primitives_exposed_in_overview_build_detail_and_sse_events() {
    let repo = init_temp_git_repo();
    let svc = Service::for_repo(repo.path().to_path_buf(), "director".into(), None).unwrap();

    let node = svc
        .ticket_create_with_options(
            "Epic node",
            "Integration parent",
            "ready",
            None,
            autobuild::board::CreateTicketOptions {
                kind: Some("node".into()),
                priority: Some("high".into()),
                labels: vec!["epic".into()],
                assignees: vec!["alice".into()],
                ..autobuild::board::CreateTicketOptions::default()
            },
        )
        .unwrap();

    let child = svc
        .ticket_create_with_options(
            "Child work",
            "Child spec",
            "ready",
            None,
            autobuild::board::CreateTicketOptions {
                priority: Some("urgent".into()),
                labels: vec!["backend".into()],
                assignees: vec!["bob".into()],
                parent_id: Some(node.id.clone()),
                blocked_by: vec![node.id.clone()],
                external_url: Some("https://github.com/org/repo/issues/99".into()),
                ..autobuild::board::CreateTicketOptions::default()
            },
        )
        .unwrap();

    // The child is deliberately still blocked (its blocker fields are asserted below), so it is
    // started with the explicit override (ADR 016 §3).
    let build = svc
        .build_start_with_options(
            &child.id,
            Some("child-work"),
            None,
            &BuildStartOptions {
                ignore_blockers: true,
            },
        )
        .unwrap();

    let server = start_test_server(repo.path());

    // Verify all canonical fields on GET /api/overview.
    let ov_res = http_request(server.addr, "GET", "/api/overview", &[], None).await;
    assert_eq!(ov_res.status, 200);
    let ov = ov_res.json();
    let tickets = ov["tickets"].as_array().expect("tickets array");
    let child_ov = tickets
        .iter()
        .find(|t| t["id"] == child.id)
        .expect("child ticket in overview");
    assert_eq!(child_ov["priority"], "urgent");
    assert_eq!(child_ov["labels"], json!(["backend"]));
    assert_eq!(child_ov["assignees"], json!(["bob"]));
    assert_eq!(child_ov["blocked_by"], json!([node.id]));
    assert_eq!(child_ov["blockers_resolved"], false);
    assert_eq!(child_ov["unresolved_blockers"], json!([node.id]));
    assert_eq!(child_ov["kind"], "work");
    assert_eq!(child_ov["parent_id"], node.id);
    assert_eq!(
        child_ov["external_url"],
        "https://github.com/org/repo/issues/99"
    );
    assert_eq!(child_ov["source"], "local");

    // Verify canonical fields on GET /api/builds/{slug}.
    let b_res = http_request(
        server.addr,
        "GET",
        &format!("/api/builds/{}", build.slug),
        &[],
        None,
    )
    .await;
    assert_eq!(b_res.status, 200);
    let b_json = b_res.json();
    assert_eq!(b_json["ticket"]["id"], child.id);
    assert_eq!(b_json["ticket"]["priority"], "urgent");
    assert_eq!(b_json["ticket"]["parent_id"], node.id);
    assert_eq!(
        b_json["ticket"]["external_url"],
        "https://github.com/org/repo/issues/99"
    );

    // Connect SSE and verify mutating priority/labels/blockers emits `board_update` with "tickets".
    let (status, _, mut sse) = SseClient::connect(server.addr, "/api/events").await;
    assert_eq!(status, 200);

    svc.ticket_update_with_options(
        &node.id,
        autobuild::board::UpdateTicketOptions {
            priority: Some("low".into()),
            labels: Some(vec!["epic".into(), "tracked".into()]),
            ..autobuild::board::UpdateTicketOptions::default()
        },
    )
    .unwrap();

    async fn wait_for_tickets_event(sse: &mut SseClient) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(ev) = sse.next_event(Duration::from_secs(3)).await
                && ev.event == "board_update"
            {
                let val: Value = serde_json::from_str(&ev.data).unwrap();
                if val["reasons"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r == "tickets")
                {
                    return true;
                }
            }
        }
        false
    }

    assert!(
        wait_for_tickets_event(&mut sse).await,
        "expected SSE tickets event after priority/labels update"
    );

    svc.ticket_unblock(&child.id, &node.id).unwrap();
    assert!(
        wait_for_tickets_event(&mut sse).await,
        "expected SSE tickets event after blocker removal"
    );
}

#[tokio::test]
async fn overview_exposes_runner_overrides_hold_and_turn_override_scope() {
    use autobuild::board::overrides::{LaunchRequest, NewRunnerOverride};
    use autobuild::config::ResolvedRoleRunner;

    let repo = init_temp_git_repo();
    let db_path = board_db_path(repo.path());
    let mut board = Board::open_and_init(&db_path).unwrap();

    let server = start_test_server(repo.path());
    let ov = http_request(server.addr, "GET", "/api/overview", &[], None)
        .await
        .json();
    assert_eq!(ov["runner_overrides"], json!([]));
    assert!(ov["director_fallback_hold"].is_null());

    board
        .set_runner_override(
            &NewRunnerOverride {
                scope: "coder".into(),
                runner: "codex".into(),
                model: Some("gpt-x".into()),
                args: vec![],
                ttl_seconds: Some(3600),
                reason: "quota".into(),
            },
            "director",
        )
        .unwrap();
    let cfg = ResolvedRoleRunner {
        runner: "claude".into(),
        model: None,
        args: vec![],
    };
    let capture = board
        .begin_turn_launch(&LaunchRequest {
            turn_id: "trn_ovr_web",
            actor: "coder:web",
            build_id: None,
            role: "coder",
            transcript_rel: "turns/trn_ovr_web.log",
            config_runner: &cfg,
        })
        .unwrap();
    assert_eq!(capture.turn_run.override_scope.as_deref(), Some("coder"));
    board
        .conn()
        .execute(
            "INSERT INTO leases (resource, holder, expires_at, acquired_at)
             VALUES ('director:fallback-hold', 'timer:tmr_web', '2099-01-01T00:00:00+00:00',
                     '2026-01-01T00:00:00+00:00')",
            [],
        )
        .unwrap();

    let ov = http_request(server.addr, "GET", "/api/overview", &[], None)
        .await
        .json();
    let rows = ov["runner_overrides"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["scope"], "coder");
    assert_eq!(rows[0]["runner"], "codex");
    assert_eq!(rows[0]["model"], "gpt-x");
    assert_eq!(rows[0]["set_by"], "director");
    assert!(rows[0]["activated_at"].is_string());
    assert!(rows[0]["pending_ttl_seconds"].is_null());
    assert_eq!(
        ov["director_fallback_hold"],
        json!({"until": "2099-01-01T00:00:00+00:00", "timer_id": "tmr_web"})
    );
    let turn = ov["active_turn_runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "trn_ovr_web")
        .expect("active override turn");
    assert_eq!(turn["override_scope"], "coder");
    assert_eq!(turn["runner"], "codex");
}

// --- T-63: linked PR fields surface in Overview and Build Detail ---

#[tokio::test]
async fn overview_and_build_detail_expose_linked_pr_fields() {
    let repo = init_temp_git_repo();
    let mut board = Board::open_and_init(&board_db_path(repo.path())).unwrap();
    let linked = board
        .create_build(
            "pr-linked",
            None,
            "main-v2",
            "ab/pr-linked",
            "/tmp/wt/pr-linked",
            Some("deadbeef1234"),
            20,
        )
        .unwrap();
    board
        .create_build(
            "pr-none",
            None,
            "main-v2",
            "ab/pr-none",
            "/tmp/wt/pr-none",
            Some("deadbeef1234"),
            20,
        )
        .unwrap();
    board
        .apply_forge_pr_observation(
            None,
            &linked.id,
            &autobuild::board::forge::PrObservation {
                url: Some("https://forge.example/o/r/pull/42"),
                number: Some(42),
                state: Some("open"),
                head_sha: Some("abc123"),
            },
        )
        .unwrap();

    let server = start_test_server(repo.path());
    let ov = http_request(server.addr, "GET", "/api/overview", &[], None)
        .await
        .json();
    let by_slug = |slug: &str| {
        ov["builds"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["slug"] == slug)
            .cloned()
            .unwrap()
    };
    let b = by_slug("pr-linked");
    assert_eq!(b["pr_url"], "https://forge.example/o/r/pull/42");
    assert_eq!(b["pr_number"], 42);
    assert_eq!(b["pr_state"], "open");
    assert_eq!(b["pr_head_sha"], "abc123");
    let none = by_slug("pr-none");
    assert!(none["pr_number"].is_null() && none["pr_url"].is_null());

    let bd = http_request(server.addr, "GET", "/api/builds/pr-linked", &[], None)
        .await
        .json();
    assert_eq!(bd["build"]["pr_number"], 42);
    assert_eq!(bd["build"]["pr_url"], "https://forge.example/o/r/pull/42");
    assert_eq!(bd["build"]["pr_state"], "open");
}
