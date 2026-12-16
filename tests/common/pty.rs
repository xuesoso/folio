//! A child process on a pseudo-terminal whose master end we hold.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Window size in cells and the pixel size of one cell.
#[derive(Debug, Clone, Copy)]
pub struct Win {
    pub cols: u16,
    pub rows: u16,
    pub cell_w: u16,
    pub cell_h: u16,
}

/// A pty master plus the spawned child using its slave as the controlling
/// terminal. Dropping it makes sure nothing is left running.
pub struct PtySession {
    /// `None` once hung up.
    master: Option<File>,
    pub child: Child,
}

impl Drop for PtySession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl PtySession {
    /// Run `cmd` on a fresh pty. `ignore_sighup` starts it with SIGHUP ignored,
    /// so that losing the terminal is something it has to notice by itself.
    pub fn spawn(mut cmd: Command, win: Win, ignore_sighup: bool) -> PtySession {
        // `ptsname` answers from a single static buffer, so two tests allocating
        // ptys at once can each be handed the other's name — and then closing a
        // master hangs up somebody else's child, not ours. Allocate one at a time.
        static PTY_ALLOC: OnceLock<Mutex<()>> = OnceLock::new();
        let _guard = PTY_ALLOC.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner());

        let fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
        assert!(fd >= 0, "posix_openpt: {}", std::io::Error::last_os_error());
        let master = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        // Close-on-exec, or the child inherits the master and the pty can never
        // hang up: our close leaves the child holding the last reference to the
        // terminal it is supposedly losing.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        assert_eq!(unsafe { libc::grantpt(fd) }, 0);
        assert_eq!(unsafe { libc::unlockpt(fd) }, 0);

        // A believable window, so the TUI lays out and paints something.
        let ws = libc::winsize {
            ws_row: win.rows,
            ws_col: win.cols,
            ws_xpixel: win.cols * win.cell_w,
            ws_ypixel: win.rows * win.cell_h,
        };
        unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &ws) };

        let name = unsafe { std::ffi::CStr::from_ptr(libc::ptsname(fd)) };
        let slave_path = name.to_str().expect("pts name is utf-8").to_owned();
        let slave = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&slave_path)
            .expect("open pty slave");

        cmd.stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()));
        // Give the child its own session with this pty as the controlling
        // terminal — the shape a terminal emulator sets up, and the one where a
        // hangup is meaningful.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if ignore_sighup {
                    libc::signal(libc::SIGHUP, libc::SIG_IGN); // survives exec
                }
                Ok(())
            });
        }
        let child = cmd.spawn().expect("spawn on a pty");
        // The parent must not keep the slave open: while any writer exists the
        // master's close is not a hangup at all.
        drop(slave);
        PtySession { master: Some(master), child }
    }

    /// Resize the window; the kernel tells the child with SIGWINCH.
    pub fn resize(&self, win: Win) {
        let ws = libc::winsize {
            ws_row: win.rows,
            ws_col: win.cols,
            ws_xpixel: win.cols * win.cell_w,
            ws_ypixel: win.rows * win.cell_h,
        };
        unsafe { libc::ioctl(self.master().as_raw_fd(), libc::TIOCSWINSZ, &ws) };
    }

    fn master(&self) -> &File {
        self.master.as_ref().expect("pty already hung up")
    }

    /// Another handle on the master, e.g. for a reader thread.
    pub fn reader(&self) -> File {
        self.master().try_clone().expect("dup pty master")
    }

    /// Type `bytes` at the child.
    pub fn send(&self, bytes: &[u8]) {
        let _ = self.master().write_all(bytes);
    }

    /// One read, waiting up to `wait`. `None` when nothing came (or it is gone).
    pub fn read_once(&self, wait: Duration, buf: &mut [u8]) -> Option<usize> {
        let mut pfd = libc::pollfd { fd: self.master().as_raw_fd(), events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut pfd, 1, wait.as_millis() as i32) } <= 0 {
            return None;
        }
        self.master().read(buf).ok().filter(|&n| n > 0)
    }

    /// Close the master: the terminal is gone.
    pub fn hang_up(&mut self) {
        self.master = None;
    }

    /// How long until the child exits, or `None` if it outlives `limit`.
    pub fn wait_for_exit(&mut self, limit: Duration) -> Option<Duration> {
        let start = Instant::now();
        while start.elapsed() < limit {
            match self.child.try_wait().expect("try_wait") {
                Some(_) => return Some(start.elapsed()),
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        None
    }
}
