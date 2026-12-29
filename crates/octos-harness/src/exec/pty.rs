//! Interactive PTY sessions (`exec_command(tty=true)` + `write_stdin`) backed by `portable-pty`.
//!
//! Preserves workspace cwd confinement, sandbox wrapper execution, env scrubbing,
//! bounded output buffers, and deterministic cleanup on turn end or session drop.

use std::{
    collections::HashMap,
    io::{Read, Write},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use eyre::{Result, bail, eyre};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::Notify;

use crate::sandbox::ScratchDirGuard;

const MAX_LIVE_PTYS: usize = 16;
const MAX_STORED_PTYS: usize = 32;
const OUTPUT_RING_CAP: usize = 1024 * 1024;
pub(crate) const DEFAULT_PTY_YIELD: Duration = Duration::from_millis(2_000);
pub(crate) const DEFAULT_WRITE_YIELD: Duration = Duration::from_millis(1_500);
pub(crate) const MAX_PTY_YIELD: Duration = Duration::from_secs(60);
const DEFAULT_MAX_OUTPUT_CHARS: usize = 32_000;
const MAX_OUTPUT_CHARS_CEILING: usize = 120_000;

struct PtyOutputBuffer {
    bytes: Vec<u8>,
    read_cursor: usize,
    dropped_unread: usize,
}

impl PtyOutputBuffer {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            read_cursor: 0,
            dropped_unread: 0,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        self.bytes.extend_from_slice(chunk);
        if self.bytes.len() > OUTPUT_RING_CAP {
            let excess = self.bytes.len() - OUTPUT_RING_CAP;
            self.bytes.drain(..excess);
            if self.read_cursor >= excess {
                self.read_cursor -= excess;
            } else {
                self.dropped_unread = self
                    .dropped_unread
                    .saturating_add(excess - self.read_cursor);
                self.read_cursor = 0;
            }
        }
    }

    fn drain_delta(&mut self, max_chars: usize) -> String {
        let mut out = String::new();
        if self.dropped_unread > 0 {
            out.push_str(&format!(
                "[... {} older unread PTY bytes dropped from 1 MiB ring buffer ...]\n",
                self.dropped_unread
            ));
            self.dropped_unread = 0;
        }
        if self.read_cursor < self.bytes.len() {
            let unread = &self.bytes[self.read_cursor..];
            out.push_str(&String::from_utf8_lossy(unread));
            self.read_cursor = self.bytes.len();
            // Compact consumed prefix once it grows large to avoid holding stale memory.
            if self.read_cursor > 65_536 {
                self.bytes.clear();
                self.read_cursor = 0;
            }
        }
        let mut iter = out.char_indices();
        if let Some((byte_idx, _)) = iter.nth(max_chars) {
            format!(
                "{}\n[... PTY output truncated at {max_chars} chars ...]",
                &out[..byte_idx]
            )
        } else {
            out
        }
    }
}

struct PtySession {
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    killer: Mutex<Option<Box<dyn ChildKiller + Send + Sync>>>,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    output: Arc<Mutex<PtyOutputBuffer>>,
    notify: Arc<Notify>,
    exit_status: Arc<Mutex<Option<(String, Instant)>>>,
    explicit_background: bool,
    scratch_guard: Arc<Mutex<Option<ScratchDirGuard>>>,
}

impl PtySession {
    fn is_exited(&self) -> Option<String> {
        self.exit_status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|(s, _)| s.clone())
    }

    fn terminate(&self) {
        if let Some(mut killer) = self.killer.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = killer.kill();
        }
        self.writer.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.master.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.scratch_guard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        self.notify.notify_waiters();
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[derive(Default)]
pub(crate) struct PtyRegistry {
    next_id: AtomicU64,
    sessions: Mutex<HashMap<u64, Arc<PtySession>>>,
}

impl PtyRegistry {
    fn reap_finished_locked(sessions: &mut HashMap<u64, Arc<PtySession>>) {
        let now = Instant::now();
        sessions.retain(|_, s| {
            let guard = s.exit_status.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_ref() {
                Some((_, at)) => now.saturating_duration_since(*at) < Duration::from_secs(300),
                None => true,
            }
        });
        if sessions.len() >= MAX_STORED_PTYS {
            let mut exited: Vec<(u64, Instant)> = sessions
                .iter()
                .filter_map(|(&id, s)| {
                    let guard = s.exit_status.lock().unwrap_or_else(|e| e.into_inner());
                    guard.as_ref().map(|(_, at)| (id, *at))
                })
                .collect();
            exited.sort_by_key(|&(_, at)| at);
            let remove_count = sessions.len().saturating_sub(MAX_STORED_PTYS - 1);
            for (id, _) in exited.into_iter().take(remove_count) {
                sessions.remove(&id);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn spawn_pty(
        &self,
        script: &str,
        root: &Path,
        cwd: &Path,
        sandbox: bool,
        unrestricted_host: bool,
        cols: u16,
        rows: u16,
        yield_wait: Duration,
        background: bool,
    ) -> Result<(String, bool)> {
        {
            let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            Self::reap_finished_locked(&mut map);
            let live = map.values().filter(|s| s.is_exited().is_none()).count();
            if live >= MAX_LIVE_PTYS {
                bail!(
                    "too many running PTY sessions ({live}/{MAX_LIVE_PTYS}); close an existing session_id with write_stdin(close=true) first"
                );
            }
        }

        let (command, scratch_guard) = crate::sandbox::build_command_with_policy(
            script,
            root,
            cwd,
            sandbox,
            unrestricted_host,
        )?;
        let cb = tokio_cmd_to_pty_builder(&command);

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: rows.clamp(8, 200),
                cols: cols.clamp(20, 400),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| eyre!("failed to allocate PTY: {e}"))?;

        let mut child = pair
            .slave
            .spawn_command(cb)
            .map_err(|e| eyre!("failed to spawn command in PTY: {e}"))?;
        // Drop slave immediately in parent so EOF propagates cleanly when child exits.
        drop(pair.slave);

        let killer = child.clone_killer();
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| eyre!("failed to clone PTY reader: {e}"))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| eyre!("failed to take PTY writer: {e}"))?;

        let output = Arc::new(Mutex::new(PtyOutputBuffer::new()));
        let notify = Arc::new(Notify::new());
        let exit_status: Arc<Mutex<Option<(String, Instant)>>> = Arc::new(Mutex::new(None));
        let scratch_slot = Arc::new(Mutex::new(scratch_guard));

        let reader_out = output.clone();
        let reader_notify = notify.clone();
        std::thread::Builder::new()
            .name("octos-pty-read".into())
            .spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => {
                            reader_notify.notify_waiters();
                            break;
                        }
                        Ok(n) => {
                            reader_out
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(&buf[..n]);
                            reader_notify.notify_waiters();
                        }
                        Err(_) => {
                            reader_notify.notify_waiters();
                            break;
                        }
                    }
                }
            })
            .map_err(|e| eyre!("failed to start PTY reader thread: {e}"))?;

        let wait_status = exit_status.clone();
        let wait_notify = notify.clone();
        let wait_scratch = scratch_slot.clone();
        std::thread::Builder::new()
            .name("octos-pty-wait".into())
            .spawn(move || {
                let status_str = match child.wait() {
                    Ok(st) => format!("{}", st.exit_code()),
                    Err(e) => format!("wait error: {e}"),
                };
                *wait_status.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some((status_str, Instant::now()));
                // Drop sandbox scratch directory once child has exited.
                let _ = wait_scratch
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                wait_notify.notify_waiters();
            })
            .map_err(|e| eyre!("failed to start PTY waiter thread: {e}"))?;

        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let session = Arc::new(PtySession {
            writer: Mutex::new(Some(writer)),
            killer: Mutex::new(Some(killer)),
            master: Mutex::new(Some(pair.master)),
            output,
            notify,
            exit_status,
            explicit_background: background,
            scratch_guard: scratch_slot,
        });
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, session.clone());

        let wait = if background {
            Duration::from_millis(200)
        } else {
            yield_wait.min(MAX_PTY_YIELD)
        };
        wait_for_pty_window(&session, wait).await;
        Ok(format_pty_state(id, &session, DEFAULT_MAX_OUTPUT_CHARS))
    }

    pub(crate) async fn write_stdin(
        &self,
        session_id: u64,
        chars: Option<&str>,
        yield_wait: Duration,
        max_output_chars: Option<usize>,
        close: bool,
    ) -> Result<(String, bool)> {
        let session = {
            let map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            map.get(&session_id)
                .cloned()
                .ok_or_else(|| eyre!("unknown or closed PTY session_id {session_id}"))?
        };
        let max_chars = max_output_chars
            .map(|n| n.clamp(256, MAX_OUTPUT_CHARS_CEILING))
            .unwrap_or(DEFAULT_MAX_OUTPUT_CHARS);

        if let Some(data) = chars
            && !data.is_empty()
        {
            if let Some(status) = session.is_exited() {
                let tail = session
                    .output
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .drain_delta(max_chars);
                return Ok((
                    format!(
                        "PTY session {session_id} already exited (code {status}); cannot write stdin.\n{tail}"
                    ),
                    true,
                ));
            }
            let mut guard = session.writer.lock().unwrap_or_else(|e| e.into_inner());
            let Some(writer) = guard.as_mut() else {
                bail!("PTY session {session_id} stdin is closed");
            };
            writer
                .write_all(data.as_bytes())
                .and_then(|_| writer.flush())
                .map_err(|e| eyre!("failed writing to PTY session {session_id}: {e}"))?;
        }

        if close {
            session.terminate();
            wait_for_pty_window(&session, Duration::from_millis(500)).await;
            let tail = session
                .output
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .drain_delta(max_chars);
            self.sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&session_id);
            let body = if tail.is_empty() {
                format!("PTY session {session_id} closed.")
            } else {
                format!("PTY session {session_id} closed.\n{tail}")
            };
            return Ok((body, false));
        }

        wait_for_pty_window(&session, yield_wait.min(MAX_PTY_YIELD)).await;
        let (text, is_err) = format_pty_state(session_id, &session, max_chars);
        if session.is_exited().is_some() {
            self.sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&session_id);
        }
        Ok((text, is_err))
    }

    pub(crate) fn stop_foreground(&self) {
        let fg: Vec<Arc<PtySession>> = {
            let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let ids: Vec<u64> = map
                .iter()
                .filter(|(_, s)| !s.explicit_background)
                .map(|(&id, _)| id)
                .collect();
            ids.into_iter().filter_map(|id| map.remove(&id)).collect()
        };
        for s in fg {
            s.terminate();
        }
    }

    pub(crate) fn stop_all(&self) {
        let all: Vec<Arc<PtySession>> = {
            let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, s)| s).collect()
        };
        for s in all {
            s.terminate();
        }
    }
}

fn tokio_cmd_to_pty_builder(command: &tokio::process::Command) -> CommandBuilder {
    let std_cmd = command.as_std();
    let mut cb = CommandBuilder::new(std_cmd.get_program());
    for arg in std_cmd.get_args() {
        cb.arg(arg);
    }
    if let Some(dir) = std_cmd.get_current_dir() {
        cb.cwd(dir);
    }
    if std_cmd.get_program() == std::ffi::OsStr::new("bwrap") {
        cb.env_clear();
    }
    for (k, v) in std_cmd.get_envs() {
        match v {
            Some(val) => cb.env(k, val),
            None => cb.env_remove(k),
        }
    }
    cb.env("TERM", "xterm-256color");
    cb
}

async fn wait_for_pty_window(session: &PtySession, wait: Duration) {
    if wait.is_zero() || session.is_exited().is_some() {
        // Give the reader thread a tiny moment to drain any final bytes after exit.
        if session.is_exited().is_some() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        return;
    }
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        if session.is_exited().is_some() {
            tokio::time::sleep(Duration::from_millis(25)).await;
            return;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return;
        }
        let notified = session.notify.notified();
        let _ = tokio::time::timeout(deadline - now, notified).await;
    }
}

fn format_pty_state(id: u64, session: &PtySession, max_chars: usize) -> (String, bool) {
    let delta = session
        .output
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain_delta(max_chars);
    if let Some(status) = session.is_exited() {
        let is_err = status != "0";
        let header = format!("PTY session {id} exited (code {status}).");
        let text = if delta.is_empty() {
            header
        } else {
            format!("{header}\n{delta}")
        };
        (text, is_err)
    } else {
        let header = format!(
            "PTY session {id} is running (use `write_stdin` with `session_id`: {id} to send input or `close`: true to terminate)."
        );
        let text = if delta.is_empty() {
            header
        } else {
            format!("{header}\n{delta}")
        };
        (text, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn interactive_pty_roundtrip_and_exit_work_unsandboxed_and_sandboxed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for sandbox in [false, true] {
            let registry = PtyRegistry::default();
            if sandbox
                && crate::sandbox::active_mode(true) == crate::sandbox::SandboxMode::Unavailable
            {
                let err = registry
                    .spawn_pty(
                        "sh",
                        &root,
                        &root,
                        true,
                        false,
                        80,
                        24,
                        Duration::from_millis(400),
                        false,
                    )
                    .await
                    .expect_err("strict sandbox must fail closed when no backend is available");
                assert!(err.to_string().contains("OCTOS_SANDBOX_STRICT=0"), "{err}");
                continue;
            }
            let (out, is_err) = registry
                .spawn_pty(
                    "sh",
                    &root,
                    &root,
                    sandbox,
                    false,
                    80,
                    24,
                    Duration::from_millis(400),
                    false,
                )
                .await
                .unwrap();
            assert!(!is_err, "sandbox={sandbox} spawn failed: {out}");
            assert!(
                out.contains("PTY session 1 is running"),
                "sandbox={sandbox} unexpected spawn output: {out}"
            );

            let (reply, err2) = registry
                .write_stdin(
                    1,
                    Some("echo OCTOS_PTY_OK_$((21+21))\n"),
                    Duration::from_millis(600),
                    None,
                    false,
                )
                .await
                .unwrap();
            assert!(!err2, "sandbox={sandbox} write_stdin failed: {reply}");
            assert!(
                reply.contains("OCTOS_PTY_OK_42"),
                "sandbox={sandbox} expected echoed math result, got: {reply}"
            );

            let (done, err3) = registry
                .write_stdin(
                    1,
                    Some("exit 0\n"),
                    Duration::from_millis(1000),
                    None,
                    false,
                )
                .await
                .unwrap();
            assert!(!err3, "sandbox={sandbox} exit failed: {done}");
            assert!(
                done.contains("exited (code 0)"),
                "sandbox={sandbox} expected clean exit 0, got: {done}"
            );
            registry.stop_all();
        }
    }

    #[tokio::test]
    async fn stop_foreground_terminates_running_pty_and_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let registry = PtyRegistry::default();
        let (out, is_err) = registry
            .spawn_pty(
                "cat",
                &root,
                &root,
                false,
                false,
                80,
                24,
                Duration::from_millis(200),
                false,
            )
            .await
            .unwrap();
        assert!(!is_err);
        assert!(out.contains("PTY session 1 is running"));

        registry.stop_foreground();
        let err = registry
            .write_stdin(1, Some("hi\n"), Duration::from_millis(200), None, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown or closed PTY session_id"));
    }
}
