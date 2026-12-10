//! Command line parsing helpers shared by `wsb-toolkit` and `wsb-agent`
//! (no external parser on purpose).

use crate::protocol::ABSOLUTE_MAX_PAYLOAD;

pub struct Args {
    v: Vec<String>,
    i: usize,
}

impl Args {
    pub fn new(v: Vec<String>) -> Self {
        Self { v, i: 0 }
    }

    // Not an `Iterator`: callers mix `next` with `peek`, `value` and `rest`.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<String> {
        let a = self.v.get(self.i).cloned();
        self.i += 1;
        a
    }

    pub fn peek(&self) -> Option<&str> {
        self.v.get(self.i).map(String::as_str)
    }

    pub fn value(&mut self, flag: &str) -> Result<String, String> {
        self.next()
            .ok_or_else(|| format!("{flag} requires a value"))
    }

    pub fn num<T: std::str::FromStr>(&mut self, flag: &str) -> Result<T, String> {
        let v = self.value(flag)?;
        v.parse()
            .map_err(|_| format!("invalid value for {flag}: {v}"))
    }

    /// Remaining arguments, consumed.
    pub fn rest(&mut self) -> Vec<String> {
        let r = self.remaining();
        self.i = self.v.len();
        r
    }

    /// Remaining arguments, not consumed.
    pub fn remaining(&self) -> Vec<String> {
        self.v[self.i.min(self.v.len())..].to_vec()
    }
}

pub fn list<T: std::str::FromStr>(s: &str, flag: &str) -> Result<Vec<T>, String> {
    s.split(',')
        .map(|x| {
            x.trim()
                .parse()
                .map_err(|_| format!("invalid value in {flag}: {x}"))
        })
        .collect()
}

pub fn check_payload(v: u32) -> Result<u32, String> {
    if !(1024..=ABSOLUTE_MAX_PAYLOAD).contains(&v) {
        return Err(format!(
            "--max-payload must be within 1024..={ABSOLUTE_MAX_PAYLOAD}"
        ));
    }
    Ok(v)
}
