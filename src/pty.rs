//! PTY lifecycle: spawn a shell behind a pseudo-terminal and pump its output
//! into the async event loop.
//!
//! `portable-pty` exposes blocking `std::io` readers, so each pane gets a
//! dedicated OS thread that reads bytes and forwards them over a Tokio channel.
//! This keeps the single async loop from ever blocking on a slow child.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;

use anyhow::Result;
use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use tokio::sync::mpsc::Sender;

/// How many PTY chunks may sit in flight before the reader threads block.
///
/// This channel is **bounded on purpose**. With an unbounded channel a pane
/// producing output faster than the UI can render it (a build log, `yes`, a
/// `cat` of something huge) grows the queue without limit while the loop is
/// parked writing a frame to a slow client — memory climbs until the machine
/// gives up. Blocking the reader thread instead lets the kernel's PTY buffer
/// fill, which back-pressures the child process: exactly what a terminal is
/// supposed to do.
pub const PTY_QUEUE: usize = 256;

/// Output routed from a PTY reader thread to the main loop.
pub enum PtyEvent {
    /// A chunk of bytes from pane `id`.
    Data { id: u64, bytes: Vec<u8> },
    /// The shell for pane `id` exited, or its PTY closed.
    Exited { id: u64 },
}

/// The writable/controllable side of a spawned pane, owned by [`crate::state::Pane`].
pub struct PtyProcess {
    /// Input for the pane's writer thread. Writing to the PTY directly would
    /// block the server's only loop whenever the program stops reading.
    input: mpsc::Sender<Vec<u8>>,
    master: Box<dyn MasterPty + Send>,
    /// Fallback for when the shell has no pid to signal.
    killer: Box<dyn ChildKiller + Send + Sync>,
    /// The child's pid, which is also its process-group id (`portable-pty` makes
    /// the child a session leader). Kept so we can signal the *whole* group.
    pid: Option<u32>,
    /// Set by the waiter thread once the shell has exited and been reaped.
    exited: Arc<AtomicBool>,
}

impl PtyProcess {
    /// Spawn `$SHELL` behind a new PTY sized `cols`x`rows` and start streaming its
    /// output to `tx`, tagged with `id`.
    pub fn spawn(id: u64, cols: u16, rows: u16, tx: Sender<PtyEvent>) -> Result<Self> {
        let pty_system = native_pty_system();
        let pair = pty_system.openpty(PtySize {
            rows: rows.max(1),
            cols: cols.max(1),
            pixel_width: 0,
            pixel_height: 0,
        })?;

        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_string());
        let mut cmd = CommandBuilder::new(shell);
        cmd.env("TERM", "xterm-256color");
        if let Ok(cwd) = std::env::current_dir() {
            cmd.cwd(cwd);
        }

        let mut child = pair.slave.spawn_command(cmd)?;
        let pid = child.process_id();
        let killer = child.clone_killer();
        // The slave handle is no longer needed once the child owns it; dropping it
        // ensures EOF propagates correctly when the child exits.
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader()?;
        let mut writer = pair.master.take_writer()?;

        // ponytail: unbounded queue, but it only grows by what the user types
        // or pastes (pastes are capped at protocol::MAX_FRAME) while the
        // program isn't reading. Ends when `input` drops or the PTY closes.
        let (input, queued) = mpsc::channel::<Vec<u8>>();
        thread::spawn(move || {
            for data in queued {
                if writer.write_all(&data).and_then(|_| writer.flush()).is_err() {
                    break;
                }
            }
        });

        let reader_tx = tx.clone();
        thread::spawn(move || {
            let tx = reader_tx;
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Ok(n) => {
                        // Blocking send: applies back-pressure to the child when
                        // the UI can't keep up (see `PTY_QUEUE`).
                        if tx
                            .blocking_send(PtyEvent::Data {
                                id,
                                bytes: buf[..n].to_vec(),
                            })
                            .is_err()
                        {
                            return; // receiver gone: the session is shutting down
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = tx.blocking_send(PtyEvent::Exited { id });
        });

        // Watch the shell itself, not just the PTY. A job left running in the
        // background (`cmd & disown`) keeps the PTY open after `exit`, so EOF
        // alone would leave the pane waiting on it forever.
        let exited = Arc::new(AtomicBool::new(false));
        let done = exited.clone();
        thread::spawn(move || {
            let _ = child.wait();
            done.store(true, Ordering::SeqCst);
            let _ = tx.blocking_send(PtyEvent::Exited { id });
        });

        Ok(PtyProcess {
            input,
            master: pair.master,
            killer,
            pid,
            exited,
        })
    }

    /// Queue raw input bytes for the shell. Never blocks.
    pub fn write(&mut self, data: &[u8]) {
        let _ = self.input.send(data.to_vec());
    }

    /// Inform the child of a new pane size (triggers SIGWINCH).
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let _ = self.master.resize(PtySize {
            rows: rows.max(1),
            cols: cols.max(1),
            pixel_width: 0,
            pixel_height: 0,
        });
    }

    /// Terminate everything running in the pane. The waiter thread reaps the
    /// shell.
    ///
    /// Killing only the shell is not enough. Whatever it had running — an
    /// editor, a dev server, an ssh session, a background job — keeps the slave
    /// side of the PTY open, so the master never reaches EOF, the reader thread
    /// parks on a read that never returns, and the fd, the thread and the
    /// process all leak.
    ///
    /// Signalling the shell's process *group* isn't enough either: with job
    /// control on (which it is, because the shell owns a tty) every job bash
    /// starts gets a group of its own. What they do share is the **session**
    /// `portable-pty` created via `setsid`, so that is what we tear down.
    ///
    /// If the shell already left on its own (`exit`), its jobs only get the
    /// SIGHUP a closing terminal would send. A job that ignores it (nohup)
    /// asked to outlive the shell, so it is left alone.
    pub fn kill(&mut self) {
        let Some(pid) = self.pid else {
            let _ = self.killer.kill();
            return;
        };
        let sid = pid as libc::pid_t;

        // ponytail: a HUP-proof job that still holds the PTY keeps the reader
        // thread and its fd until the job ends. Bounded by that job's life.
        if self.exited.load(Ordering::SeqCst) {
            for member in session_members(sid) {
                // SAFETY: `kill` only interprets a pid and a signal number; a
                // pid that exited since the scan returns ESRCH.
                unsafe { libc::kill(member, libc::SIGHUP) };
            }
            return;
        }

        // Ask nicely first: a shell that gets SIGHUP saves its history and hangs
        // up its own jobs on the way out.
        signal_session(sid, libc::SIGHUP);

        // Give it a moment to leave under its own power, then insist.
        for _ in 0..10 {
            if self.exited.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        signal_session(sid, libc::SIGKILL);
    }
}

/// Send `sig` to every process in the terminal session led by `sid`.
///
/// Linux exposes session membership through `/proc/<pid>/stat`, which is the
/// only portable-in-practice way to reach jobs that moved into their own process
/// group. The session leader itself is signalled through its group so that a
/// job which never registered in `/proc` in time is still covered.
fn signal_session(sid: libc::pid_t, sig: libc::c_int) {
    // SAFETY: `killpg` only interprets a pgid and a signal number; an unknown
    // group returns ESRCH. Callers only get here while the shell is unreaped
    // (or was reaped a moment ago), and Linux won't reuse an id that still
    // names a live group or session, so it can't reach an unrelated process.
    unsafe { libc::killpg(sid, sig) };
    for pid in session_members(sid) {
        // SAFETY: `kill` only interprets a pid and a signal number; a pid that
        // exited since the scan returns ESRCH.
        unsafe { libc::kill(pid, sig) };
    }
}

/// Every process in the terminal session led by `sid`, except the leader.
fn session_members(sid: libc::pid_t) -> Vec<libc::pid_t> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return out;
    };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<libc::pid_t>() else {
            continue; // not a process directory
        };
        if pid == sid {
            continue; // the leader: signalled through its group, reaped separately
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue; // exited between readdir and here
        };
        // `stat` is "pid (comm) state ppid pgrp session ...". `comm` may contain
        // spaces and parentheses, so split after the *last* ')'.
        let Some((_, rest)) = stat.rsplit_once(')') else {
            continue;
        };
        if rest.split_whitespace().nth(3).and_then(|s| s.parse::<libc::pid_t>().ok()) == Some(sid) {
            out.push(pid);
        }
    }
    out
}

impl Drop for PtyProcess {
    /// Guarantee the shell is killed and reaped whenever a pane goes away —
    /// including when the whole `Manager` is dropped on server shutdown — so no
    /// PTY, file descriptor, reader thread, or child process is ever leaked.
    ///
    /// Order matters: the group dies first, which closes the last slave fd, so
    /// dropping `input`/`master` afterwards lets the reader and writer threads
    /// see EOF / an error and exit instead of blocking forever.
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// The server calls `write` on its only event loop. If the pane's program
    /// isn't reading (here: `sleep`), the kernel's input buffer fills and a
    /// blocking write would freeze every pane in the session — Ctrl+C included.
    #[test]
    fn write_never_blocks_the_caller() {
        let (tx, _rx) = tokio::sync::mpsc::channel(PTY_QUEUE);
        let mut p = PtyProcess::spawn(1, 80, 24, tx).unwrap();
        p.write(b"sleep 30\r");
        let start = Instant::now();
        p.write(&vec![b'a'; 1 << 20]);
        assert!(start.elapsed() < Duration::from_secs(2), "write blocked");

        let start = Instant::now();
        drop(p);
        assert!(start.elapsed() < Duration::from_secs(2), "drop blocked");
    }
    /// Wait for pane 1's `Exited`, skipping its output, for up to `limit`.
    fn wait_exited(rx: &mut tokio::sync::mpsc::Receiver<PtyEvent>, limit: Duration) -> bool {
        let end = Instant::now() + limit;
        while Instant::now() < end {
            match rx.try_recv() {
                Ok(PtyEvent::Exited { .. }) => return true,
                Ok(PtyEvent::Data { .. }) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        false
    }

    /// A background job that still holds the terminal (`job & disown`) kept
    /// the PTY open after `exit`, so the pane waited for it forever. The pane
    /// must close when the shell does. Jobs are hung up like a closing
    /// terminal would: one that ignores SIGHUP (that is what nohup is for)
    /// survives, one that doesn't is gone.
    #[test]
    fn pane_closes_when_the_shell_exits() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(PTY_QUEUE);
        let mut p = PtyProcess::spawn(1, 80, 24, tx).unwrap();
        let sid = p.pid.unwrap() as libc::pid_t;
        // `sh -c` keeps the job syntax the same in bash, zsh and fish.
        p.write(b"sh -c 'trap \"\" HUP; exec sleep 31' & disown\r");
        p.write(b"sh -c 'exec sleep 32' & disown\r");
        p.write(b"exit\r");
        let exited = wait_exited(&mut rx, Duration::from_secs(5));
        drop(p);
        std::thread::sleep(Duration::from_millis(200));
        let survivors: Vec<String> = session_members(sid)
            .into_iter()
            .filter_map(|pid| std::fs::read_to_string(format!("/proc/{pid}/cmdline")).ok())
            .collect();
        signal_session(sid, libc::SIGKILL); // clean up the test's jobs
        assert!(exited, "pane never saw the shell exit");
        assert!(survivors.iter().any(|c| c.contains("31")), "HUP-proof job was killed");
        assert!(!survivors.iter().any(|c| c.contains("32")), "job was not hung up");
    }
}
