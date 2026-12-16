//! Runs a program against a [`FakeTerm`], types at it, and times how long the
//! visible picture takes to settle.

use std::collections::VecDeque;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::faketerm::{FakeTerm, Stats};
use super::pty::{PtySession, Win};

/// A simulated link between the program and the terminal.
#[derive(Debug, Clone, Copy)]
pub struct Link {
    /// Bytes per second; `None` is unlimited.
    pub rate: Option<f64>,
    /// Added once to every measured latency.
    pub rtt: Duration,
    /// Bytes the link accepts ahead of delivery (ssh window + socket buffers).
    pub buffer: usize,
    /// Compress like `ssh -C` (one zlib stream, flushed per packet).
    pub compress: bool,
}

impl Link {
    pub const LOCAL: Link = Link { rate: None, rtt: Duration::ZERO, buffer: 2 << 20, compress: false };
}

#[derive(Default)]
struct Queue {
    chunks: VecDeque<Vec<u8>>,
    bytes: usize,
    closed: bool,
}

pub struct Session {
    pub term: FakeTerm,
    pub pty: PtySession,
    link: Link,
    queue: Arc<(Mutex<Queue>, Condvar)>,
    /// When the link is free to deliver the next chunk.
    free_at: Instant,
    started: Instant,
    zlib: flate2::Compress,
}

/// What one action cost.
#[derive(Debug, Clone)]
pub struct Cost {
    /// Action to last visible change; zero if nothing visible changed.
    pub latency: Duration,
    /// From the first visible change to the last: above a frame or so, the new
    /// picture was seen coming in piece by piece.
    pub spread: Duration,
    pub stats: Stats,
    /// Visible images whose pixels never arrived.
    pub missing: usize,
}

impl Session {
    pub fn start(cmd: Command, win: Win, link: Link) -> Session {
        let started = Instant::now();
        let pty = PtySession::spawn(cmd, win, false);
        let queue: Arc<(Mutex<Queue>, Condvar)> = Arc::default();
        let (mut reader, q) = (pty.reader(), queue.clone());
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 1 << 16];
            loop {
                let n = reader.read(&mut buf).unwrap_or(0);
                let (lock, cond) = &*q;
                let mut g = lock.lock().unwrap();
                if n == 0 {
                    g.closed = true;
                    cond.notify_all();
                    return;
                }
                g.chunks.push_back(buf[..n].to_vec());
                g.bytes += n;
                cond.notify_all();
                while g.bytes >= link.buffer && !g.closed {
                    g = cond.wait(g).unwrap(); // the link is full: back-pressure
                }
            }
        });
        Session { term: FakeTerm::new(win), pty, link, queue, free_at: started, started, zlib: flate2::Compress::new(flate2::Compression::new(6), true) }
    }

    /// Bytes `chunk` takes on the link.
    fn wire_len(&mut self, chunk: &[u8]) -> usize {
        if !self.link.compress {
            return chunk.len();
        }
        let before = self.zlib.total_out();
        let mut out = Vec::with_capacity(chunk.len() + 1024);
        self.zlib.compress_vec(chunk, &mut out, flate2::FlushCompress::Partial).expect("deflate");
        (self.zlib.total_out() - before) as usize
    }

    /// Deliver the next chunk, waiting up to `wait` for one. False on timeout.
    fn pump(&mut self, wait: Duration) -> bool {
        let chunk = {
            let (lock, cond) = &*self.queue;
            let mut g = lock.lock().unwrap();
            if g.chunks.is_empty() {
                g = cond.wait_timeout(g, wait).unwrap().0;
            }
            let Some(c) = g.chunks.pop_front() else { return false };
            g.bytes -= c.len();
            cond.notify_all();
            c
        };
        let wire = self.wire_len(&chunk);
        self.term.stats.wire_bytes += wire as u64;
        if let Some(rate) = self.link.rate {
            let start = self.free_at.max(Instant::now());
            self.free_at = start + Duration::from_secs_f64(wire as f64 / rate);
            std::thread::sleep(self.free_at.saturating_duration_since(Instant::now()));
        }
        self.term.feed(&chunk);
        if !self.term.replies.is_empty() {
            let r = std::mem::take(&mut self.term.replies);
            self.pty.send(&r);
        }
        true
    }

    /// Process output until none has come for `quiet`. Waiting on data rather than
    /// on the picture matters: a large upload changes nothing until it completes.
    pub fn settle(&mut self, quiet: Duration, limit: Duration) {
        let start = Instant::now();
        let mut last = start;
        while last.elapsed() < quiet && start.elapsed() < limit {
            if self.pump(Duration::from_millis(10)) {
                last = Instant::now();
            }
        }
    }

    /// Everything so far, timed from the program's start.
    pub fn since_start(&mut self) -> Cost {
        self.cost_since(self.started)
    }

    fn cost_since(&mut self, start: Instant) -> Cost {
        let latency = self
            .term
            .last_visible_change
            .filter(|t| *t > start)
            .map_or(Duration::ZERO, |t| t - start + self.link.rtt);
        let last = self.term.last_visible_change;
        let spread = self.term.first_visible_change.take().zip(last).map_or(Duration::ZERO, |(a, b)| b - a);
        Cost { latency, spread, stats: self.term.take_stats(), missing: self.term.missing_ids().len() }
    }

    /// Type `keys` once and measure until the picture settles.
    pub fn act(&mut self, keys: &[u8], quiet: Duration) -> Cost {
        self.term.take_stats();
        self.term.first_visible_change = None;
        let start = Instant::now();
        self.pty.send(keys);
        self.settle(quiet, Duration::from_secs(60));
        self.cost_since(start)
    }

    /// Type `keys` once and measure for exactly `time`, as someone who does not
    /// wait for output to end.
    pub fn act_for(&mut self, keys: &[u8], time: Duration) -> Cost {
        self.term.take_stats();
        self.term.first_visible_change = None;
        let start = Instant::now();
        self.pty.send(keys);
        while start.elapsed() < time {
            self.pump((time - start.elapsed().min(time)).min(Duration::from_millis(5)));
        }
        self.cost_since(start)
    }

    /// Hold `keys[0]`, then `keys[1]`…, for `held` in total, repeating every
    /// `interval`; then measure from the release.
    pub fn hold(&mut self, keys: &[&[u8]], held: Duration, interval: Duration, quiet: Duration) -> Cost {
        self.term.take_stats();
        let start = Instant::now();
        let mut next = start;
        while start.elapsed() < held {
            if Instant::now() >= next {
                let turn = start.elapsed().as_secs_f64() / held.as_secs_f64() * keys.len() as f64;
                self.pty.send(keys[(turn as usize).min(keys.len() - 1)]);
                next += interval;
            }
            self.pump(next.saturating_duration_since(Instant::now()).min(Duration::from_millis(5)));
        }
        let released = Instant::now();
        self.settle(quiet, Duration::from_secs(120));
        self.cost_since(released)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let (lock, cond) = &*self.queue;
        lock.lock().unwrap().closed = true;
        cond.notify_all();
    }
}

/// The multiplexer folio is made to believe it runs in. The output is what it
/// would hand that multiplexer, without one being involved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Env {
    Direct,
    Herdr,
    Tmux,
}

/// A scratch directory of our own, removed on drop.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("folio-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Make `cmd` ignore the multiplexer and terminal the tests themselves run in,
/// and keep its config and state in `scratch`.
pub fn isolate(cmd: &mut Command, scratch: &Path) {
    for (k, _) in std::env::vars_os() {
        let name = k.to_string_lossy();
        if ["HERDR", "TMUX", "KITTY", "GHOSTTY", "TERM", "FOLIO", "SSH", "XDG"].iter().any(|p| name.starts_with(p)) {
            cmd.env_remove(&k);
        }
    }
    cmd.env("HOME", scratch)
        .env("XDG_CONFIG_HOME", scratch.join("config"))
        .env("XDG_DATA_HOME", scratch.join("data"))
        .env("XDG_STATE_HOME", scratch.join("state"))
        .env("XDG_RUNTIME_DIR", scratch.join("run"))
        .env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor");
    for d in ["config", "data", "state", "run"] {
        std::fs::create_dir_all(scratch.join(d)).expect("scratch subdir");
    }
}

/// `folio <doc>` as it behaves in `env`.
pub fn folio_cmd(folio: &Path, doc: &Path, env: Env, scratch: &Path) -> Command {
    let mut cmd = Command::new(folio);
    cmd.arg(doc);
    isolate(&mut cmd, scratch);
    match env {
        Env::Direct => {}
        Env::Herdr => {
            cmd.env("HERDR_ENV", "1").env("TERM_PROGRAM", "herdr");
        }
        Env::Tmux => {
            // folio asks tmux whether passthrough is allowed: say yes.
            use std::os::unix::fs::PermissionsExt;
            let bin = scratch.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let stub = bin.join("tmux");
            std::fs::write(&stub, "#!/bin/sh\ncase \"$*\" in *allow-passthrough*) echo on;; esac\n").unwrap();
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
            let path = std::env::var("PATH").unwrap_or_default();
            cmd.env("PATH", format!("{}:{path}", bin.display())).env("TMUX", "/nonexistent,1,0").env("TERM", "tmux-256color");
        }
    }
    cmd
}
