//! Phase 1: probe the real behaviour of Windows Sandbox mapped folders.
//!
//! The host (`diag fs`) and the guest (`diag-guest`) run the same sequence
//! of tests in lock-step. Synchronization uses two 8-byte control files
//! (`tx/ctl.bin` written by the host, `rx/ctl.bin` written by the guest),
//! read with the most conservative method (open / read / close).
//! Nothing is assumed: every observation is recorded as measured.

use std::fmt::Display;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use windows_sys::Win32::Storage::FileSystem::{
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

use super::Stats;
use crate::host::sandbox::{self, GUEST_AGENT_EXE, GUEST_RX_DIR, GUEST_TX_DIR, SessionLayout};
use crate::transport::{
    FileReader, FileWriter, G2H_FORMAT, H2G_FORMAT, PollConfig, create_transport_file,
};
use crate::win::{self, DirWatch, Mapping};

const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
const BARRIER_TIMEOUT: Duration = Duration::from_secs(60);
const RECORDS: usize = 50;
const REC: usize = 64;
const REC_INTERVAL: Duration = Duration::from_millis(20);
const BIG: usize = 4 * 1024 * 1024;
const RTT_ROUNDS: usize = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Host,
    Guest,
}

pub struct Probe {
    role: Role,
    tx: PathBuf,
    rx: PathBuf,
    ctl_mine: File,
    ctl_peer: PathBuf,
    step: u64,
    lines: Vec<String>,
    out: Option<File>,
}

fn open_read(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .share_mode(SHARE_ALL)
        .open(path)
}

fn open_append(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .append(true)
        .share_mode(SHARE_ALL)
        .open(path)
}

fn res<T>(r: &io::Result<T>) -> String {
    match r {
        Ok(_) => "ok".into(),
        Err(e) => match e.raw_os_error() {
            Some(c) => format!("error {c} ({})", e.kind()),
            None => format!("error ({e})"),
        },
    }
}

fn lock_res(r: Result<(), std::fs::TryLockError>) -> String {
    match r {
        Ok(()) => "acquired".into(),
        Err(std::fs::TryLockError::WouldBlock) => "would block (lock held by peer)".into(),
        Err(std::fs::TryLockError::Error(e)) => res::<()>(&Err(e)),
    }
}

fn read_ctl(path: &Path) -> u64 {
    let mut b = [0u8; 8];
    match open_read(path).and_then(|f| f.seek_read(&mut b, 0)) {
        Ok(8) => u64::from_le_bytes(b),
        _ => 0,
    }
}

fn ms(d: Duration) -> String {
    format!("{:.2}", d.as_secs_f64() * 1e3)
}

impl Probe {
    pub fn new(role: Role, tx: PathBuf, rx: PathBuf) -> io::Result<Self> {
        let (mine, peer) = match role {
            Role::Host => (tx.join("ctl.bin"), rx.join("ctl.bin")),
            Role::Guest => (rx.join("ctl.bin"), tx.join("ctl.bin")),
        };
        let ctl_mine = OpenOptions::new()
            .write(true)
            .share_mode(SHARE_ALL)
            .open(mine)?;
        let out = match role {
            Role::Guest => Some(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(rx.join("guest-results.txt"))?,
            ),
            Role::Host => None,
        };
        Ok(Self {
            role,
            tx,
            rx,
            ctl_mine,
            ctl_peer: peer,
            step: 0,
            lines: Vec::new(),
            out,
        })
    }

    fn host(&self) -> bool {
        self.role == Role::Host
    }

    fn rec(&mut self, key: &str, val: impl Display) {
        let who = if self.host() { "host" } else { "guest" };
        let line = format!("{who}.{key} = {val}");
        if let Some(f) = &mut self.out {
            let _ = f.write_all(format!("{line}\n").as_bytes());
            let _ = f.sync_data();
        }
        println!("{line}");
        self.lines.push(line);
    }

    /// Lock-step barrier between host and guest.
    fn barrier(&mut self) -> io::Result<Duration> {
        self.step += 1;
        self.ctl_mine.seek_write(&self.step.to_le_bytes(), 0)?;
        self.ctl_mine.sync_all()?;
        let t0 = Instant::now();
        loop {
            if read_ctl(&self.ctl_peer) >= self.step {
                return Ok(t0.elapsed());
            }
            if t0.elapsed() > BARRIER_TIMEOUT {
                return Err(io::Error::other(format!(
                    "barrier {} timed out (peer never reached it)",
                    self.step
                )));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn dir(&self, h2g: bool) -> &Path {
        if h2g { &self.tx } else { &self.rx }
    }
}

fn record(i: usize) -> [u8; REC] {
    let mut r = [(i % 251) as u8; REC];
    r[..4].copy_from_slice(&(i as u32).to_le_bytes());
    r[4] = 0xEE; // never all-zero, even for record 0
    r
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InWriter {
    Plain,
    Flush,
    Mmap,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InReader {
    Persistent,
    Reopen,
    NoBuffering,
}

const INPLACE_SIZE: usize = 4096;

/// Aligned 4 KiB read (required by FILE_FLAG_NO_BUFFERING).
fn read_block(f: &File, store: &mut [u8]) -> io::Result<usize> {
    let addr = store.as_ptr() as usize;
    let off = (4096 - addr % 4096) % 4096;
    let n = f.seek_read(&mut store[off..off + INPLACE_SIZE], 0)?;
    store.copy_within(off..off + n, 0);
    Ok(n)
}

/// In-place writes into a pre-sized file (no size change).
fn t_inplace(p: &mut Probe) -> io::Result<()> {
    let mut combos = Vec::new();
    for w in [InWriter::Plain, InWriter::Flush, InWriter::Mmap] {
        for r in [
            InReader::Persistent,
            InReader::Reopen,
            InReader::NoBuffering,
        ] {
            combos.push((true, w, r));
        }
    }
    combos.push((false, InWriter::Plain, InReader::Persistent));
    for (h2g, wm, rm) in combos {
        let dn = if h2g { "h2g" } else { "g2h" };
        let wn = match wm {
            InWriter::Plain => "write",
            InWriter::Flush => "write_flush",
            InWriter::Mmap => "mmap",
        };
        let rn = match rm {
            InReader::Persistent => "persistent",
            InReader::Reopen => "reopen",
            InReader::NoBuffering => "persistent_nobuffering",
        };
        let path = p.dir(h2g).join(format!("inplace-{dn}-{wn}-{rn}.bin"));
        let writer = p.host() == h2g;
        if p.host() {
            fs::write(&path, vec![0u8; INPLACE_SIZE])?;
        }
        p.barrier()?;
        let open_reader = || -> io::Result<File> {
            let mut o = OpenOptions::new();
            o.read(true).share_mode(SHARE_ALL);
            if rm == InReader::NoBuffering {
                o.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_NO_BUFFERING);
            }
            o.open(&path)
        };
        let f = if writer {
            OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(SHARE_ALL)
                .open(&path)?
        } else {
            open_reader()?
        };
        let map = if writer && wm == InWriter::Mmap {
            Some(Mapping::new(&f, INPLACE_SIZE, true)?)
        } else {
            None
        };
        p.barrier()?;
        if writer {
            let t0 = Instant::now();
            for i in 0..RECORDS {
                let target = t0 + REC_INTERVAL * i as u32;
                if let Some(d) = target.checked_duration_since(Instant::now()) {
                    std::thread::sleep(d);
                }
                match (&map, wm) {
                    (Some(m), _) => {
                        m.write_bytes(i * REC, &record(i));
                        m.flush()?;
                    }
                    (None, InWriter::Flush) => {
                        f.seek_write(&record(i), (i * REC) as u64)?;
                        f.sync_data()?;
                    }
                    _ => {
                        f.seek_write(&record(i), (i * REC) as u64)?;
                    }
                }
            }
        } else {
            let key = format!("inplace.{dn}.w_{wn}.r_{rn}");
            let t0 = Instant::now();
            let deadline = t0 + REC_INTERVAL * RECORDS as u32 + Duration::from_secs(3);
            let mut buf = vec![0u8; INPLACE_SIZE * 2];
            let mut seen = vec![None::<Duration>; RECORDS];
            let mut torn = 0usize;
            let mut polls = 0usize;
            while seen.iter().any(Option::is_none) && Instant::now() < deadline {
                let n = match rm {
                    InReader::Persistent => f.seek_read(&mut buf[..INPLACE_SIZE], 0)?,
                    InReader::Reopen => open_reader()?.seek_read(&mut buf[..INPLACE_SIZE], 0)?,
                    InReader::NoBuffering => read_block(&f, &mut buf)?,
                };
                polls += 1;
                let el = t0.elapsed();
                for (i, s) in seen.iter_mut().enumerate() {
                    if s.is_some() || (i + 1) * REC > n {
                        continue;
                    }
                    let chunk = &buf[i * REC..(i + 1) * REC];
                    if chunk == record(i) {
                        *s = Some(el);
                    } else if chunk.iter().any(|&b| b != 0) {
                        torn += 1;
                    }
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let mut lag: Vec<f64> = seen
                .iter()
                .enumerate()
                .filter_map(|(i, s)| {
                    s.map(|d| (d.as_secs_f64() - (REC_INTERVAL * i as u32).as_secs_f64()) * 1e3)
                })
                .collect();
            let ls = Stats::from_ms(&mut lag);
            p.rec(
                &key,
                format!(
                    "records {}/{RECORDS} torn_observations={torn} polls={polls} approx_lag_ms(p50 {:.2} p95 {:.2} max {:.2})",
                    seen.iter().filter(|s| s.is_some()).count(),
                    ls.p50,
                    ls.p95,
                    ls.max
                ),
            );
        }
        p.barrier()?;
    }
    Ok(())
}

/// Does a host-side append ever become visible in the guest? (30 s)
fn t_growth_long(p: &mut Probe) -> io::Result<()> {
    let path = p.tx.join("grow.bin");
    if p.host() {
        fs::write(&path, b"12345678")?;
    }
    p.barrier()?;
    let held = if p.host() {
        None
    } else {
        Some(open_read(&path)?)
    };
    p.barrier()?;
    if p.host() {
        open_append(&path)?.write_all(b"ABCDEFGH")?;
        p.rec(
            "growth_long.h2g.host_len_after_append",
            fs::metadata(&path)?.len(),
        );
    } else if let Some(f) = held {
        let t0 = Instant::now();
        let (mut h_seen, mut p_seen, mut r_seen, mut u_seen) = (None, None, None, None);
        let unbuf = OpenOptions::new()
            .read(true)
            .share_mode(SHARE_ALL)
            .custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_NO_BUFFERING)
            .open(&path)?;
        let mut store = vec![0u8; INPLACE_SIZE * 2];
        while t0.elapsed() < Duration::from_secs(30)
            && (h_seen.is_none() || p_seen.is_none() || r_seen.is_none() || u_seen.is_none())
        {
            if u_seen.is_none() && read_block(&unbuf, &mut store)? >= 16 {
                u_seen = Some(t0.elapsed());
            }
            if h_seen.is_none() && f.metadata()?.len() >= 16 {
                h_seen = Some(t0.elapsed());
            }
            if p_seen.is_none() && fs::metadata(&path)?.len() >= 16 {
                p_seen = Some(t0.elapsed());
            }
            let mut b = [0u8; 8];
            if r_seen.is_none()
                && open_read(&path)
                    .and_then(|g| g.seek_read(&mut b, 8))
                    .unwrap_or(0)
                    == 8
            {
                r_seen = Some(t0.elapsed());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let show = |o: Option<Duration>| {
            o.map(|d| format!("after {} ms", ms(d)))
                .unwrap_or_else(|| "NEVER within 30 s".into())
        };
        p.rec("growth_long.h2g.guest_handle_size", show(h_seen));
        p.rec("growth_long.h2g.guest_path_size", show(p_seen));
        p.rec(
            "growth_long.h2g.guest_fresh_open_read_new_bytes",
            show(r_seen),
        );
        p.rec(
            "growth_long.h2g.guest_nobuffering_handle_read_new_bytes",
            show(u_seen),
        );
    }
    p.barrier()?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

fn t_barrier_latency(p: &mut Probe) -> io::Result<()> {
    let mut v = Vec::new();
    for _ in 0..20 {
        v.push(p.barrier()?);
    }
    let s = Stats::from_durations(&v);
    p.rec(
        "barrier.wait_ms",
        format!(
            "min {:.2} p50 {:.2} max {:.2} (open/read/close polling every 2 ms)",
            s.min, s.p50, s.max
        ),
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum WMode {
    Persistent,
    PersistentFlush,
    Reopen,
}

#[derive(Clone, Copy)]
enum RMode {
    Persistent,
    Reopen,
    NoBuffering,
}

fn t_visibility(p: &mut Probe) -> io::Result<()> {
    for h2g in [true, false] {
        for w in [WMode::Persistent, WMode::PersistentFlush, WMode::Reopen] {
            for r in [RMode::Persistent, RMode::Reopen, RMode::NoBuffering] {
                let wn = match w {
                    WMode::Persistent => "persistent",
                    WMode::PersistentFlush => "persistent_flush",
                    WMode::Reopen => "reopen",
                };
                let rn = match r {
                    RMode::Persistent => "persistent",
                    RMode::Reopen => "reopen",
                    RMode::NoBuffering => "persistent_nobuffering",
                };
                let dn = if h2g { "h2g" } else { "g2h" };
                let key = format!("visibility.{dn}.w_{wn}.r_{rn}");
                let path = p.dir(h2g).join(format!("vis-{dn}-{wn}-{rn}.bin"));
                let writer = p.host() == h2g;
                if writer {
                    File::create(&path)?;
                }
                p.barrier()?;
                if writer {
                    p.barrier()?;
                    let mut fh = match w {
                        WMode::Reopen => None,
                        _ => Some(open_append(&path)?),
                    };
                    let t0 = Instant::now();
                    let mut cost = Vec::new();
                    for i in 0..RECORDS {
                        let target = t0 + REC_INTERVAL * i as u32;
                        if let Some(d) = target.checked_duration_since(Instant::now()) {
                            std::thread::sleep(d);
                        }
                        let tw = Instant::now();
                        match (w, fh.as_mut()) {
                            (WMode::Persistent, Some(f)) => f.write_all(&record(i))?,
                            (WMode::PersistentFlush, Some(f)) => {
                                f.write_all(&record(i))?;
                                f.sync_data()?;
                            }
                            _ => open_append(&path)?.write_all(&record(i))?,
                        }
                        cost.push(tw.elapsed());
                    }
                    let s = Stats::from_durations(&cost);
                    p.rec(
                        &format!("{key}.write_cost_ms"),
                        format!("mean {:.3} max {:.3}", s.mean, s.max),
                    );
                    p.barrier()?;
                } else {
                    let t_open = Instant::now();
                    let open_r = || {
                        let mut o = OpenOptions::new();
                        o.read(true).share_mode(SHARE_ALL);
                        if matches!(r, RMode::NoBuffering) {
                            o.custom_flags(
                                windows_sys::Win32::Storage::FileSystem::FILE_FLAG_NO_BUFFERING,
                            );
                        }
                        o.open(&path)
                    };
                    let mut store = vec![0u8; INPLACE_SIZE * 2];
                    let fh = loop {
                        match open_r() {
                            Ok(f) => break Ok(f),
                            Err(e) if t_open.elapsed() < Duration::from_secs(5) => {
                                let _ = e;
                                std::thread::sleep(Duration::from_millis(5));
                            }
                            Err(e) => break Err(e),
                        }
                    };
                    p.rec(
                        &format!("{key}.open"),
                        format!("{} after {} ms", res(&fh), ms(t_open.elapsed())),
                    );
                    p.barrier()?;
                    let t0 = Instant::now();
                    let deadline = t0 + REC_INTERVAL * RECORDS as u32 + Duration::from_secs(3);
                    let total = RECORDS * REC;
                    let mut buf = vec![0u8; total];
                    let (mut have, mut reads, mut partial) = (0usize, 0usize, 0usize);
                    let mut seen = vec![None::<Duration>; RECORDS];
                    let mut error = None;
                    while have < total && Instant::now() < deadline {
                        let n = match (r, &fh) {
                            (RMode::Persistent, Ok(f)) => {
                                f.seek_read(&mut buf[have..], have as u64)
                            }
                            (RMode::Reopen, _) => open_read(&path)
                                .and_then(|f| f.seek_read(&mut buf[have..], have as u64)),
                            (RMode::NoBuffering, Ok(f)) => read_block(f, &mut store).map(|n| {
                                let n = n.min(total);
                                if n > have {
                                    buf[have..n].copy_from_slice(&store[have..n]);
                                    n - have
                                } else {
                                    0
                                }
                            }),
                            (_, Err(_)) => break,
                        };
                        match n {
                            Ok(0) => std::thread::sleep(Duration::from_millis(1)),
                            Ok(n) => {
                                reads += 1;
                                have += n;
                                if have % REC != 0 {
                                    partial += 1;
                                }
                                let el = t0.elapsed();
                                for s in seen.iter_mut().take(have / REC) {
                                    s.get_or_insert(el);
                                }
                            }
                            Err(e) => {
                                error = Some(e);
                                break;
                            }
                        }
                    }
                    let complete = have / REC;
                    let ok_content =
                        (0..complete).all(|i| buf[i * REC..(i + 1) * REC] == record(i));
                    let mut lag: Vec<f64> = seen
                        .iter()
                        .enumerate()
                        .filter_map(|(i, s)| {
                            s.map(|d| {
                                (d.as_secs_f64() - (REC_INTERVAL * i as u32).as_secs_f64()) * 1e3
                            })
                        })
                        .collect();
                    let ls = Stats::from_ms(&mut lag);
                    let handle_len = fh
                        .as_ref()
                        .ok()
                        .and_then(|f| f.metadata().ok())
                        .map(|m| m.len());
                    let path_len = fs::metadata(&path).ok().map(|m| m.len());
                    p.rec(
                        &format!("{key}.result"),
                        format!(
                            "records {complete}/{RECORDS} content_ok={ok_content} reads={reads} partial_reads={partial} approx_lag_ms(p50 {:.2} p95 {:.2} max {:.2}) handle_len={handle_len:?} path_len={path_len:?}{}",
                            ls.p50,
                            ls.p95,
                            ls.max,
                            error.map(|e| format!(" read_error={e}")).unwrap_or_default()
                        ),
                    );
                    p.barrier()?;
                }
            }
        }
    }
    Ok(())
}

fn t_large_write(p: &mut Probe) -> io::Result<()> {
    for h2g in [true, false] {
        let dn = if h2g { "h2g" } else { "g2h" };
        let path = p.dir(h2g).join(format!("big-{dn}.bin"));
        let writer = p.host() == h2g;
        if writer {
            File::create(&path)?;
        }
        p.barrier()?;
        let fh = if writer {
            None
        } else {
            Some(open_read(&path)?)
        };
        p.barrier()?;
        if writer {
            let data = vec![0xABu8; BIG];
            let t = Instant::now();
            open_append(&path)?.write_all(&data)?;
            p.rec(&format!("large_write.{dn}.write_4MiB_ms"), ms(t.elapsed()));
        } else if let Some(f) = fh {
            let mut buf = vec![0u8; BIG];
            let (mut have, mut reads, mut first, mut max) = (0usize, 0usize, 0usize, 0usize);
            let t0 = Instant::now();
            let mut t_first = None;
            while have < BIG && t0.elapsed() < Duration::from_secs(15) {
                match f.seek_read(&mut buf[have..], have as u64)? {
                    0 => std::thread::sleep(Duration::from_millis(1)),
                    n => {
                        if reads == 0 {
                            first = n;
                            t_first = Some(t0.elapsed());
                        }
                        reads += 1;
                        max = max.max(n);
                        have += n;
                    }
                }
            }
            p.rec(
                &format!("large_write.{dn}.reader"),
                format!(
                    "got {have}/{BIG} bytes in {reads} reads (first read {first} B at {:?} ms, largest {max} B), complete after {} ms",
                    t_first.map(ms),
                    ms(t0.elapsed())
                ),
            );
        }
        p.barrier()?;
    }
    Ok(())
}

fn t_share_modes(p: &mut Probe) -> io::Result<()> {
    // a) host holds a tx file exclusively (share mode 0)
    let a = p.tx.join("excl-host.bin");
    if p.host() {
        fs::write(&a, b"x")?;
    }
    p.barrier()?;
    let held = if p.host() {
        Some(
            OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&a)?,
        )
    } else {
        None
    };
    p.barrier()?;
    if !p.host() {
        p.rec("share.host_exclusive.guest_open_read", res(&open_read(&a)));
    }
    p.barrier()?;
    drop(held);
    // b) guest holds an rx file exclusively
    let b = p.rx.join("excl-guest.bin");
    let held = if !p.host() {
        fs::write(&b, b"x")?;
        Some(
            OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&b)?,
        )
    } else {
        None
    };
    p.barrier()?;
    if p.host() {
        p.rec("share.guest_exclusive.host_open_read", res(&open_read(&b)));
        p.rec(
            "share.guest_exclusive.host_open_write",
            res(&OpenOptions::new()
                .write(true)
                .share_mode(SHARE_ALL)
                .open(&b)),
        );
    }
    p.barrier()?;
    drop(held);
    // c) guest holds an rx file without FILE_SHARE_DELETE, host deletes it
    let c = p.rx.join("nodelete.bin");
    let held = if !p.host() {
        fs::write(&c, b"x")?;
        Some(
            OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .open(&c)?,
        )
    } else {
        None
    };
    p.barrier()?;
    if p.host() {
        p.rec(
            "share.guest_no_share_delete.host_delete",
            res(&fs::remove_file(&c)),
        );
    }
    p.barrier()?;
    drop(held);
    // d) read-only mapping enforcement from the guest side
    if !p.host() {
        p.rec(
            "share.guest_write_to_readonly_tx",
            res(&fs::write(p.tx.join("guest-write.bin"), b"x")),
        );
        p.rec(
            "share.guest_append_tx_ctl",
            res(&open_append(&p.tx.join("ctl.bin"))),
        );
        p.rec(
            "share.guest_delete_tx_ctl",
            res(&fs::remove_file(p.tx.join("excl-host.bin"))),
        );
    }
    p.barrier()?;
    Ok(())
}

fn t_locks(p: &mut Probe) -> io::Result<()> {
    for guest_locks in [true, false] {
        let (path, label) = if guest_locks {
            (p.rx.join("lock-guest.bin"), "guest_locked")
        } else {
            (p.tx.join("lock-host.bin"), "host_locked")
        };
        let owner = p.host() != guest_locks;
        let held = if owner {
            fs::write(&path, [0u8; 16])?;
            let f = OpenOptions::new()
                .read(true)
                .write(guest_locks || p.host())
                .share_mode(SHARE_ALL)
                .open(&path)?;
            let r = lock_res(f.try_lock());
            p.rec(&format!("locks.{label}.owner_try_lock"), r);
            Some(f)
        } else {
            None
        };
        p.barrier()?;
        if !owner {
            match open_read(&path) {
                Ok(f) => {
                    p.rec(
                        &format!("locks.{label}.peer_try_lock"),
                        lock_res(f.try_lock()),
                    );
                    p.rec(
                        &format!("locks.{label}.peer_try_lock_shared"),
                        lock_res(f.try_lock_shared()),
                    );
                    let mut b = [0u8; 4];
                    p.rec(
                        &format!("locks.{label}.peer_read_locked_range"),
                        res(&f.seek_read(&mut b, 0)),
                    );
                }
                Err(e) => p.rec(&format!("locks.{label}.peer_open"), res::<()>(&Err(e))),
            }
        }
        p.barrier()?;
        drop(held);
    }
    Ok(())
}

fn t_dir_notify(p: &mut Probe) -> io::Result<()> {
    for h2g in [true, false] {
        let dn = if h2g { "h2g" } else { "g2h" };
        let dir = p.dir(h2g).to_path_buf();
        let writer = p.host() == h2g;
        let mut watch = None;
        if !writer {
            match DirWatch::new(&dir).and_then(|mut w| w.arm().map(|_| w)) {
                Ok(w) => watch = Some(w),
                Err(e) => p.rec(&format!("notify.{dn}.arm"), res::<()>(&Err(e))),
            }
        }
        p.barrier()?;
        if writer {
            let f = dir.join(format!("notify-{dn}.bin"));
            fs::write(&f, b"hello")?;
            open_append(&f)?.write_all(b" world")?;
        } else if let Some(w) = &mut watch {
            let t0 = Instant::now();
            let r = w.wait(Duration::from_secs(3));
            let v = match r {
                Ok(Some(ev)) => format!(
                    "notification after {} ms: {:?}",
                    ms(t0.elapsed()),
                    ev.iter()
                        .map(|(a, n)| format!("action{a}:{n}"))
                        .collect::<Vec<_>>()
                ),
                Ok(None) => "NO notification within 3000 ms".into(),
                Err(e) => res::<()>(&Err(e)),
            };
            p.rec(&format!("notify.{dn}.watcher"), v);
        }
        p.barrier()?;
    }
    Ok(())
}

fn t_delete_replace(p: &mut Probe) -> io::Result<()> {
    for h2g in [true, false] {
        let dn = if h2g { "h2g" } else { "g2h" };
        let dir = p.dir(h2g).to_path_buf();
        let owner = p.host() == h2g;
        // delete while the peer holds a handle
        let del = dir.join(format!("del-{dn}.bin"));
        if owner {
            fs::write(&del, b"AAAA")?;
        }
        p.barrier()?;
        let held = if owner { None } else { Some(open_read(&del)?) };
        p.barrier()?;
        if owner {
            p.rec(
                &format!("delete.{dn}.owner_delete_while_peer_open"),
                res(&fs::remove_file(&del)),
            );
            p.rec(
                &format!("delete.{dn}.owner_path_exists_after"),
                del.exists(),
            );
        }
        p.barrier()?;
        if let Some(f) = &held {
            let mut b = [0u8; 4];
            let r = f.seek_read(&mut b, 0);
            p.rec(
                &format!("delete.{dn}.peer_read_via_old_handle"),
                format!(
                    "{} {:?}",
                    res(&r),
                    r.ok()
                        .map(|n| String::from_utf8_lossy(&b[..n]).into_owned())
                ),
            );
            p.rec(
                &format!("delete.{dn}.peer_open_path"),
                res(&open_read(&del)),
            );
        }
        p.barrier()?;
        drop(held);
        // replace by rename while the peer holds a handle
        let rep = dir.join(format!("rep-{dn}.bin"));
        if owner {
            fs::write(&rep, b"v1")?;
        }
        p.barrier()?;
        let held = if owner {
            None
        } else {
            let f = open_read(&rep)?;
            let id = win::file_info(&f)?.identity;
            Some((f, id))
        };
        p.barrier()?;
        if owner {
            let tmp = dir.join(format!("rep-{dn}.tmp"));
            fs::write(&tmp, b"v2")?;
            p.rec(
                &format!("replace.{dn}.owner_rename_over_open_file"),
                res(&fs::rename(&tmp, &rep)),
            );
        }
        p.barrier()?;
        if let Some((f, id)) = &held {
            let mut b = [0u8; 2];
            let r = f.seek_read(&mut b, 0);
            p.rec(
                &format!("replace.{dn}.peer_old_handle_content"),
                format!(
                    "{} {:?}",
                    res(&r),
                    r.ok()
                        .map(|n| String::from_utf8_lossy(&b[..n]).into_owned())
                ),
            );
            match open_read(&rep) {
                Ok(nf) => {
                    let nid = win::file_info(&nf)?.identity;
                    let mut b2 = [0u8; 2];
                    let n = nf.seek_read(&mut b2, 0).unwrap_or(0);
                    p.rec(
                        &format!("replace.{dn}.peer_path"),
                        format!(
                            "identity_changed={} content={:?}",
                            nid != *id,
                            String::from_utf8_lossy(&b2[..n])
                        ),
                    );
                }
                Err(e) => p.rec(&format!("replace.{dn}.peer_path"), res::<()>(&Err(e))),
            }
        }
        p.barrier()?;
    }
    Ok(())
}

fn poll_map(map: &Mapping, want: u64, dur: Duration) -> String {
    let t0 = Instant::now();
    loop {
        let v = map.read_u64(0);
        if v == want {
            return format!("seen 0x{v:x} after {} ms", ms(t0.elapsed()));
        }
        if t0.elapsed() >= dur {
            return format!("NOT seen within {} ms (value 0x{v:x})", dur.as_millis());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn read_first_u64(path: &Path) -> String {
    let mut b = [0u8; 8];
    match open_read(path).and_then(|f| f.seek_read(&mut b, 0)) {
        Ok(8) => format!("0x{:x}", u64::from_le_bytes(b)),
        r => res(&r),
    }
}

fn t_mmap(p: &mut Probe) -> io::Result<()> {
    for h2g in [true, false] {
        let dn = if h2g { "h2g" } else { "g2h" };
        let path = p.dir(h2g).join(format!("mm-{dn}.bin"));
        let writer = p.host() == h2g;
        let value = if h2g { 0x1111_2222u64 } else { 0x3333_4444u64 };
        if p.host() {
            fs::write(&path, vec![0u8; 4096])?;
        }
        p.barrier()?;
        let opened = if writer {
            OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(SHARE_ALL)
                .open(&path)
        } else {
            open_read(&path)
        };
        let mapped = opened.and_then(|f| Mapping::new(&f, 4096, writer).map(|m| (f, m)));
        p.rec(
            &format!("mmap.{dn}.map_{}", if writer { "rw" } else { "ro" }),
            res(&mapped),
        );
        p.barrier()?;
        if let Ok((f, m)) = &mapped {
            if writer {
                m.write_u64(0, value);
            } else {
                let r = poll_map(m, value, Duration::from_secs(2));
                p.rec(&format!("mmap.{dn}.reader_view_no_flush"), r);
                p.rec(
                    &format!("mmap.{dn}.reader_readfile_no_flush"),
                    read_first_u64(&path),
                );
            }
            p.barrier()?;
            if writer {
                p.rec(&format!("mmap.{dn}.writer_flush_view"), res(&m.flush()));
            } else {
                let r = poll_map(m, value, Duration::from_secs(2));
                p.rec(&format!("mmap.{dn}.reader_view_after_flushview"), r);
                p.rec(
                    &format!("mmap.{dn}.reader_readfile_after_flushview"),
                    read_first_u64(&path),
                );
            }
            p.barrier()?;
            if writer {
                p.rec(&format!("mmap.{dn}.writer_flush_file"), res(&f.sync_all()));
            } else {
                let r = poll_map(m, value, Duration::from_secs(2));
                p.rec(&format!("mmap.{dn}.reader_view_after_flushfile"), r);
                p.rec(
                    &format!("mmap.{dn}.reader_readfile_after_flushfile"),
                    read_first_u64(&path),
                );
            }
        } else {
            p.barrier()?;
            p.barrier()?;
        }
        p.barrier()?;
    }
    Ok(())
}

fn t_rtt(p: &mut Probe) -> io::Result<()> {
    let to_io = |e: crate::transport::TransportError| io::Error::other(e.to_string());
    for (label, poll) in [
        ("poll_1ms", PollConfig::fixed(Duration::from_millis(1))),
        ("poll_0ms_yield", PollConfig::fixed(Duration::ZERO)),
    ] {
        let txf = p.tx.join(format!("pp-{label}.bin"));
        let rxf = p.rx.join(format!("pp-{label}.bin"));
        let limit = 1 << 20;
        if p.host() {
            create_transport_file(&txf, H2G_FORMAT, limit).map_err(to_io)?;
            create_transport_file(&rxf, G2H_FORMAT, limit).map_err(to_io)?;
        }
        p.barrier()?;
        let (mut w, mut r) = if p.host() {
            (
                FileWriter::open(&txf, H2G_FORMAT, limit, false, false, None).map_err(to_io)?,
                FileReader::open(&rxf, G2H_FORMAT, poll, limit, false, None).map_err(to_io)?,
            )
        } else {
            (
                FileWriter::open(&rxf, G2H_FORMAT, limit, false, false, None).map_err(to_io)?,
                FileReader::open(&txf, H2G_FORMAT, poll, limit, true, None).map_err(to_io)?,
            )
        };
        p.barrier()?;
        let mut buf = [0u8; 64];
        let mut rtts = Vec::new();
        for i in 0..RTT_ROUNDS {
            let deadline = Some(Instant::now() + Duration::from_secs(30));
            if p.host() {
                let msg = record(i);
                let t = Instant::now();
                w.write_all(&msg).map_err(to_io)?;
                r.read_exact(&mut buf, deadline, None).map_err(to_io)?;
                if i >= 10 {
                    rtts.push(t.elapsed());
                }
                if buf != msg {
                    return Err(io::Error::other("echo mismatch"));
                }
            } else {
                r.read_exact(&mut buf, deadline, None).map_err(to_io)?;
                w.write_all(&buf).map_err(to_io)?;
            }
        }
        if p.host() {
            let s = Stats::from_durations(&rtts);
            p.rec(
                &format!("rtt.64B.{label}"),
                format!(
                    "n {} min {:.3} mean {:.3} p50 {:.3} p95 {:.3} p99 {:.3} max {:.3} ms",
                    s.n, s.min, s.mean, s.p50, s.p95, s.p99, s.max
                ),
            );
        }
        p.barrier()?;
    }
    Ok(())
}

type Test = fn(&mut Probe) -> io::Result<()>;

const TESTS: &[(&str, Test)] = &[
    ("barrier", t_barrier_latency),
    ("visibility", t_visibility),
    ("inplace", t_inplace),
    ("growth_long", t_growth_long),
    ("large_write", t_large_write),
    ("share_modes", t_share_modes),
    ("locks", t_locks),
    ("dir_notify", t_dir_notify),
    ("delete_replace", t_delete_replace),
    ("mmap", t_mmap),
    ("rtt", t_rtt),
];

/// Run every test. Stops at the first failure (lock-step would be broken).
pub fn run_tests(p: &mut Probe) -> Result<(), String> {
    p.barrier().map_err(|e| format!("initial barrier: {e}"))?;
    p.rec(
        "environment",
        format!(
            "computer={} user={}",
            std::env::var("COMPUTERNAME").unwrap_or_default(),
            std::env::var("USERNAME").unwrap_or_default()
        ),
    );
    for (name, t) in TESTS {
        if let Err(e) = t(p) {
            let msg = format!("test {name} failed: {e}");
            p.rec("error", &msg);
            return Err(msg);
        }
    }
    p.rec("done", "all tests executed");
    Ok(())
}

/// Guest side entry point (`wsb-agent diag-guest --tx DIR --rx DIR`).
pub fn run_guest(tx: PathBuf, rx: PathBuf) -> Result<(), String> {
    let mut p = Probe::new(Role::Guest, tx, rx).map_err(|e| e.to_string())?;
    run_tests(&mut p)
}

/// Host side entry point (`wsb-toolkit diag fs [--local] [--keep]`).
pub fn run_host(local: bool, keep: bool) -> Result<(), String> {
    let home = sandbox::home_dir().map_err(|e| e.to_string())?;
    let layout = SessionLayout::create(&home, "diag").map_err(|e| e.to_string())?;
    layout.install_agent().map_err(|e| e.to_string())?;
    fs::write(layout.tx_dir().join("ctl.bin"), [0u8; 8]).map_err(|e| e.to_string())?;
    fs::write(layout.rx_dir().join("ctl.bin"), [0u8; 8]).map_err(|e| e.to_string())?;

    let env_label = if local {
        "HOST-ONLY (both ends on the host, NOT a sandbox measurement)"
    } else {
        "WINDOWS SANDBOX (guest end inside the sandbox, mapped folders)"
    };
    println!("== wsb-bridge filesystem probe: {env_label}");
    println!("== session dir: {}", layout.root.display());

    let mut sandbox_id = None;
    let mut child = None;
    let started = if local {
        Command::new(layout.agent_exe())
            .args(["diag-guest", "--tx"])
            .arg(layout.tx_dir())
            .arg("--rx")
            .arg(layout.rx_dir())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|c| child = Some(c))
            .map_err(|e| e.to_string())
    } else {
        sandbox::wsb_start(&sandbox::sandbox_config_xml(
            &layout,
            &Default::default(),
            None,
        ))
        .and_then(|id| {
            sandbox_id = Some(id.clone());
            println!("== sandbox {id} started");
            sandbox::wsb_spawn_detached(
                &id,
                GUEST_AGENT_EXE,
                &format!("diag-guest --tx {GUEST_TX_DIR} --rx {GUEST_RX_DIR}"),
            )
        })
    };

    let result = started.and_then(|_| {
        let mut p =
            Probe::new(Role::Host, layout.tx_dir(), layout.rx_dir()).map_err(|e| e.to_string())?;
        run_tests(&mut p)?;
        Ok(p.lines)
    });

    // Give the guest a moment to flush its results file.
    std::thread::sleep(Duration::from_millis(500));
    let guest = fs::read_to_string(layout.rx_dir().join("guest-results.txt")).unwrap_or_default();
    let mut report = format!("# wsb-bridge filesystem probe\n# environment: {env_label}\n\n");
    if let Ok(lines) = &result {
        for l in lines {
            report.push_str(l);
            report.push('\n');
        }
    }
    report.push_str("\n# guest results\n");
    for l in guest.lines() {
        // Untrusted text from the sandbox: strip control characters.
        let clean: String = l.chars().filter(|c| !c.is_control()).collect();
        report.push_str(&clean);
        report.push('\n');
    }
    let report_path = home.join(format!(
        "diag-report-{}.txt",
        layout
            .root
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
    ));
    let _ = fs::write(&report_path, &report);
    println!("\n== report written to {}", report_path.display());

    if let Some(mut c) = child {
        let _ = c.wait();
    }
    // The probe only writes files into rx: no sub-folder is entered here,
    // whether the sandbox stopped or not (one would be quarantined).
    if let Some(id) = &sandbox_id {
        match sandbox::wsb_stop(id, Duration::from_secs(60)) {
            Ok(()) => println!("== sandbox {id} stopped"),
            Err(e) => eprintln!("== {e}"),
        }
    }
    if !keep {
        match sandbox::cleanup_session(
            &layout,
            &home,
            sandbox::RxWriter::MaybeRunning,
            Duration::from_secs(30),
        ) {
            Ok(None) => {}
            Ok(Some(q)) => eprintln!("== cleanup: sandbox files moved to {}", q.display()),
            Err(e) => eprintln!("== cleanup: {e}"),
        }
    }
    result.map(|_| ())
}
