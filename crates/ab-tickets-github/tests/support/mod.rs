#![allow(dead_code)]

pub mod mock_github;

use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use serde_json::Value;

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

    /// Writes refused so far.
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
