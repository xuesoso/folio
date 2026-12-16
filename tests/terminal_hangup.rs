//! The terminal going away must end the viewer, not detach it.
//!
//! Closing a pty master (a terminal window closed, the emulator quit, an ssh
//! link dropped) leaves the slave permanently at EOF. crossterm's Unix event
//! source answers that by calling `read(2)` in a loop that never ends, so
//! `event::poll` never returns — and a TUI that waits inside it is left pinned
//! at 100% CPU with no terminal, deaf to its own SIGTERM flag because its run
//! loop never gets another turn. Nor does closing a master reliably raise
//! SIGHUP, so the signal handler is no defence.
//!
//! A hangup normally *also* signals the foreground process group, and folio,
//! which handles no signals, is usually killed by that before the spin can bite.
//! That is luck, not design: only the foreground group of the session is
//! signalled, and a parent can catch or ignore the signal on folio's behalf —
//! which is when folio has been seen surviving as a spinning orphan. So the test
//! below has the child ignore SIGHUP, leaving the hangup itself as the only
//! thing folio can notice. Without `src/terminal/tty.rs` it then hangs until the
//! harness times it out, with the process spinning throughout.

#![cfg(unix)]

mod common;

use std::process::Command;
use std::time::{Duration, Instant};

use common::pty::{PtySession, Win};

/// Run folio on a fresh pty, with config/state dirs of its own so the
/// developer's real `config.toml` and resume state stay out of it.
fn spawn(args: &[&str]) -> PtySession {
    let cfg = std::env::temp_dir().join(format!("folio-hangup-{}", std::process::id()));
    std::fs::create_dir_all(&cfg).expect("scratch config dir");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_folio"));
    cmd.args(args)
        .env("TERM", "xterm-256color")
        .env("XDG_CONFIG_HOME", &cfg)
        .env("XDG_DATA_HOME", &cfg)
        .env("XDG_STATE_HOME", &cfg)
        .env_remove("TMUX");
    // SIGHUP ignored: this is folio in the situation that matters, losing its
    // terminal with no signal coming to end it. Testing the case SIGHUP already
    // handles would test the kernel, not folio.
    PtySession::spawn(cmd, Win { cols: 120, rows: 40, cell_w: 8, cell_h: 16 }, true)
}

/// Read whatever the TUI paints, up to `budget`, so we know it reached its
/// event loop before we pull the terminal out from under it.
fn read_some(s: &PtySession, budget: Duration) -> Vec<u8> {
    let mut got = Vec::new();
    let mut buf = [0u8; 8192];
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        match s.read_once(Duration::from_millis(100), &mut buf) {
            Some(n) => got.extend_from_slice(&buf[..n]),
            None if !got.is_empty() => break,
            None => {}
        }
    }
    got
}

/// Keep reading for `dur` and throw it away. A terminal that stops reading
/// backs the pty up until the program blocks in `write` — which turns the
/// later hangup into a plain write error the program handles anyway. To test
/// the real hazard the program has to be parked in its *event wait* when the
/// terminal disappears, so we keep playing the part of a live terminal right
/// up to the moment we vanish.
fn drain_for(s: &PtySession, dur: Duration) {
    let mut buf = [0u8; 8192];
    let deadline = Instant::now() + dur;
    while Instant::now() < deadline {
        s.read_once(Duration::from_millis(50), &mut buf);
    }
}

/// CPU seconds the child has burned so far (Linux only; 0 elsewhere, which
/// makes the assertions that use it vacuously true rather than wrong).
fn cpu_secs(s: &PtySession) -> f64 {
    let path = format!("/proc/{}/stat", s.child.id());
    let Ok(stat) = std::fs::read_to_string(path) else {
        return 0.0;
    };
    // Fields after the (possibly paren-laden) comm: utime is 14th, stime 15th.
    let Some(rest) = stat.rsplit_once(')') else { return 0.0 };
    let f: Vec<&str> = rest.1.split_whitespace().collect();
    let ticks: f64 = match (f.get(11), f.get(12)) {
        (Some(u), Some(s)) => u.parse().unwrap_or(0.0) + s.parse::<f64>().unwrap_or(0.0),
        _ => return 0.0,
    };
    ticks / 100.0 // sysconf(_SC_CLK_TCK) is 100 on every platform we ship to
}

/// The sample document the viewer opens. Any real page will do; this one ships
/// with the repo.
fn sample() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("samples/sample.pdf")
}

/// The bug, exactly: pull the terminal away and the process must go with it.
#[test]
fn closing_the_terminal_exits_instead_of_spinning() {
    let doc = sample();
    let mut s = spawn(&[doc.to_str().unwrap()]);
    let drawn = read_some(&s, Duration::from_secs(3));
    assert!(!drawn.is_empty(), "the TUI never painted; test setup is wrong");
    // Let the page prefetch finish so the loop is parked in its event wait — the
    // state the hangup has to be survived from. While there is prefetch work
    // queued the loop polls with a zero timeout and keeps passing through code
    // that writes to the terminal, which fails loudly and exits of its own accord.
    drain_for(&s, Duration::from_millis(1500));

    let before = cpu_secs(&s);
    s.hang_up();

    let took = s.wait_for_exit(Duration::from_secs(5));
    let burned = cpu_secs(&s) - before;
    assert!(
        took.is_some(),
        "still running 5s after the terminal hung up (burned {burned:.2}s of CPU doing it)"
    );
    // Exiting is the point; not melting a core on the way out is the other half.
    assert!(
        burned < 1.0,
        "burned {burned:.2}s of CPU reacting to a hangup that should cost nothing"
    );
}

/// The hangup path must not have cost us the ordinary one: `kill` still works.
/// folio installs no SIGTERM handler, so this is the default action doing its
/// job — worth pinning so a future handler can't quietly swallow it the way a
/// SIGHUP handler would have swallowed the hangup.
#[test]
fn sigterm_still_exits_cleanly() {
    let doc = sample();
    let mut s = spawn(&[doc.to_str().unwrap()]);
    assert!(!read_some(&s, Duration::from_secs(3)).is_empty(), "the TUI never painted");

    unsafe { libc::kill(s.child.id() as libc::pid_t, libc::SIGTERM) };
    assert!(
        s.wait_for_exit(Duration::from_secs(5)).is_some(),
        "SIGTERM no longer ends the process"
    );
}
