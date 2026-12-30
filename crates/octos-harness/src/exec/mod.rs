use std::{
    collections::HashMap,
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

const TERMINAL_REPLAY: Duration = Duration::from_secs(2);
const MAX_JOBS: usize = 64;
const MAX_LIVE_JOBS: usize = 16;
const COMPLETED_JOB_TTL: Duration = Duration::from_secs(600);
pub(crate) const DEFAULT_WAIT: Duration = Duration::from_secs(120);
pub(crate) const MAX_WAIT: Duration = Duration::from_secs(600);
pub(crate) const DEFAULT_DEADLINE: Duration = Duration::from_secs(1800);
pub(crate) const MAX_DEADLINE: Duration = Duration::from_secs(3600);

pub(crate) mod net_proxy;
pub(crate) mod pty;
mod spill;
use pty::PtyRegistry;
use spill::{
    Buffer, FlushOutcome, SPILL_FAIL_FLUSH_FAILED, SPILL_FAIL_FLUSH_TIMEOUT, SpillRegistry,
    global_spill_writer, workspace_spill_dir,
};
pub(crate) struct Commands {
    next_id: AtomicU64,
    jobs: Mutex<HashMap<u64, Arc<Job>>>,
    spill_registry: Arc<SpillRegistry>,
    pty: PtyRegistry,
    containers: Arc<crate::container::ContainerPool>,
}

impl Default for Commands {
    fn default() -> Self {
        // Start the shared workers before a child can consume the PID budget.
        // A failed start is retried (and reported) on the next filesystem tool.
        let _ = crate::fs_pool::global();
        Self {
            next_id: AtomicU64::new(0),
            jobs: Mutex::default(),
            spill_registry: Arc::new(SpillRegistry::default()),
            pty: PtyRegistry::default(),
            containers: Arc::new(crate::container::ContainerPool::default()),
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

impl Commands {
    pub(crate) fn stop_all(&self) {
        self.pty.stop_all();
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
        self.pty.stop_all();
        let jobs: Vec<_> = {
            let mut map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, job)| job).collect()
        };
        wait_jobs_stopped(jobs).await;
        self.containers.shutdown_all().await;
    }

    pub(crate) async fn stop_foreground_and_wait(&self) {
        self.pty.stop_foreground();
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
        self.pty
            .spawn_pty(
                script,
                root,
                cwd,
                sandbox,
                unrestricted_host,
                cols,
                rows,
                yield_wait,
                background,
            )
            .await
    }

    pub(crate) async fn write_stdin(
        &self,
        session_id: u64,
        chars: Option<&str>,
        yield_wait: Duration,
        max_output_chars: Option<usize>,
        close: bool,
    ) -> Result<(String, bool)> {
        self.pty
            .write_stdin(session_id, chars, yield_wait, max_output_chars, close)
            .await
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
    #[cfg_attr(not(test), allow(dead_code))]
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
        self.exec_with_policy(
            script, root, cwd, sandbox, false, wait, deadline, background,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn exec_with_policy(
        &self,
        script: &str,
        root: &Path,
        cwd: &Path,
        sandbox: bool,
        unrestricted_host: bool,
        wait: Duration,
        deadline: Duration,
        background: bool,
    ) -> Result<(String, bool)> {
        self.exec_with_policy_and_network(
            script,
            root,
            cwd,
            sandbox,
            unrestricted_host,
            &[],
            wait,
            deadline,
            background,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn exec_with_policy_and_network(
        &self,
        script: &str,
        root: &Path,
        cwd: &Path,
        sandbox: bool,
        unrestricted_host: bool,
        sandbox_network_allowlist: &[String],
        wait: Duration,
        deadline: Duration,
        background: bool,
    ) -> Result<(String, bool)> {
        self.exec_with_container_policy(
            script,
            root,
            cwd,
            sandbox,
            unrestricted_host,
            sandbox_network_allowlist,
            None,
            wait,
            deadline,
            background,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn exec_with_container_policy(
        &self,
        script: &str,
        root: &Path,
        cwd: &Path,
        sandbox: bool,
        unrestricted_host: bool,
        sandbox_network_allowlist: &[String],
        container_sandbox: Option<&crate::container::ContainerSandboxConfig>,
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

        if sandbox
            && !unrestricted_host
            && let Some(container_cfg) = container_sandbox
        {
            return self
                .exec_in_container(
                    script,
                    root,
                    cwd,
                    container_cfg,
                    sandbox_network_allowlist,
                    wait,
                    deadline,
                    background,
                )
                .await;
        }

        let (mut command, scratch_guard) = crate::sandbox::build_command_with_policy(
            script,
            root,
            cwd,
            sandbox,
            unrestricted_host,
        )?;
        let net_proxy = if sandbox && !sandbox_network_allowlist.is_empty() {
            let proxy =
                net_proxy::SandboxNetProxy::start(sandbox_network_allowlist.to_vec()).await?;
            net_proxy::attach_sandbox_net_proxy(&mut command, proxy.port());
            Some(proxy)
        } else {
            None
        };
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        // Always enable spill: unrestricted CLI uses /tmp, while sandboxed and
        // server sessions spill strictly inside `<workspace>/.octos/spill/` so
        // `read_file`/`search` can inspect full output without touching host /tmp.
        let spill_dir = if !sandbox && unrestricted_host {
            None
        } else {
            root.canonicalize().ok().and_then(|canon_root| {
                workspace_spill_dir(&canon_root).map(|dir| (dir, canon_root))
            })
        };
        let spill_enabled = (!sandbox && unrestricted_host) || spill_dir.is_some();
        // Pre-warm the background spill writer before spawning the child process so thread
        // creation never happens lazily under `output.lock()` or after child PID exhaustion.
        let spill_writer = if spill_enabled {
            global_spill_writer()
        } else {
            None
        };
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
        let output = Arc::new(Mutex::new(Buffer::with_spill_dir(
            spill_enabled,
            spill_dir,
            spill_writer,
            self.spill_registry.clone(),
        )));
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
            let _net_proxy = net_proxy;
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
                _ = tokio::time::sleep(deadline) => {
                    let mut status = format!("time limit exceeded (timeout_ms={})", deadline.as_millis());
                    if deadline < Duration::from_secs(5) {
                        status.push_str(". timeout_ms is in milliseconds (60000 for 60 seconds).");
                    }
                    (status, false)
                },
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
            // Publish incomplete EOF tails, flush any spill file off-lock, and publish terminal status.
            let flush_rx = {
                let mut buffer = output.lock().unwrap_or_else(|e| e.into_inner());
                buffer.finish()
            };
            if let Some(rx) = flush_rx {
                let outcome = tokio::time::timeout(Duration::from_secs(2), rx).await;
                let mut buffer = output.lock().unwrap_or_else(|e| e.into_inner());
                match outcome {
                    Ok(Ok(FlushOutcome::Ok { capped, written })) => {
                        buffer.mark_spill_flushed(capped, written);
                    }
                    Err(_) => {
                        buffer.mark_spill_failed_and_abort(SPILL_FAIL_FLUSH_TIMEOUT);
                    }
                    Ok(Ok(FlushOutcome::Failed)) | Ok(Err(_)) => {
                        buffer.mark_spill_failed_and_abort(SPILL_FAIL_FLUSH_FAILED);
                    }
                }
            }
            report.send_replace(Some(FinishedJob {
                status,
                finished_at: Instant::now(),
            }));
        });
        self.observe(id, if background { Duration::ZERO } else { wait }, true)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn exec_in_container(
        &self,
        script: &str,
        root: &Path,
        cwd: &Path,
        container_cfg: &crate::container::ContainerSandboxConfig,
        sandbox_network_allowlist: &[String],
        wait: Duration,
        deadline: Duration,
        background: bool,
    ) -> Result<(String, bool)> {
        let (net_proxy, proxy_endpoint) = if !sandbox_network_allowlist.is_empty() {
            let (proxy, proxy_url) = net_proxy::SandboxNetProxy::start_for_container(
                sandbox_network_allowlist.to_vec(),
                &container_cfg.proxy_bind_addr,
                &container_cfg.proxy_host,
            )
            .await?;
            (
                Some(proxy),
                Some(crate::container::ContainerProxyEndpoint { proxy_url }),
            )
        } else {
            (None, None)
        };
        let spill_dir = root
            .canonicalize()
            .ok()
            .and_then(|canon_root| workspace_spill_dir(&canon_root).map(|dir| (dir, canon_root)));
        let spill_enabled = spill_dir.is_some();
        let spill_writer = if spill_enabled {
            global_spill_writer()
        } else {
            None
        };

        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (report, done) = watch::channel(None);
        let output = Arc::new(Mutex::new(Buffer::with_spill_dir(
            spill_enabled,
            spill_dir,
            spill_writer,
            self.spill_registry.clone(),
        )));
        let cancel = CancellationToken::new();
        let reaped = Arc::new(AtomicBool::new(false));
        let job = Arc::new(Job {
            child_id: None,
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

        let containers = self.containers.clone();
        let cfg = container_cfg.clone();
        let root_buf = root.to_path_buf();
        let cwd_buf = cwd.to_path_buf();
        let script_owned = script.to_string();

        tokio::spawn(async move {
            let _net_proxy = net_proxy;
            let mut out_utf8 = Utf8StreamSplitter::default();
            let mut err_utf8 = Utf8StreamSplitter::default();
            let exec_result = containers
                .exec_streaming(
                    &cfg,
                    &root_buf,
                    &cwd_buf,
                    &script_owned,
                    proxy_endpoint.as_ref(),
                    |chunk| out_utf8.push(chunk, &output),
                    |chunk| err_utf8.push(chunk, &output),
                    cancel,
                    deadline,
                )
                .await;
            reaped.store(true, Ordering::Release);
            out_utf8.finish(&output);
            err_utf8.finish(&output);
            let status = match exec_result {
                Ok(status) => status,
                Err(err) => {
                    output
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .append(format!("container sandbox error: {err}\n").as_bytes());
                    "container_error".to_string()
                }
            };
            let flush_rx = {
                let mut buffer = output.lock().unwrap_or_else(|e| e.into_inner());
                buffer.finish()
            };
            if let Some(rx) = flush_rx {
                let outcome = tokio::time::timeout(Duration::from_secs(2), rx).await;
                let mut buffer = output.lock().unwrap_or_else(|e| e.into_inner());
                match outcome {
                    Ok(Ok(FlushOutcome::Ok { capped, written })) => {
                        buffer.mark_spill_flushed(capped, written);
                    }
                    Err(_) => {
                        buffer.mark_spill_failed_and_abort(SPILL_FAIL_FLUSH_TIMEOUT);
                    }
                    Ok(Ok(FlushOutcome::Failed)) | Ok(Err(_)) => {
                        buffer.mark_spill_failed_and_abort(SPILL_FAIL_FLUSH_FAILED);
                    }
                }
            }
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
        let text = buffer.snapshot(start, true);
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
            let text = buffer.snapshot(start, status.is_some());
            (status, text)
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
        self.containers.spawn_shutdown_all();
        self.spill_registry.close_and_clean();
    }
}

#[derive(Default)]
struct Utf8StreamSplitter {
    pending: Vec<u8>,
}

impl Utf8StreamSplitter {
    fn push(&mut self, data: &[u8], output: &Arc<Mutex<Buffer>>) {
        if data.is_empty() {
            return;
        }
        self.pending.extend_from_slice(data);
        let len = self.pending.len();
        let ready = (0..len)
            .rev()
            .take(3)
            .find(|&i| self.pending[i] & 0xc0 != 0x80)
            .filter(|&i| {
                std::str::from_utf8(&self.pending[i..len]).is_err_and(|e| e.error_len().is_none())
            })
            .unwrap_or(len);
        if ready > 0 {
            output
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .append(&self.pending[..ready]);
            self.pending.drain(..ready);
        }
    }

    fn finish(&mut self, output: &Arc<Mutex<Buffer>>) {
        if !self.pending.is_empty() {
            output
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .eof_tail
                .extend_from_slice(&self.pending);
            self.pending.clear();
        }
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
mod tests;
