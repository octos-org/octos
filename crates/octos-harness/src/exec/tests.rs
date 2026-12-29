use super::spill::*;
use super::*;
use std::path::PathBuf;
use std::sync::Condvar;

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
    assert_eq!(output.lock().unwrap().snapshot(0, false), "A");
    capture("中".as_bytes(), output.clone()).await;
    tx.write_all(b"\x90\x99\xe2").await.unwrap();
    assert!(futures::poll!(&mut out).is_pending());
    assert_eq!(output.lock().unwrap().snapshot(1, false), "中🐙");
    drop(tx);
    out.await;
    assert_eq!(output.lock().unwrap().snapshot(1, false), "中🐙");
    output.lock().unwrap().finish();
    assert_eq!(output.lock().unwrap().snapshot(1, true), "中🐙\u{fffd}");
}

#[test]
fn restricted_output_preserves_the_only_copy_up_to_48kb() {
    let mut buffer = Buffer::default();
    let payload = "a".repeat(48_000);
    buffer.append(payload.as_bytes());
    assert_eq!(buffer.snapshot(0, false).len(), payload.len());
    assert_eq!(buffer.snapshot(0, false), payload);
    buffer.append(b"z");
    assert!(buffer.snapshot(0, false).starts_with("[output truncated]"));
}

#[test]
fn truncated_tail_starts_at_a_scalar_boundary() {
    let mut buffer = Buffer::default();
    buffer.append("🐙".as_bytes());
    buffer.append(&vec![b'a'; NO_SPILL_OUTPUT_BYTES - 3]);
    assert_eq!(
        buffer.snapshot(0, false),
        format!(
            "[output truncated]\n{}",
            "a".repeat(NO_SPILL_OUTPUT_BYTES - 3)
        )
    );
    assert_eq!(
        buffer.snapshot(4, false),
        "a".repeat(NO_SPILL_OUTPUT_BYTES - 3)
    );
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
    assert!(out.contains("timeout_ms=120"), "{out}");
    assert!(out.contains("milliseconds"), "{out}");
    assert!(out.contains("started"), "{out}");
    assert!(commands.jobs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn oversized_output_spills_full_log_only_in_unrestricted_mode_and_cleans_on_drop() {
    let dir = tempfile::tempdir().unwrap();
    let script = "printf 'HEAD_SENTINEL_0001\\n'; head -c 70000 /dev/zero | tr '\\0' 'A'; printf '\\nTAIL_SENTINEL_9999\\n'";

    // 1. Server/restricted mode (`unrestricted_host = false`) spills strictly inside
    //    `<workspace>/.octos/spill/` (never host `/tmp`) and cleans up on Drop.
    let ws_spill_path = {
        let restricted = Commands::default();
        let (out_r, err_r) = restricted
            .exec_with_policy(
                script,
                dir.path(),
                dir.path(),
                false,
                false,
                Duration::from_secs(10),
                Duration::from_secs(30),
                false,
            )
            .await
            .unwrap();
        assert!(!err_r, "{out_r}");
        assert!(out_r.contains("TAIL_SENTINEL_9999"));
        let marker = "full output saved to ";
        let after = out_r
            .split(marker)
            .nth(1)
            .expect("expected workspace-relative spill path in truncated output");
        let rel = after.split(" — ").next().unwrap().trim();
        assert!(
            rel.starts_with(".octos/spill/octos-cmd-"),
            "restricted mode must spill inside workspace .octos/spill/, got: {rel}"
        );
        let abs = dir.path().join(rel);
        let spilled = std::fs::read_to_string(&abs).unwrap();
        assert!(spilled.contains("HEAD_SENTINEL_0001"));
        assert!(spilled.contains("TAIL_SENTINEL_9999"));
        abs
    };
    assert!(
        !ws_spill_path.exists(),
        "workspace spill log must be cleaned up when Commands drops"
    );

    // 2. CLI unrestricted mode (`unrestricted_host = true`) spills full output to /tmp and cleans up on Drop.
    let spill_path = {
        let unrestricted = Commands::default();
        let (out_u, err_u) = unrestricted
            .exec_with_policy(
                script,
                dir.path(),
                dir.path(),
                false,
                true,
                Duration::from_secs(10),
                Duration::from_secs(30),
                false,
            )
            .await
            .unwrap();
        assert!(!err_u, "{out_u}");
        assert!(out_u.contains("TAIL_SENTINEL_9999"));
        let marker = "full output saved to ";
        let after = out_u
            .split(marker)
            .nth(1)
            .expect("expected spill file path in truncated output");
        let path = PathBuf::from(after.split(" — ").next().unwrap().trim());
        let spilled = std::fs::read_to_string(&path).unwrap();
        assert!(spilled.contains("HEAD_SENTINEL_0001"));
        assert!(spilled.contains("TAIL_SENTINEL_9999"));
        assert!(spilled.len() > 70_000);
        path
    };
    assert!(
        !spill_path.exists(),
        "spill log must be cleaned up when Commands drops"
    );
}

#[tokio::test]
async fn spill_capacity_one_overflow_reclaims_fd_and_cap_keeps_contiguous_utf8_prefix() {
    // 1. Capacity-1 queue paused after Create: overflow reliably aborts & releases FD on resume.
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let writer = SpillWriter::spawn(1, 64, Some(gate.clone())).unwrap();
    let registry = Arc::new(SpillRegistry::default());
    let dir = tempfile::tempdir().unwrap();
    let path1 = dir.path().join("cap1-overflow.log");
    let status1 = Arc::new(SpillStatus::new());

    assert!(writer.enqueue_create(
        1,
        path1.clone(),
        registry.clone(),
        b"hello".to_vec(),
        status1.clone(),
    ));
    let deadline = Instant::now() + Duration::from_secs(2);
    while status1.state.load(Ordering::Acquire) == SPILL_PENDING {
        assert!(Instant::now() < deadline, "Create did not confirm in time");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(status1.state.load(Ordering::Acquire), SPILL_CONFIRMED);
    assert_eq!(writer.open_files(), 1);

    // Pause writer, fill capacity=1 with Write #1, overflow on Write #2 -> must enqueue Abort.
    *gate.0.lock().unwrap() = true;
    assert!(writer.enqueue_write(1, b"chunk1".to_vec()));
    assert!(!writer.enqueue_write(1, b"chunk2".to_vec()));
    assert_eq!(writer.open_files(), 1);

    // Resume writer -> Abort drains first, closes File (open_files==0) and removes temp file.
    *gate.0.lock().unwrap() = false;
    gate.1.notify_all();
    let deadline = Instant::now() + Duration::from_secs(2);
    while writer.open_files() > 0 {
        assert!(
            Instant::now() < deadline,
            "FD was not reclaimed after resume"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(status1.state.load(Ordering::Acquire), SPILL_FAILED);
    assert!(!path1.exists(), "aborted spill file must be deleted");
    writer.shutdown();

    // 2. Cap with 1 byte remaining + multibyte "中" + already-queued ASCII "A":
    // must write 0 bytes for "中", set capped, skip "A", stop producer enqueues, and report written=9.
    let gate2 = Arc::new((Mutex::new(false), Condvar::new()));
    let writer2 = SpillWriter::spawn(4, 10, Some(gate2.clone())).unwrap();
    let path2 = dir.path().join("utf8-cap.log");
    let status2 = Arc::new(SpillStatus::new());
    assert!(writer2.enqueue_create(
        2,
        path2.clone(),
        registry.clone(),
        b"123456789".to_vec(), // 9 bytes, 1 byte remaining
        status2.clone(),
    ));
    let deadline = Instant::now() + Duration::from_secs(2);
    while status2.state.load(Ordering::Acquire) == SPILL_PENDING {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    // Pause so both "中" and "A" are already queued before writer sees the cap.
    *gate2.0.lock().unwrap() = true;
    assert!(writer2.enqueue_write(2, "中".as_bytes().to_vec()));
    assert!(writer2.enqueue_write(2, b"A".to_vec()));
    let flush_rx = writer2.enqueue_flush(2);
    *gate2.0.lock().unwrap() = false;
    gate2.1.notify_all();

    let outcome = tokio::time::timeout(Duration::from_secs(2), flush_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        outcome,
        FlushOutcome::Ok {
            capped: true,
            written: 9
        }
    );
    assert_eq!(writer2.open_files(), 0);
    assert_eq!(std::fs::read_to_string(&path2).unwrap(), "123456789");
    writer2.shutdown();

    // 3. Pending mid-run poll never claims "full output saved", and terminal poll reports
    // final spill status even after an earlier poll advanced cursor to end.
    let gate3 = Arc::new((Mutex::new(true), Condvar::new()));
    let writer3 = SpillWriter::spawn(4, 1024 * 1024, Some(gate3.clone())).unwrap();
    let mut buf = Buffer::new(true, Some(writer3.clone()), registry.clone());
    buf.append(&vec![b'x'; OUTPUT_BYTES + 100]);
    let mid = buf.snapshot(0, false);
    assert!(mid.contains("spill log pending"), "{mid}");
    assert!(!mid.contains("full output saved"), "{mid}");
    // Simulate mid-run poll advancing cursor to end with zero subsequent output.
    buf.cursor = buf.end;
    let rx3 = buf.finish().expect("flush rx");
    *gate3.0.lock().unwrap() = false;
    gate3.1.notify_all();
    let outcome3 = tokio::time::timeout(Duration::from_secs(2), rx3)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        outcome3,
        FlushOutcome::Ok {
            capped: false,
            written: OUTPUT_BYTES + 100
        }
    );
    buf.mark_spill_flushed(false, OUTPUT_BYTES + 100);
    let term = buf.snapshot(buf.cursor, true);
    assert!(
        term.contains("full output saved to "),
        "terminal poll must report spill status even when start==end: {term}"
    );
    // Also verify producer skips enqueues once capped (cannot overflow capacity=1).
    let writer4 = SpillWriter::spawn(1, 10, None).unwrap();
    let mut buf4 = Buffer::new(true, Some(writer4.clone()), registry.clone());
    buf4.append(&vec![b'a'; OUTPUT_BYTES + 10]);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let SpillState::Active { ref status, .. } = buf4.spill
            && status.state.load(Ordering::Acquire) == SPILL_CAPPED
        {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    // Flood many chunks after capped: must stay Active (capped), never flip to Failed.
    for _ in 0..16 {
        buf4.append(b"more-after-cap");
    }
    let rx4 = buf4.finish().expect("flush rx4");
    let outcome4 = tokio::time::timeout(Duration::from_secs(2), rx4)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        outcome4,
        FlushOutcome::Ok {
            capped: true,
            written: 10
        }
    );

    // 4. Pre-existing colliding file at spill path must NEVER be deleted by Create failure or Abort.
    let existing_path = dir.path().join("preexisting.log");
    std::fs::write(&existing_path, "keep-me-intact").unwrap();
    let status5 = Arc::new(SpillStatus::new());
    assert!(writer4.enqueue_create(
        99,
        existing_path.clone(),
        registry,
        b"new-data".to_vec(),
        status5.clone(),
    ));
    let deadline = Instant::now() + Duration::from_secs(2);
    while status5.state.load(Ordering::Acquire) == SPILL_PENDING {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(status5.state.load(Ordering::Acquire), SPILL_FAILED);
    assert_eq!(status5.fail_reason_label(), "io_error");
    writer4.abort(99);
    // Synchronize with writer via a dummy flush on another unused id.
    let _ = tokio::time::timeout(Duration::from_secs(2), writer4.enqueue_flush(100)).await;
    assert_eq!(
        std::fs::read_to_string(&existing_path).unwrap(),
        "keep-me-intact",
        "Abort after create_new collision must never delete a pre-existing file"
    );

    // 5. Missing pre-warmed writer reports explicit `(writer_unavailable)` reason code.
    let mut buf5 = Buffer::new(true, None, Arc::new(SpillRegistry::default()));
    buf5.append(&vec![b'z'; OUTPUT_BYTES + 10]);
    let snap5 = buf5.snapshot(0, true);
    assert!(
        snap5.contains("spill log unavailable (writer_unavailable)"),
        "{snap5}"
    );

    writer3.shutdown();
    writer4.shutdown();
}
