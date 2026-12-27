//! Fixed workers for filesystem tools. A command may exhaust the process limit
//! after startup, so no request or shutdown path depends on spawning a thread.
use std::{
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
    thread,
    time::{Duration, Instant},
};

use eyre::{Result, bail, eyre};
use tokio::sync::oneshot;

const WORKERS: usize = 4;
const QUEUE: usize = 8;
pub(crate) const TIMEOUT: Duration = Duration::from_secs(60);
type Task = Box<dyn FnOnce() + Send>;

#[derive(Clone)]
pub(crate) struct FsPool {
    sender: SyncSender<Task>,
}

pub(crate) fn global() -> Result<FsPool> {
    static POOL: Mutex<Option<FsPool>> = Mutex::new(None);
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pool) = &*pool {
        return Ok(pool.clone());
    }
    let ready = FsPool::new(WORKERS, QUEUE)
        .map_err(|e| eyre!("filesystem worker pool unavailable: {e}"))?;
    *pool = Some(ready.clone());
    Ok(ready)
}

impl FsPool {
    fn new(workers: usize, queue: usize) -> io::Result<Self> {
        let (sender, receiver) = mpsc::sync_channel::<Task>(queue);
        let receiver = Arc::new(Mutex::new(receiver));
        let deadline = Instant::now() + Duration::from_secs(2);
        for i in 0..workers {
            let receiver = receiver.clone();
            let (ready, started) = mpsc::channel();
            let worker = thread::Builder::new()
                .name(format!("octos-fs-{i}"))
                .spawn(move || {
                    let _ = ready.send(());
                    loop {
                        let task = receiver.lock().unwrap_or_else(|e| e.into_inner()).recv();
                        let Ok(task) = task else { break };
                        // Dropping the task's reply notifies its caller on panic.
                        let _ = catch_unwind(AssertUnwindSafe(task));
                    }
                });
            if let Err(error) = worker {
                if i == 0 {
                    return Err(error);
                }
                // A smaller ready pool still works under a tight PID budget.
                break;
            }
            started
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(io::Error::other)?;
        }
        Ok(Self { sender })
    }

    pub(crate) async fn run<T: Send + 'static>(
        &self,
        deadline: Instant,
        work: impl FnOnce(Arc<Operation>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let op = Arc::new(Operation {
            deadline,
            state: AtomicU8::new(QUEUED),
        });
        let waiting = CancelOnDrop(op.clone());
        let (reply, result) = oneshot::channel();
        let task = Box::new(move || {
            if op.advance(QUEUED, RUNNING).is_ok() {
                let _ = reply.send(work(op));
            }
        });
        match self.sender.try_send(task) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => bail!("filesystem worker queue busy, try again later"),
            Err(TrySendError::Disconnected(_)) => bail!("filesystem worker pool disconnected"),
        }
        let outcome = tokio::time::timeout_at(deadline.into(), result).await;
        if let Ok(Ok(result)) = outcome {
            return result;
        }
        let timed_out = outcome.is_err() || Instant::now() >= deadline;
        let reason = if timed_out { "timed out" } else { "failed" };
        if waiting.0.cancel() == COMMITTING {
            bail!(
                "filesystem worker {reason} during commit, result unknown. Verify the files before retrying. Do not replay the operation automatically."
            );
        }
        bail!("filesystem worker {reason} before commit")
    }
}

const QUEUED: u8 = 0;
const RUNNING: u8 = 1;
const COMMITTING: u8 = 2;
const CANCELLED: u8 = 3;

pub(crate) struct Operation {
    deadline: Instant,
    state: AtomicU8,
}

impl Operation {
    fn advance(&self, from: u8, to: u8) -> io::Result<()> {
        if Instant::now() >= self.deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "filesystem operation expired",
            ));
        }
        self.state
            .compare_exchange(from, to, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(|_| io::Error::other("filesystem operation cancelled"))
    }

    pub(crate) fn begin_commit(&self) -> io::Result<()> {
        // The first publication commits the whole operation. A multi-file patch
        // or move must not stop halfway through because its caller timed out.
        if self.state.load(Ordering::Acquire) == COMMITTING {
            return Ok(());
        }
        self.advance(RUNNING, COMMITTING)
    }

    fn cancel(&self) -> u8 {
        match self
            .state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                matches!(state, QUEUED | RUNNING).then_some(CANCELLED)
            }) {
            Ok(previous) | Err(previous) => previous,
        }
    }
}

// The kernel drops the tool future on turn cancellation. Race that drop against
// the worker's atomic transitions, including when the task is still queued.
struct CancelOnDrop(Arc<Operation>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    #[tokio::test]
    async fn full_queue_rejects_immediately_and_dropped_work_never_runs() {
        let pool = FsPool::new(1, 1).unwrap();
        let (started, ready) = oneshot::channel();
        let (release, wait) = mpsc::channel();
        let mut first = Box::pin(pool.run(deadline(), move |_| {
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5))?;
            Ok(())
        }));
        assert!(futures::poll!(&mut first).is_pending());
        ready.await.unwrap();
        let (called, skipped) = oneshot::channel();
        let mut queued = Box::pin(pool.run(deadline(), move |_| {
            let _ = called.send(());
            Ok(())
        }));
        assert!(futures::poll!(&mut queued).is_pending());
        let error = pool.run(deadline(), |_| Ok(())).await.unwrap_err();
        assert!(error.to_string().contains("busy"));
        drop(queued);
        release.send(()).unwrap();
        first.await.unwrap();
        assert!(skipped.await.is_err());
    }

    #[tokio::test]
    async fn committed_reply_survives_a_caller_waking_after_its_deadline() {
        let pool = FsPool::new(1, 2).unwrap();
        let (release, wait) = mpsc::channel();
        let end = Instant::now() + Duration::from_millis(250);
        let mut request = Box::pin(pool.run(end, move |op| {
            op.begin_commit()?;
            wait.recv_timeout(Duration::from_secs(5))?;
            Ok("written")
        }));
        assert!(futures::poll!(&mut request).is_pending());
        release.send(()).unwrap();
        // The only worker must have sent the reply before servicing this task.
        pool.run(deadline(), |_| Ok(())).await.unwrap();
        tokio::time::sleep_until(end.into()).await;
        assert_eq!(request.await.unwrap(), "written");
    }

    #[tokio::test]
    async fn timeout_in_queue_does_not_start_work_even_if_caller_has_not_woken() {
        let pool = FsPool::new(1, 1).unwrap();
        let (called, skipped) = oneshot::channel();
        let err = pool
            .run(Instant::now(), move |_| {
                let _ = called.send(());
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"));
        assert!(skipped.await.is_err());
    }

    #[tokio::test]
    async fn dropping_a_running_request_prevents_a_late_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, "original").unwrap();
        let workspace = crate::workspace::Workspace::new(dir.path()).unwrap();
        let (checked, results) = oneshot::channel();
        let pool = FsPool::new(1, 1).unwrap();
        let (started, ready) = oneshot::channel();
        let (release, wait) = mpsc::channel();
        let mut request = Box::pin(pool.run(deadline(), move |op| {
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5))?;
            let workspace = workspace.with_operation(op);
            let file = workspace.locate(std::path::Path::new("file"), true)?;
            let overwrite = file.write(b"too late", false, false);
            let delete = file.remove();
            let add = crate::patch::apply(
                &workspace,
                None,
                "*** Begin Patch\n*** Add File: new\n+late\n*** End Patch",
                true,
            );
            let _ = checked.send([overwrite, delete, add.map(|_| ())]);
            Ok(())
        }));
        assert!(futures::poll!(&mut request).is_pending());
        ready.await.unwrap();
        drop(request);
        release.send(()).unwrap();
        for result in results.await.unwrap() {
            let error = result.unwrap_err();
            assert!(error.to_string().contains("cancelled"), "{error}");
        }
        assert_eq!(std::fs::read_to_string(path).unwrap(), "original");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn timeout_reports_whether_commit_won_and_never_replays_a_write() {
        let pool = FsPool::new(1, 1).unwrap();
        for commit_first in [false, true] {
            let (started, ready) = oneshot::channel();
            let (release, wait) = mpsc::channel();
            let (written, writes) = mpsc::channel();
            let end = Instant::now() + Duration::from_millis(250);
            let mut request = Box::pin(pool.run(end, move |op| {
                if commit_first {
                    op.begin_commit()?;
                }
                started.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(5))?;
                // A second publication in the same patch must still succeed
                // if the first one crossed the commit point before timeout.
                op.begin_commit()?;
                written.send(()).unwrap();
                Ok(())
            }));
            assert!(futures::poll!(&mut request).is_pending());
            ready.await.unwrap();
            let message = request.await.unwrap_err().to_string();
            assert!(message.contains("timed out"));
            assert_eq!(message.contains("result unknown"), commit_first);
            release.send(()).unwrap();
            pool.run(deadline(), |_| Ok(())).await.unwrap();
            assert_eq!(writes.try_iter().count(), usize::from(commit_first));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn file_tools_survive_thread_eagain() {
        use crate::{Block, ToolCall, exec::Commands, tools, workspace::Workspace};
        use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
        use serde_json::json;

        const CHILD: &str = "OCTOS_FS_NPROC_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // Never lower the limit on the test runner. A wall clock watchdog
            // also catches a regression that hangs during runtime shutdown.
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "fs_pool::tests::file_tools_survive_thread_eagain",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .spawn()
                .unwrap();
            let end = Instant::now() + Duration::from_secs(15);
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    assert!(status.success(), "NPROC child failed: {status}");
                    return;
                }
                if Instant::now() >= end {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("NPROC child timed out");
                }
                thread::sleep(Duration::from_millis(10));
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let commands = Commands::default();
        let previous = getrlimit(Resource::Nproc);
        setrlimit(
            Resource::Nproc,
            Rlimit {
                current: Some(0),
                ..previous
            },
        )
        .unwrap();
        match thread::Builder::new().spawn(|| ()) {
            Ok(handle) => {
                handle.join().unwrap();
                setrlimit(Resource::Nproc, previous).unwrap();
                eprintln!("skipping NPROC test: this process is exempt from RLIMIT_NPROC");
                return;
            }
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::WouldBlock),
        }
        assert!(matches!(FsPool::new(1, 1), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
        let call = |name: &str, arguments| ToolCall {
            id: "nproc".into(),
            name: name.into(),
            arguments,
            signature: None,
            invalid_arguments: false,
        };
        let write = call(
            "write_file",
            json!({"path":"file","content":"under pressure"}),
        );
        let read = call("read_file", json!({"path":"file"}));
        let result = runtime.block_on(async {
            tools::run(&workspace, &commands, &write, true, false).await?;
            tools::run(&workspace, &commands, &read, true, false).await
        });
        setrlimit(Resource::Nproc, previous).unwrap();
        assert!(
            matches!(&result.unwrap().content[0], Block::Text { text } if text.contains("under pressure"))
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("file")).unwrap(),
            "under pressure"
        );
        eprintln!("verified read_file and write_file with thread creation returning EAGAIN");
    }
}
