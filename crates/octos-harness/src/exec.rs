use std::{
    collections::{HashMap, VecDeque},
    path::Path,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use eyre::{Result, bail, eyre};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::watch,
};
use tokio_util::sync::CancellationToken;

const OUTPUT_BYTES: usize = 24_000;

#[derive(Default)]
pub(crate) struct Commands {
    next_id: AtomicU64,
    jobs: Mutex<HashMap<u64, Arc<Job>>>,
}

struct Job {
    child_id: Option<u32>,
    backgrounded: AtomicBool,
    reaped: Arc<AtomicBool>,
    done: watch::Receiver<Option<String>>,
    output: Arc<Mutex<Buffer>>,
    cancel: CancellationToken,
}

#[derive(Default)]
struct Buffer {
    bytes: VecDeque<u8>,
    truncated: bool,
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
                .filter(|(_, job)| !job.backgrounded.load(Ordering::SeqCst))
                .map(|(&id, _)| id)
                .collect();
            fg_ids
                .into_iter()
                .filter_map(|id| map.remove(&id))
                .collect()
        };
        wait_jobs_stopped(jobs).await;
    }

    pub(crate) async fn exec(
        &self,
        script: &str,
        root: &Path,
        cwd: &Path,
        sandbox: bool,
        wait: Duration,
        background: bool,
    ) -> Result<(String, bool)> {
        {
            let mut jobs = self.jobs.lock().unwrap();
            if jobs.len() >= 64 {
                // Completed jobs can still be collected. Expire them only when at capacity.
                jobs.retain(|_, job| job.done.borrow().is_none());
            }
            if jobs.len() >= 64 {
                bail!("too many background commands");
            }
        }
        let mut command = crate::sandbox::build_command(script, root, cwd, sandbox)?;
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
            backgrounded: AtomicBool::new(background),
            reaped: reaped.clone(),
            done,
            output: output.clone(),
            cancel: cancel.clone(),
        });
        self.jobs.lock().unwrap().insert(id, job);
        tokio::spawn(async move {
            let mut out = tokio::spawn(capture(stdout, output.clone()));
            let mut err = tokio::spawn(capture(stderr, output));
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
                _ = tokio::time::sleep(Duration::from_secs(1800)) => ("time limit exceeded".into(), false),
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
            report.send_replace(Some(status));
        });
        self.poll(id, if background { Duration::ZERO } else { wait })
            .await
    }

    pub(crate) async fn poll(&self, id: u64, wait: Duration) -> Result<(String, bool)> {
        let job = self
            .jobs
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or_else(|| eyre!("unknown or collected job {id}"))?;
        let mut done = job.done.clone();
        if done.borrow().is_none() && !wait.is_zero() {
            let _ = tokio::time::timeout(wait, done.changed()).await;
        }
        let status = done.borrow().clone();
        let mut buffer = job.output.lock().unwrap();
        let bytes: Vec<_> = buffer.bytes.drain(..).collect();
        let prefix = if std::mem::take(&mut buffer.truncated) {
            "[output truncated]\n"
        } else {
            ""
        };
        let text = String::from_utf8_lossy(&bytes);
        match status {
            Some(status) => {
                self.jobs.lock().unwrap().remove(&id);
                Ok((format!("Exit: {status}\n{prefix}{text}"), status != "0"))
            }
            None => {
                job.backgrounded.store(true, Ordering::SeqCst);
                Ok((
                    format!(
                        "Running in background. job_id={id}. Poll exec_command with job_id={id}.\n{prefix}{text}"
                    ),
                    false,
                ))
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
}

async fn capture(mut reader: impl AsyncRead + Unpin, output: Arc<Mutex<Buffer>>) {
    let mut chunk = [0; 4096];
    while let Ok(n) = reader.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        let mut buffer = output.lock().unwrap();
        buffer.bytes.extend(&chunk[..n]);
        let discard = buffer.bytes.len().saturating_sub(OUTPUT_BYTES);
        if discard > 0 {
            buffer.bytes.drain(..discard);
            buffer.truncated = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            backgrounded: AtomicBool::new(true),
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

        // Done watch populated (even if reaped flag were somehow false): must NOT signal PID.
        reaped.store(false, Ordering::Release);
        tx.send_replace(Some("0".into()));
        assert!(!should_stop_group(&job));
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
    async fn capacity_64_evicts_completed_jobs_but_rejects_64_live_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let commands = Commands::default();

        // Fill table with 64 completed jobs; admitting a 65th evicts them and succeeds.
        {
            let mut map = commands.jobs.lock().unwrap();
            for id in 1..=64 {
                let (_tx, rx) = watch::channel(Some("0".into()));
                map.insert(
                    id,
                    Arc::new(Job {
                        child_id: None,
                        backgrounded: AtomicBool::new(true),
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
                false,
            )
            .await
            .unwrap();
        assert!(!err, "{out}");
        assert!(out.contains("ok"), "{out}");

        // Fill table with 64 live jobs; admitting a 65th fails with "too many background commands".
        {
            let mut map = commands.jobs.lock().unwrap();
            for id in 100..164 {
                let (_tx, rx) = watch::channel(None);
                map.insert(
                    id,
                    Arc::new(Job {
                        child_id: None,
                        backgrounded: AtomicBool::new(true),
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
                false,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("too many background commands"),
            "{err}"
        );
    }
}
