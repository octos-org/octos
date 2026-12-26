use std::{
    collections::{HashMap, VecDeque},
    path::Path,
    process::Stdio,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use eyre::{Result, bail, eyre};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::watch,
};
use tokio_util::sync::CancellationToken;

const OUTPUT_BYTES: usize = 24_000;
const TERMINAL_REPLAY: Duration = Duration::from_secs(2);
const MAX_JOBS: usize = 64;
const MAX_LIVE_JOBS: usize = 16;
const COMPLETED_JOB_TTL: Duration = Duration::from_secs(600);
pub(crate) const DEFAULT_WAIT: Duration = Duration::from_secs(60);
pub(crate) const MAX_WAIT: Duration = Duration::from_secs(600);
pub(crate) const DEFAULT_DEADLINE: Duration = Duration::from_secs(1800);
pub(crate) const MAX_DEADLINE: Duration = Duration::from_secs(3600);

pub(crate) struct Commands {
    next_id: AtomicU64,
    jobs: Mutex<HashMap<u64, Arc<Job>>>,
}

impl Default for Commands {
    fn default() -> Self {
        // Start the shared workers before a child can consume the PID budget.
        // A failed start is retried (and reported) on the next filesystem tool.
        let _ = crate::fs_pool::global();
        Self {
            next_id: AtomicU64::new(0),
            jobs: Mutex::default(),
        }
    }
}

#[derive(Clone)]
struct FinishedJob {
    status: String,
    finished_at: Instant,
}

struct Job {
    child_id: Option<u32>,
    /// True only when explicitly started with `background=true`; auto-yielded
    /// foreground commands stay `false` so turn completion and cancellation reap them.
    explicit_background: bool,
    collected: OnceLock<Instant>,
    reaped: Arc<AtomicBool>,
    done: watch::Receiver<Option<FinishedJob>>,
    output: Arc<Mutex<Buffer>>,
    cancel: CancellationToken,
}

#[derive(Default)]
struct Buffer {
    bytes: VecDeque<u8>,
    end: u64,
    cursor: u64,
    eof_tail: Vec<u8>,
}

impl Buffer {
    fn append(&mut self, bytes: &[u8]) {
        self.end += bytes.len() as u64;
        self.bytes.extend(bytes);
        let discard = self.bytes.len().saturating_sub(OUTPUT_BYTES);
        if discard > 0 {
            self.bytes.drain(..discard);
            while self.bytes.front().is_some_and(|b| b & 0xc0 == 0x80) {
                self.bytes.pop_front();
            }
        }
    }

    fn finish(&mut self) {
        let tail = std::mem::take(&mut self.eof_tail);
        self.append(&tail);
    }

    // Overlapping polls take their cursor before waiting. Keep the bounded tail
    // intact so a faster poll cannot consume a slower poll's view of the stream.
    fn snapshot(&mut self, start: u64) -> String {
        let oldest = self.end - self.bytes.len() as u64;
        let skip = start.saturating_sub(oldest) as usize;
        let prefix = if start < oldest {
            "[output truncated]\n"
        } else {
            ""
        };
        let text = String::from_utf8_lossy(&self.bytes.make_contiguous()[skip..]);
        format!("{prefix}{text}")
    }
}

impl Commands {
    pub(crate) fn stop_all(&self) {
        let jobs: Vec<_> = {
            let mut map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, job)| job).collect()
        };
        for job in jobs {
            if should_stop_group(&job) {
                stop_group(job.child_id);
            }
            job.cancel.cancel();
        }
    }

    pub(crate) async fn stop_all_and_wait(&self) {
        let jobs: Vec<_> = {
            let mut map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, job)| job).collect()
        };
        wait_jobs_stopped(jobs).await;
    }

    pub(crate) async fn stop_foreground_and_wait(&self) {
        let jobs: Vec<_> = {
            let mut map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            let fg_ids: Vec<u64> = map
                .iter()
                .filter(|(_, job)| !job.explicit_background)
                .map(|(&id, _)| id)
                .collect();
            fg_ids
                .into_iter()
                .filter_map(|id| map.remove(&id))
                .collect()
        };
        wait_jobs_stopped(jobs).await;
    }

    fn reap_completed(
        jobs: &mut HashMap<u64, Arc<Job>>,
        now: Instant,
        ttl: Duration,
        max_jobs: usize,
        protect_id: Option<u64>,
    ) {
        // Proactively reclaim unpolled completed jobs past TTL on every operation.
        jobs.retain(|&id, job| {
            if let Some(&at) = job.collected.get() {
                return now.saturating_duration_since(at) < TERMINAL_REPLAY;
            }
            if Some(id) == protect_id {
                return true;
            }
            match job.done.borrow().as_ref() {
                Some(done) => now.saturating_duration_since(done.finished_at) < ttl,
                None => true,
            }
        });

        // If still at capacity, evict the oldest completed jobs first rather than wiping all.
        if jobs.len() >= max_jobs {
            let mut completed: Vec<_> = jobs
                .iter()
                .filter(|&(&id, _)| Some(id) != protect_id)
                .filter_map(|(&id, job)| {
                    let done_at = job.done.borrow().as_ref()?.finished_at;
                    let collected = job.collected.get();
                    Some((id, (collected.is_none(), done_at)))
                })
                .collect();
            completed.sort_by_key(|&(_, priority)| priority);
            let to_remove = jobs.len().saturating_sub(max_jobs.saturating_sub(1));
            for (id, _) in completed.into_iter().take(to_remove) {
                jobs.remove(&id);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn exec(
        &self,
        script: &str,
        root: &Path,
        cwd: &Path,
        sandbox: bool,
        wait: Duration,
        deadline: Duration,
        background: bool,
    ) -> Result<(String, bool)> {
        {
            let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            Self::reap_completed(&mut jobs, Instant::now(), COMPLETED_JOB_TTL, MAX_JOBS, None);
            let live_count = jobs
                .values()
                .filter(|job| job.done.borrow().is_none())
                .count();
            if live_count >= MAX_LIVE_JOBS {
                bail!(
                    "too many running background commands ({live_count}/{MAX_LIVE_JOBS}); poll or cancel an existing job_id first"
                );
            }
            if jobs.len() >= MAX_JOBS {
                bail!("too many background commands");
            }
        }
        let deadline = deadline.clamp(Duration::from_millis(1), MAX_DEADLINE);
        let (mut command, scratch_guard) =
            crate::sandbox::build_command_with_guard(script, root, cwd, sandbox)?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command.spawn()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| eyre!("missing stdout pipe"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| eyre!("missing stderr pipe"))?;
        let child_id = child.id();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (report, done) = watch::channel(None);
        let output = Arc::new(Mutex::new(Buffer::default()));
        let cancel = CancellationToken::new();
        let reaped = Arc::new(AtomicBool::new(false));
        let job = Arc::new(Job {
            child_id,
            explicit_background: background,
            collected: OnceLock::new(),
            reaped: reaped.clone(),
            done,
            output: output.clone(),
            cancel: cancel.clone(),
        });
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, job);
        tokio::spawn(async move {
            let _scratch_guard = scratch_guard;
            let mut out = tokio::spawn(capture(stdout, output.clone()));
            let mut err = tokio::spawn(capture(stderr, output.clone()));
            let (status, reaped_now) = tokio::select! {
                result = child.wait() => {
                    reaped.store(true, Ordering::Release);
                    (
                        result
                            .map(|s| s.code().map_or_else(|| s.to_string(), |code| code.to_string()))
                            .unwrap_or_else(|error| error.to_string()),
                        true,
                    )
                }
                _ = cancel.cancelled() => ("cancelled".into(), false),
                _ = tokio::time::sleep(deadline) => ("time limit exceeded".into(), false),
            };
            if !reaped_now {
                stop_group(child_id);
                let _ = child.start_kill();
                let _ = child.wait().await;
                reaped.store(true, Ordering::Release);
            }
            if tokio::time::timeout(Duration::from_secs(2), async {
                let _ = (&mut out).await;
                let _ = (&mut err).await;
            })
            .await
            .is_err()
            {
                out.abort();
                err.abort();
            }
            // Publish incomplete EOF tails and terminal status together.
            let mut buffer = output.lock().unwrap_or_else(|e| e.into_inner());
            buffer.finish();
            report.send_replace(Some(FinishedJob {
                status,
                finished_at: Instant::now(),
            }));
        });
        self.observe(id, if background { Duration::ZERO } else { wait }, true)
            .await
    }

    pub(crate) async fn stop_job(&self, id: u64) -> Result<(String, bool)> {
        let job = {
            let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            Self::reap_completed(
                &mut jobs,
                Instant::now(),
                COMPLETED_JOB_TTL,
                MAX_JOBS,
                Some(id),
            );
            jobs.remove(&id)
                .ok_or_else(|| eyre!("unknown or collected job {id}"))?
        };
        let already_done = job.done.borrow().as_ref().map(|d| d.status.clone());
        let was_already_done = already_done.is_some();
        let status = match already_done {
            Some(status) => status,
            None => {
                if should_stop_group(&job) {
                    stop_group(job.child_id);
                }
                job.cancel.cancel();
                let mut done = job.done.clone();
                if done.borrow().is_none() {
                    let _ = tokio::time::timeout(Duration::from_secs(2), done.changed()).await;
                }
                done.borrow()
                    .as_ref()
                    .map(|d| d.status.clone())
                    .unwrap_or_else(|| "cancelled".into())
            }
        };
        let mut buffer = job.output.lock().unwrap_or_else(|e| e.into_inner());
        let start = buffer.cursor;
        let text = buffer.snapshot(start);
        if was_already_done {
            Ok((
                format!("Job {id} already finished (Exit: {status}).\n{text}"),
                status != "0",
            ))
        } else {
            Ok((
                format!("Stopped job {id} (status: {status}).\n{text}"),
                false,
            ))
        }
    }

    pub(crate) async fn poll(&self, id: u64, wait: Duration) -> Result<(String, bool)> {
        self.observe(id, wait, false).await
    }

    async fn observe(&self, id: u64, wait: Duration, initial: bool) -> Result<(String, bool)> {
        let (job, start) = {
            let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            Self::reap_completed(
                &mut jobs,
                Instant::now(),
                COMPLETED_JOB_TTL,
                MAX_JOBS,
                Some(id),
            );
            let job = jobs
                .get(&id)
                .cloned()
                .ok_or_else(|| eyre!("unknown or collected job {id}"))?;
            let start = job.output.lock().unwrap_or_else(|e| e.into_inner()).cursor;
            (job, start)
        };
        let mut done = job.done.clone();
        if done.borrow().is_none() {
            if !wait.is_zero() {
                let _ = tokio::time::timeout(wait, done.changed()).await;
            } else if !initial {
                // Admit sibling zero-wait polls from the same parallel tool batch.
                tokio::task::yield_now().await;
            }
        }
        let (status, text) = {
            let mut buffer = job.output.lock().unwrap_or_else(|e| e.into_inner());
            let status = done.borrow().as_ref().map(|d| d.status.clone());
            if status.is_some() {
                // Leave the final cursor available briefly for late siblings.
                job.collected.get_or_init(Instant::now);
            } else {
                buffer.cursor = buffer.end;
            }
            (status, buffer.snapshot(start))
        };
        match status {
            Some(status) => {
                if initial {
                    self.jobs
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                }
                Ok((format!("Exit: {status}\n{text}"), status != "0"))
            }
            None => {
                let scope_note = if job.explicit_background {
                    format!(
                        "Running in background. job_id={id}. Poll exec_command with job_id={id} or stop with job_id={id}, cancel=true."
                    )
                } else {
                    format!(
                        "Command still running (turn-scoped; stops when this turn ends). job_id={id}. Poll exec_command with job_id={id} or stop with job_id={id}, cancel=true."
                    )
                };
                Ok((format!("{scope_note}\n{text}"), false))
            }
        }
    }
}

impl Drop for Commands {
    fn drop(&mut self) {
        self.stop_all();
    }
}

fn should_stop_group(job: &Job) -> bool {
    job.done.borrow().is_none() && !job.reaped.load(Ordering::Acquire)
}

async fn wait_jobs_stopped(jobs: Vec<Arc<Job>>) {
    for job in &jobs {
        if should_stop_group(job) {
            stop_group(job.child_id);
        }
        job.cancel.cancel();
    }
    for job in jobs {
        let mut done = job.done.clone();
        if done.borrow().is_none() {
            let _ = tokio::time::timeout(Duration::from_secs(2), done.changed()).await;
        }
    }
}

fn stop_group(id: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = id.and_then(|id| rustix::process::Pid::from_raw(id as i32)) {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    #[cfg(windows)]
    if let Some(pid) = id {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
}

async fn capture(mut reader: impl AsyncRead + Unpin, output: Arc<Mutex<Buffer>>) {
    // Each pipe owns its incomplete scalar. Bytes from the other pipe must
    // never land between a UTF-8 lead byte and its continuation bytes.
    let mut chunk = [0; 4096];
    let mut pending = 0;
    while let Ok(n) = reader.read(&mut chunk[pending..]).await {
        if n == 0 {
            break;
        }
        let len = pending + n;
        let ready = (0..len)
            .rev()
            .take(3)
            .find(|&i| chunk[i] & 0xc0 != 0x80)
            .filter(|&i| {
                std::str::from_utf8(&chunk[i..len]).is_err_and(|e| e.error_len().is_none())
            })
            .unwrap_or(len);
        output
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .append(&chunk[..ready]);
        chunk.copy_within(ready..len, 0);
        pending = len - ready;
    }
    output
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .eof_tail
        .extend_from_slice(&chunk[..pending]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn overlapping_polls_share_output_and_replay_only_the_last_chunk() {
        let commands = Commands::default();
        let (tx, done) = watch::channel(None);
        let output = Arc::new(Mutex::new(Buffer::default()));
        commands.jobs.lock().unwrap().insert(
            1,
            Arc::new(Job {
                child_id: None,
                explicit_background: true,
                collected: OnceLock::new(),
                reaped: Arc::new(AtomicBool::new(true)),
                done,
                output: output.clone(),
                cancel: CancellationToken::new(),
            }),
        );
        output.lock().unwrap().append(b"first");
        let (a, b) = tokio::join!(
            commands.poll(1, Duration::ZERO),
            commands.poll(1, Duration::ZERO)
        );
        let a = a.unwrap();
        assert_eq!(a, b.unwrap());
        assert!(a.0.ends_with("first"));
        assert!(
            !commands
                .poll(1, Duration::ZERO)
                .await
                .unwrap()
                .0
                .contains("first")
        );

        let mut a = Box::pin(commands.poll(1, DEFAULT_WAIT));
        let mut b = Box::pin(commands.poll(1, DEFAULT_WAIT));
        assert!(futures::poll!(&mut a).is_pending());
        assert!(futures::poll!(&mut b).is_pending());
        output.lock().unwrap().append(b"last");
        tx.send_replace(Some(FinishedJob {
            status: "7".into(),
            finished_at: Instant::now(),
        }));
        let expected = ("Exit: 7\nlast".to_owned(), true);
        assert_eq!(a.await.unwrap(), expected);
        assert_eq!(b.await.unwrap(), expected);
        assert_eq!(commands.poll(1, Duration::ZERO).await.unwrap(), expected);
        let mut jobs = commands.jobs.lock().unwrap();
        Commands::reap_completed(
            &mut jobs,
            Instant::now() + TERMINAL_REPLAY,
            COMPLETED_JOB_TTL,
            MAX_JOBS,
            Some(1),
        );
        assert!(jobs.is_empty());
    }

    #[tokio::test]
    async fn capture_carries_utf8_per_pipe_and_flushes_incomplete_bytes_at_eof() {
        use tokio::io::AsyncWriteExt;
        let output = Arc::new(Mutex::new(Buffer::default()));
        let (mut tx, rx) = tokio::io::duplex(16);
        let mut out = Box::pin(capture(rx, output.clone()));
        tx.write_all(b"A\xf0\x9f").await.unwrap();
        assert!(futures::poll!(&mut out).is_pending());
        assert_eq!(output.lock().unwrap().snapshot(0), "A");
        capture("中".as_bytes(), output.clone()).await;
        tx.write_all(b"\x90\x99\xe2").await.unwrap();
        assert!(futures::poll!(&mut out).is_pending());
        assert_eq!(output.lock().unwrap().snapshot(1), "中🐙");
        drop(tx);
        out.await;
        assert_eq!(output.lock().unwrap().snapshot(1), "中🐙");
        output.lock().unwrap().finish();
        assert_eq!(output.lock().unwrap().snapshot(1), "中🐙\u{fffd}");
    }

    #[test]
    fn truncated_tail_starts_at_a_scalar_boundary() {
        let mut buffer = Buffer::default();
        buffer.append("🐙".as_bytes());
        buffer.append(&vec![b'a'; OUTPUT_BYTES - 3]);
        assert_eq!(
            buffer.snapshot(0),
            format!("[output truncated]\n{}", "a".repeat(OUTPUT_BYTES - 3))
        );
        assert_eq!(buffer.snapshot(4), "a".repeat(OUTPUT_BYTES - 3));
    }

    #[tokio::test]
    async fn sequential_commands_past_64_do_not_evict_unpolled_completed_job() {
        let dir = tempfile::tempdir().unwrap();
        let commands = Commands::default();

        // Spawn 1 background job and wait for it to finish WITHOUT polling it.
        let (started, is_err) = commands
            .exec(
                "echo bg-still-here",
                dir.path(),
                dir.path(),
                false,
                Duration::from_secs(5),
                DEFAULT_DEADLINE,
                true,
            )
            .await
            .unwrap();
        assert!(!is_err);
        assert!(started.contains("job_id=1"), "{started}");

        // Wait until background job #1 has completed while still unpolled in the map.
        let mut bg_done = commands.jobs.lock().unwrap().get(&1).unwrap().done.clone();
        if bg_done.borrow().is_none() {
            tokio::time::timeout(Duration::from_secs(5), bg_done.changed())
                .await
                .unwrap()
                .unwrap();
        }
        assert!(bg_done.borrow().is_some());

        // Run 70 sequential commands (pushing next_id well past 64 while jobs.len() stays <= 2).
        for _ in 0..70 {
            let (out, err) = commands
                .exec(
                    "true",
                    dir.path(),
                    dir.path(),
                    false,
                    Duration::from_secs(5),
                    DEFAULT_DEADLINE,
                    false,
                )
                .await
                .unwrap();
            assert!(!err, "{out}");
        }

        // Unpolled completed job #1 must STILL be present and collectible.
        let (collected, err) = commands.poll(1, Duration::from_secs(5)).await.unwrap();
        assert!(!err, "{collected}");
        assert!(collected.contains("Exit: 0"), "{collected}");
        assert!(collected.contains("bg-still-here"), "{collected}");
    }

    #[test]
    fn should_stop_group_skips_completed_and_reaped_jobs() {
        let (tx, rx) = watch::channel(None);
        let reaped = Arc::new(AtomicBool::new(false));
        let job = Job {
            child_id: Some(999_999),
            explicit_background: true,
            collected: OnceLock::new(),
            reaped: reaped.clone(),
            done: rx,
            output: Arc::new(Mutex::new(Buffer::default())),
            cancel: CancellationToken::new(),
        };
        // Live, unreaped job: eligible to signal.
        assert!(should_stop_group(&job));

        // Reaped (even before done watch is updated): must NOT signal PID.
        reaped.store(true, Ordering::Release);
        assert!(!should_stop_group(&job));

        // Done (even if reaped wasn't flipped): must NOT signal PID.
        reaped.store(false, Ordering::Release);
        tx.send_replace(Some(FinishedJob {
            status: "0".into(),
            finished_at: Instant::now(),
        }));
        assert!(!should_stop_group(&job));
    }

    #[test]
    fn reap_completed_expires_by_ttl_and_evicts_oldest_first_at_capacity() {
        let base = Instant::now();
        let make_job = |finished_at: Option<Instant>| {
            let (_tx, rx) = watch::channel(finished_at.map(|t| FinishedJob {
                status: "0".into(),
                finished_at: t,
            }));
            Arc::new(Job {
                child_id: None,
                explicit_background: true,
                collected: OnceLock::new(),
                reaped: Arc::new(AtomicBool::new(finished_at.is_some())),
                done: rx,
                output: Arc::new(Mutex::new(Buffer::default())),
                cancel: CancellationToken::new(),
            })
        };

        let mut jobs = HashMap::new();
        jobs.insert(1, make_job(Some(base)));
        jobs.insert(2, make_job(Some(base + Duration::from_secs(300))));
        jobs.insert(3, make_job(Some(base + Duration::from_secs(550))));
        jobs.insert(4, make_job(None)); // still running

        // At t = base + 600s with TTL = 600s: job #1 expires proactively even well below capacity.
        Commands::reap_completed(
            &mut jobs,
            base + Duration::from_secs(600),
            Duration::from_secs(600),
            64,
            None,
        );
        assert!(!jobs.contains_key(&1));
        assert!(jobs.contains_key(&2));
        assert!(jobs.contains_key(&3));
        assert!(jobs.contains_key(&4));

        // At capacity (max_jobs = 3, currently 3 jobs): evicts oldest completed (#2), keeps newer (#3) and live (#4).
        Commands::reap_completed(
            &mut jobs,
            base + Duration::from_secs(600),
            Duration::from_secs(600),
            3,
            None,
        );
        assert!(!jobs.contains_key(&2));
        assert!(jobs.contains_key(&3));
        assert!(jobs.contains_key(&4));
    }

    #[tokio::test]
    async fn stop_all_and_wait_stops_live_background_job_and_skips_completed_job() {
        let dir = tempfile::tempdir().unwrap();
        let commands = Commands::default();

        // Start a completed background job and a live background job.
        commands
            .exec(
                "true",
                dir.path(),
                dir.path(),
                false,
                Duration::from_secs(5),
                DEFAULT_DEADLINE,
                true,
            )
            .await
            .unwrap();
        let mut done1 = commands.jobs.lock().unwrap().get(&1).unwrap().done.clone();
        if done1.borrow().is_none() {
            tokio::time::timeout(Duration::from_secs(5), done1.changed())
                .await
                .unwrap()
                .unwrap();
        }
        assert!(
            !should_stop_group(commands.jobs.lock().unwrap().get(&1).unwrap()),
            "completed job must never be eligible for killpg"
        );

        commands
            .exec(
                "sleep 30",
                dir.path(),
                dir.path(),
                false,
                Duration::from_secs(5),
                DEFAULT_DEADLINE,
                true,
            )
            .await
            .unwrap();
        assert!(should_stop_group(
            commands.jobs.lock().unwrap().get(&2).unwrap()
        ));

        commands.stop_all_and_wait().await;
        assert!(commands.jobs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn capacity_evicts_completed_jobs_and_caps_live_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let commands = Commands::default();

        // Fill table with 64 completed jobs; admitting a 65th evicts them and succeeds.
        {
            let mut map = commands.jobs.lock().unwrap();
            for id in 1..=64 {
                let (_tx, rx) = watch::channel(Some(FinishedJob {
                    status: "0".into(),
                    finished_at: Instant::now(),
                }));
                map.insert(
                    id,
                    Arc::new(Job {
                        child_id: None,
                        explicit_background: true,
                        collected: OnceLock::new(),
                        reaped: Arc::new(AtomicBool::new(true)),
                        done: rx,
                        output: Arc::new(Mutex::new(Buffer::default())),
                        cancel: CancellationToken::new(),
                    }),
                );
            }
        }
        commands.next_id.store(64, Ordering::Relaxed);
        let (out, err) = commands
            .exec(
                "echo ok",
                dir.path(),
                dir.path(),
                false,
                Duration::from_secs(5),
                DEFAULT_DEADLINE,
                false,
            )
            .await
            .unwrap();
        assert!(!err, "{out}");
        assert!(out.contains("ok"), "{out}");

        // Fill table with MAX_LIVE_JOBS live jobs; admitting another fails with a clear limit error.
        {
            let mut map = commands.jobs.lock().unwrap();
            for id in 100..(100 + MAX_LIVE_JOBS as u64) {
                let (_tx, rx) = watch::channel(None);
                map.insert(
                    id,
                    Arc::new(Job {
                        child_id: None,
                        explicit_background: true,
                        collected: OnceLock::new(),
                        reaped: Arc::new(AtomicBool::new(false)),
                        done: rx,
                        output: Arc::new(Mutex::new(Buffer::default())),
                        cancel: CancellationToken::new(),
                    }),
                );
            }
        }
        let err = commands
            .exec(
                "echo blocked",
                dir.path(),
                dir.path(),
                false,
                Duration::from_secs(5),
                DEFAULT_DEADLINE,
                false,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("too many running background commands"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn auto_yielded_job_stays_turn_scoped_while_explicit_background_survives_and_stop_job_kills()
     {
        let dir = tempfile::tempdir().unwrap();
        let commands = Commands::default();

        // Foreground command that auto-yields after 50ms must NOT become explicit_background.
        let (fg_out, fg_err) = commands
            .exec(
                "sleep 30",
                dir.path(),
                dir.path(),
                false,
                Duration::from_millis(50),
                DEFAULT_DEADLINE,
                false,
            )
            .await
            .unwrap();
        assert!(!fg_err, "{fg_out}");
        assert!(fg_out.contains("turn-scoped"), "{fg_out}");
        assert!(fg_out.contains("job_id=1"), "{fg_out}");

        // Explicit background job stays alive across `stop_foreground_and_wait`.
        let (bg_out, bg_err) = commands
            .exec(
                "sleep 30",
                dir.path(),
                dir.path(),
                false,
                Duration::from_millis(50),
                DEFAULT_DEADLINE,
                true,
            )
            .await
            .unwrap();
        assert!(!bg_err, "{bg_out}");
        assert!(bg_out.contains("job_id=2"), "{bg_out}");

        // Ending the turn reaps job #1 (auto-yielded foreground), leaves job #2 (explicit bg).
        commands.stop_foreground_and_wait().await;
        {
            let map = commands.jobs.lock().unwrap();
            assert!(
                !map.contains_key(&1),
                "auto-yielded job must be reaped at turn end"
            );
            assert!(
                map.contains_key(&2),
                "explicit background job must survive turn end"
            );
        }

        // Explicit `stop_job(2)` terminates and removes job #2.
        let (stopped, stop_err) = commands.stop_job(2).await.unwrap();
        assert!(!stop_err, "{stopped}");
        assert!(stopped.contains("Stopped job 2"), "{stopped}");
        assert!(commands.jobs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn deadline_kills_command_and_reports_time_limit_exceeded() {
        let dir = tempfile::tempdir().unwrap();
        let commands = Commands::default();
        let (out, err) = commands
            .exec(
                "echo started && sleep 30",
                dir.path(),
                dir.path(),
                false,
                Duration::from_secs(3),
                Duration::from_millis(120),
                false,
            )
            .await
            .unwrap();
        assert!(err, "deadline expiry must return is_error=true: {out}");
        assert!(out.contains("Exit: time limit exceeded"), "{out}");
        assert!(out.contains("started"), "{out}");
        assert!(commands.jobs.lock().unwrap().is_empty());
    }
}
