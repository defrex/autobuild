#![allow(dead_code)]

pub mod mock_linear;

use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ab_ticket_protocol::{AdapterInitConfig, InitializeParams, PROTOCOL_VERSION};
use ab_tickets_linear::ops::Ctx;
use ab_tickets_linear::sys::{Clock, EnvSource, ManualClock};
use ab_tickets_linear::transport::LinearTransport;
use ab_tickets_linear::{Deps, Session};
use serde_json::{Value, json};

use mock_linear::{InProcess, KEY, MockLinear, T0_MS};

/// A cloneable, `'static` in-memory writer for `run_with_limit`. With
/// `fail_writes_after(n)`, every write after the first `n` successful
/// `write` calls fails with `BrokenPipe`.
#[derive(Clone, Default)]
pub struct SharedBuf {
    inner: Arc<Mutex<BufState>>,
}

#[derive(Default)]
struct BufState {
    bytes: Vec<u8>,
    writes: usize,
    fail_after: Option<usize>,
    failed: usize,
}

impl SharedBuf {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn fail_writes_after(&self, n: usize) {
        self.inner.lock().unwrap().fail_after = Some(n);
    }

    pub fn failed_writes(&self) -> usize {
        self.inner.lock().unwrap().failed
    }

    pub fn text(&self) -> String {
        String::from_utf8(self.inner.lock().unwrap().bytes.clone()).unwrap()
    }

    /// Every complete line, parsed as JSON.
    pub fn lines(&self) -> Vec<Value> {
        let text = self.text();
        text.split_inclusive('\n')
            .filter(|l| l.ends_with('\n'))
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("bad line {l:?}: {e}")))
            .collect()
    }
}

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut st = self.inner.lock().unwrap();
        if st.fail_after.is_some_and(|n| st.writes >= n) {
            st.failed += 1;
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"));
        }
        st.writes += 1;
        st.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The adapter config (`[tickets.linear]`) for team ENG.
pub fn adapter_cfg() -> Value {
    json!({ "team_key": "ENG" })
}

pub fn init_params(config: AdapterInitConfig) -> InitializeParams {
    InitializeParams {
        protocol_version: PROTOCOL_VERSION,
        repo_root: "/tmp/repo".into(),
        base_branch: "main".into(),
        config,
    }
}

pub fn base_config() -> AdapterInitConfig {
    AdapterInitConfig {
        poll_interval_seconds: 30,
        adapter: adapter_cfg(),
        ..AdapterInitConfig::default()
    }
}

pub fn env_with_key() -> HashMap<String, String> {
    HashMap::from([("LINEAR_API_KEY".to_string(), KEY.to_string())])
}

/// An in-process harness: one mock, one manual clock at the mock's T0.
pub struct H {
    pub mock: MockLinear,
    pub clock: Arc<ManualClock>,
    pub env: HashMap<String, String>,
}

impl H {
    pub fn new() -> Self {
        Self {
            mock: MockLinear::standard(),
            clock: Arc::new(ManualClock::at_epoch_secs((T0_MS / 1000) as u64)),
            env: env_with_key(),
        }
    }

    pub fn transport(&self) -> Arc<dyn LinearTransport> {
        Arc::new(InProcess(self.mock.clone()))
    }

    pub fn ctx_with(&self, config: AdapterInitConfig) -> Ctx {
        Ctx::new(
            &init_params(config),
            Arc::new(self.env.clone()) as Arc<dyn EnvSource>,
            self.clock.clone() as Arc<dyn Clock>,
            self.transport(),
        )
    }

    pub fn ctx(&self) -> Ctx {
        self.ctx_with(base_config())
    }

    /// Advances both the adapter clock and the mock's server clock.
    pub fn advance(&self, d: Duration) {
        self.clock.advance(d);
        self.mock.lock().now_ms += d.as_millis() as i64;
    }

    pub fn deps(&self) -> Deps {
        Deps {
            env: Arc::new(self.env.clone()),
            clock: self.clock.clone(),
            transport: self.transport(),
            on_fatal: Arc::new(|_| {}),
        }
    }

    pub fn session(&self) -> Session {
        Session::new(self.deps())
    }
}

impl Default for H {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for H {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.mock.assert_within_budget();
        }
    }
}

/// A JSON-RPC request line.
pub fn req(id: i64, method: &str, params: Value) -> Vec<u8> {
    let mut v = serde_json::to_vec(
        &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
    )
    .unwrap();
    v.push(b'\n');
    v
}

pub fn init_req(id: i64, config: AdapterInitConfig) -> Vec<u8> {
    req(
        id,
        "initialize",
        serde_json::to_value(init_params(config)).unwrap(),
    )
}

pub fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + timeout;
    while !cond() {
        if std::time::Instant::now() >= deadline {
            panic!("wait_until: condition not met within {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}
