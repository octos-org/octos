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
    process::Command,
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
            stop_group(job.child_id);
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
        self.jobs.lock().unwrap().retain(|_, job| {
            // Completed jobs can still be collected. Expire them only when admitting more work.
            job.done.borrow().is_none() || self.next_id.load(Ordering::Relaxed) < 64
        });
        if self.jobs.lock().unwrap().len() >= 64 {
            bail!("too many background commands");
        }
        let mut command = shell(script, root, cwd, sandbox)?;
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
        let job = Arc::new(Job {
            child_id,
            backgrounded: AtomicBool::new(background),
            done,
            output: output.clone(),
            cancel: cancel.clone(),
        });
        self.jobs.lock().unwrap().insert(id, job);
        tokio::spawn(async move {
            let mut out = tokio::spawn(capture(stdout, output.clone()));
            let mut err = tokio::spawn(capture(stderr, output));
            let status = tokio::select! {
                result = child.wait() => result.map(|s| s.code().map_or_else(|| s.to_string(), |code| code.to_string())).unwrap_or_else(|error| error.to_string()),
                _ = cancel.cancelled() => "cancelled".into(),
                _ = tokio::time::sleep(Duration::from_secs(1800)) => "time limit exceeded".into(),
            };
            stop_group(child_id);
            let _ = child.start_kill();
            let _ = child.wait().await;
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

async fn wait_jobs_stopped(jobs: Vec<Arc<Job>>) {
    for job in &jobs {
        stop_group(job.child_id);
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

fn shell(script: &str, root: &Path, cwd: &Path, sandbox: bool) -> Result<Command> {
    if !sandbox {
        let mut command = Command::new(if cfg!(target_os = "linux") {
            "/bin/bash"
        } else {
            "sh"
        });
        command.arg("-c").arg(script).current_dir(cwd);
        for key in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "OCTOS_API_KEY",
        ] {
            command.env_remove(key);
        }
        return Ok(command);
    }
    if !cfg!(target_os = "linux") {
        bail!("isolated shell requires Linux and bubblewrap");
    }
    let cwd = cwd.canonicalize()?;
    if !cwd.starts_with(root) {
        bail!("shell working directory is outside the workspace");
    }
    let mut cmd = Command::new("bwrap");
    cmd.env_clear().env("PATH", "/usr/bin:/bin").args([
        "--unshare-all",
        "--die-with-parent",
        "--new-session",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--tmpfs",
        "/tmp",
        "--setenv",
        "HOME",
        "/tmp",
        "--setenv",
        "PATH",
        "/usr/local/bin:/usr/bin:/bin",
    ]);
    for path in ["/usr", "/bin", "/lib", "/lib64", "/etc/ld.so.cache"] {
        if Path::new(path).exists() {
            cmd.args(["--ro-bind", path, path]);
        }
    }
    cmd.arg("--bind")
        .arg(root)
        .arg("/workspace")
        .arg("--chdir")
        .arg(Path::new("/workspace").join(cwd.strip_prefix(root)?))
        .args(["--", "/bin/bash", "-c", script]);
    Ok(cmd)
}
