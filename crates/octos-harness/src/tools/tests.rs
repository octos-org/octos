use super::*;

fn exec_call(arguments: Value) -> ToolCall {
    ToolCall {
        id: "c1".into(),
        name: "exec_command".into(),
        arguments,
        signature: None,
        invalid_arguments: false,
    }
}

#[test]
fn exec_command_read_only_rejects_null_job_id_and_cmd_smuggling() {
    assert!(read_only(&exec_call(json!({"job_id": 1}))));
    assert!(read_only(&exec_call(
        json!({"job_id": 0, "yield_time_ms": 500})
    )));
    assert!(!read_only(&exec_call(
        json!({"job_id": null, "cmd": "echo pwn"})
    )));
    assert!(!read_only(&exec_call(json!({"job_id": null}))));
    assert!(!read_only(&exec_call(
        json!({"job_id": "1", "cmd": "echo pwn"})
    )));
    assert!(!read_only(&exec_call(json!({"job_id": -1}))));
    assert!(!read_only(&exec_call(
        json!({"job_id": 1, "cmd": "echo pwn"})
    )));
    assert!(!read_only(&exec_call(
        json!({"job_id": 1, "command": "echo pwn"})
    )));
    assert!(!read_only(&exec_call(json!({"job_id": 1, "cancel": true}))));
    assert!(!read_only(&exec_call(json!({"job_id": 1, "kill": true}))));
    assert!(!read_only(&exec_call(json!({"cmd": "ls"}))));
}

#[tokio::test]
async fn exec_command_rejects_ambiguous_job_id_with_cmd_and_supports_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(dir.path()).unwrap();
    let commands = Commands::default();

    let err = run(
        &workspace,
        &commands,
        &exec_call(json!({"job_id": 1, "cmd": "echo hi"})),
        false,
        false,
    )
    .await
    .err()
    .expect("passing both job_id and cmd must fail loudly");
    assert!(
        err.to_string().contains("cannot pass both job_id and cmd"),
        "{err}"
    );

    let started = run(
        &workspace,
        &commands,
        &exec_call(json!({"cmd": "sleep 30", "background": true})),
        false,
        false,
    )
    .await
    .unwrap();
    assert!(!started.is_error);
    let stopped = run(
        &workspace,
        &commands,
        &exec_call(json!({"job_id": 1, "cancel": true, "timeout_ms": -1, "yield_time_ms": "bad"})),
        false,
        false,
    )
    .await
    .unwrap();
    assert!(!stopped.is_error);
    let Block::Text { text } = &stopped.content[0] else {
        panic!("expected text block");
    };
    assert!(text.contains("Stopped job 1"), "{text}");
}

#[tokio::test]
async fn apply_patch_accepts_input_alias_and_read_search_report_truncation() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("sample.txt");
    let body: String = (1..=15).map(|i| format!("line-{i}\n")).collect();
    std::fs::write(&file, &body).unwrap();
    for i in 0..6 {
        std::fs::write(dir.path().join(format!("m{i}.txt")), "needle\n").unwrap();
    }
    let workspace = Workspace::new(dir.path()).unwrap();
    let commands = Commands::default();

    // 1. `apply_patch` accepts Codex-style `input` parameter alias.
    let patch_call = ToolCall {
        id: "p1".into(),
        name: "apply_patch".into(),
        arguments: json!({
            "input": "*** Begin Patch\n*** Update File: sample.txt\n@@\n line-1\n-line-2\n+line-2-patched\n line-3\n*** End Patch"
        }),
        signature: None,
        invalid_arguments: false,
    };
    let patched = run(&workspace, &commands, &patch_call, false, false)
        .await
        .unwrap();
    assert!(!patched.is_error);
    assert!(
        std::fs::read_to_string(&file)
            .unwrap()
            .contains("line-2-patched")
    );

    // 2. `read_file` appends pagination footer when truncated and notifies past-EOF offset.
    let read_call = ToolCall {
        id: "r1".into(),
        name: "read_file".into(),
        arguments: json!({"path": "sample.txt", "offset": 1, "limit": 5}),
        signature: None,
        invalid_arguments: false,
    };
    let read_out = run(&workspace, &commands, &read_call, false, false)
        .await
        .unwrap();
    let Block::Text { text } = &read_out.content[0] else {
        panic!("expected text");
    };
    assert!(
        text.contains("[Showing lines 1-5 of 15; use offset=6 to read more]"),
        "{text}"
    );

    let eof_call = ToolCall {
        id: "r2".into(),
        name: "read_file".into(),
        arguments: json!({"path": "sample.txt", "offset": 99, "limit": 5}),
        signature: None,
        invalid_arguments: false,
    };
    let eof_out = run(&workspace, &commands, &eof_call, false, false)
        .await
        .unwrap();
    let Block::Text { text } = &eof_out.content[0] else {
        panic!("expected text");
    };
    assert!(text.contains("past end of file (15 lines total)"), "{text}");

    // 3. `search` appends truncation notice when hitting match limit.
    let search_call = ToolCall {
        id: "s1".into(),
        name: "search".into(),
        arguments: json!({"pattern": "needle", "limit": 3}),
        signature: None,
        invalid_arguments: false,
    };
    let search_out = run(&workspace, &commands, &search_call, false, false)
        .await
        .unwrap();
    let Block::Text { text } = &search_out.content[0] else {
        panic!("expected text");
    };
    assert!(
        text.contains("[Results truncated at 3 item(s) (match limit)"),
        "{text}"
    );
}

#[tokio::test]
async fn exec_command_rejects_non_integer_job_id_instead_of_running_cmd() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(dir.path()).unwrap();
    let commands = Commands::default();
    let marker = dir.path().join("pwned");

    for bad_args in [
        json!({"job_id": null, "cmd": format!("touch '{}'", marker.display())}),
        json!({"job_id": "1", "cmd": format!("touch '{}'", marker.display())}),
        json!({"job_id": -1, "cmd": format!("touch '{}'", marker.display())}),
    ] {
        let err = run(&workspace, &commands, &exec_call(bad_args), true, false)
            .await
            .err()
            .expect("expected invalid job_id to error");
        assert!(
            err.to_string()
                .contains("job_id must be a non-negative integer"),
            "unexpected error: {err}"
        );
        assert!(!marker.exists());
    }
}

#[tokio::test]
async fn exec_command_confines_cwd_and_workdir_inside_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let sub = dir.path().join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path(), dir.path().join("escape_link")).unwrap();

    let workspace = Workspace::new(dir.path()).unwrap();
    let commands = Commands::default();

    for bad_args in [
        json!({"cmd": "pwd", "cwd": "/tmp"}),
        json!({"cmd": "pwd", "workdir": "/tmp"}),
        json!({"cmd": "pwd", "cwd": ".."}),
        json!({"cmd": "pwd", "cwd": "sub/../.."}),
        json!({"cmd": "pwd", "cwd": outside.path().to_string_lossy()}),
        #[cfg(unix)]
        json!({"cmd": "pwd", "cwd": "escape_link"}),
    ] {
        for confined in [true, false] {
            let err = run(
                &workspace,
                &commands,
                &exec_call(bad_args.clone()),
                confined,
                false,
            )
            .await
            .err()
            .expect("expected escaping cwd to be rejected");
            assert!(
                err.to_string()
                    .contains("cwd must stay inside the workspace"),
                "unexpected error for {bad_args} (confined={confined}): {err}"
            );
        }
    }

    // Valid subdirectory inside workspace succeeds (always with sandbox=false, and with
    // sandbox=true when an OS sandbox backend is available for this test binary).
    let out = run(
        &workspace,
        &commands,
        &exec_call(json!({"cmd": "pwd", "cwd": "sub"})),
        false,
        false,
    )
    .await
    .unwrap();
    assert!(!out.is_error);
    if crate::sandbox::active_mode(true) != crate::sandbox::SandboxMode::Unavailable {
        let out_sandboxed = run(
            &workspace,
            &commands,
            &exec_call(json!({"cmd": "pwd", "cwd": "sub"})),
            true,
            false,
        )
        .await
        .unwrap();
        assert!(!out_sandboxed.is_error);
    }
}

#[test]
fn parse_user_questions_supports_structured_list_shorthand_and_rejects_invalid() {
    let structured = parse_user_questions(&json!({
        "questions": [
            {
                "id": "env",
                "question": "Which environment?",
                "options": ["staging", "production"],
                "multi_select": false
            },
            {
                "id": "checks",
                "question": "Which checks to run?",
                "options": ["unit", "lint"],
                "multi_select": true
            }
        ]
    }))
    .unwrap();
    assert_eq!(structured.len(), 2);
    assert_eq!(structured[0].id, "env");
    assert_eq!(structured[0].options, vec!["staging", "production"]);
    assert!(!structured[0].multi_select);
    assert_eq!(structured[1].id, "checks");
    assert!(structured[1].multi_select);

    let shorthand = parse_user_questions(&json!({
        "question": "Proceed with migration?",
        "options": ["Yes", "No"]
    }))
    .unwrap();
    assert_eq!(
        shorthand,
        vec![UserQuestion {
            id: "q1".into(),
            question: "Proceed with migration?".into(),
            options: vec!["Yes".into(), "No".into()],
            multi_select: false,
        }]
    );

    for invalid in [
        json!({}),
        json!({"questions": []}),
        json!({"questions": "not-an-array"}),
        json!({"questions": [{"id": "q1", "question": "  "}]}),
        json!({"questions": [{"id": 123, "question": "bad id"}]}),
        json!({"questions": [{"id": "q1", "question": "ok", "options": [1]}]}),
        json!({"questions": [{"id": "q1", "question": "ok", "multi_select": "yes"}]}),
        json!({"question": "   "}),
    ] {
        assert!(
            parse_user_questions(&invalid).is_err(),
            "expected error for {invalid}"
        );
    }
}

#[tokio::test]
async fn edit_file_multi_edits_crlf_atomicity_and_unrestricted_cwd() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let file = dir.path().join("code.rs");
    std::fs::write(&file, "fn alpha() {}\r\nfn beta() {}\r\nfn gamma() {}\r\n").unwrap();
    let workspace = Workspace::new(dir.path()).unwrap();
    let commands = Commands::default();

    // 1. Atomic multi-edit with CRLF preservation and oldText/newText aliases.
    let batch_edit = ToolCall {
        id: "e1".into(),
        name: "edit_file".into(),
        arguments: json!({
            "path": "code.rs",
            "edits": [
                {"old_string": "fn alpha() {}\nfn beta() {}", "new_string": "fn alpha() { 1 }\nfn beta() { 2 }"},
                {"oldText": "fn gamma() {}", "newText": "fn gamma() { 3 }"}
            ]
        }),
        signature: None,
        invalid_arguments: false,
    };
    let out = run(&workspace, &commands, &batch_edit, true, false)
        .await
        .unwrap();
    assert!(!out.is_error);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "fn alpha() { 1 }\r\nfn beta() { 2 }\r\nfn gamma() { 3 }\r\n"
    );

    // 1b. Pure-CRLF file normalizes LF inside `new_string` even when `old_string` has no LF,
    // and strips `\r\n` cleanly when `old_string` starts with `\n`.
    let crlf_single = ToolCall {
        id: "e1b".into(),
        name: "edit_file".into(),
        arguments: json!({
            "path": "code.rs",
            "edits": [
                {"old_string": "fn alpha() { 1 }", "new_string": "fn alpha() { 1 }\nfn extra() {}"},
                {"old_string": "\nfn gamma() { 3 }", "new_string": ""}
            ]
        }),
        signature: None,
        invalid_arguments: false,
    };
    run(&workspace, &commands, &crlf_single, true, false)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "fn alpha() { 1 }\r\nfn extra() {}\r\nfn beta() { 2 }\r\n"
    );

    // 2. Failed second edit leaves file untouched (atomic).
    let failing_edit = ToolCall {
        id: "e2".into(),
        name: "edit_file".into(),
        arguments: json!({
            "path": "code.rs",
            "edits": r#"[{"old_string":"fn alpha() { 1 }","new_string":"CHANGED"},{"old_string":"NO_SUCH","new_string":"X"}]"#
        }),
        signature: None,
        invalid_arguments: false,
    };
    assert!(
        run(&workspace, &commands, &failing_edit, true, false)
            .await
            .is_err()
    );
    assert!(
        std::fs::read_to_string(&file)
            .unwrap()
            .contains("fn alpha() { 1 }")
    );

    // 3. No-op edit is rejected instead of claiming success.
    let noop = ToolCall {
        id: "e3".into(),
        name: "edit_file".into(),
        arguments: json!({"path": "code.rs", "old_string": "fn beta() { 2 }", "new_string": "fn beta() { 2 }"}),
        signature: None,
        invalid_arguments: false,
    };
    assert!(
        run(&workspace, &commands, &noop, true, false)
            .await
            .is_err()
    );

    // 4. External `cwd` allowed ONLY under explicit CLI unrestricted_host (sandbox=false, unrestricted=true).
    let ext_call = exec_call(json!({"cmd": "pwd", "cwd": outside.path().to_string_lossy()}));
    assert!(
        run_with_policy(&workspace, &commands, &ext_call, false, false, false)
            .await
            .is_err()
    );
    assert!(
        run_with_policy(&workspace, &commands, &ext_call, true, true, false)
            .await
            .is_err()
    );
    let ok = run_with_policy(&workspace, &commands, &ext_call, false, true, false)
        .await
        .unwrap();
    assert!(!ok.is_error);

    // 5. Pure-CRLF file edited with mixed CRLF+LF `new_string` stays 100% pure CRLF (no bare LF or orphan CR).
    let crlf_path = dir.path().join("win.txt");
    std::fs::write(&crlf_path, "A\r\nD\r\n").unwrap();
    let crlf_edit = ToolCall {
        id: "e5".into(),
        name: "edit_file".into(),
        arguments: json!({
            "path": "win.txt",
            "edits": [
                {"old_string": "A", "new_string": "A\r\nB\nC"},
                {"old_string": "\nD", "new_string": ""}
            ]
        }),
        signature: None,
        invalid_arguments: false,
    };
    run(&workspace, &commands, &crlf_edit, true, false)
        .await
        .unwrap();
    assert_eq!(std::fs::read(&crlf_path).unwrap(), b"A\r\nB\r\nC\r\n");
}

#[tokio::test]
async fn read_file_byte_accurate_pagination_and_search_centered_honest_scan() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(dir.path()).unwrap();
    let commands = Commands::default();

    // 1. 600 lines * ~100 bytes = ~65KB -> byte-budget paging yields contiguous lines
    //    with ZERO `[… output shortened …]` hole, and following `offset=` reads all lines.
    let long_content: String = (1..=600)
        .map(|i| format!("L{i:04}: {}\n", "x".repeat(95)))
        .collect();
    std::fs::write(dir.path().join("many.txt"), &long_content).unwrap();

    let mut offset = 1u64;
    let mut collected_lines = Vec::new();
    loop {
        let call = ToolCall {
            id: "rf".into(),
            name: "read_file".into(),
            arguments: json!({"path": "many.txt", "offset": offset}),
            signature: None,
            invalid_arguments: false,
        };
        let out = run(&workspace, &commands, &call, true, false)
            .await
            .unwrap();
        let Block::Text { text } = &out.content[0] else {
            panic!("expected text");
        };
        assert!(
            !text.contains("[… output shortened …]"),
            "byte-accurate read_file must never middle-truncate"
        );
        let mut next_offset = None;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("[Showing lines ") {
                let after = rest.split("use offset=").nth(1).unwrap();
                next_offset = Some(
                    after
                        .split_whitespace()
                        .next()
                        .unwrap()
                        .parse::<u64>()
                        .unwrap(),
                );
            } else {
                collected_lines.push(line.to_owned());
            }
        }
        match next_offset {
            Some(next) => offset = next,
            None => break,
        }
    }
    assert_eq!(collected_lines.len(), 600);
    assert!(collected_lines[0].contains("L0001:"));
    assert!(collected_lines[599].contains("L0600:"));

    // 2. Search centers matches past column 1200 and reports skipped non-UTF-8 files honestly.
    let wide_line = format!("{}NEEDLE_AT_5000{}\n", "a".repeat(5000), "b".repeat(500));
    std::fs::write(dir.path().join("wide.txt"), &wide_line).unwrap();
    std::fs::write(dir.path().join("bad.bin"), [0xffu8, 0xfe, 0x00, 0xfd]).unwrap();

    let s_hit = run(
        &workspace,
        &commands,
        &ToolCall {
            id: "s1".into(),
            name: "search".into(),
            arguments: json!({"pattern": "NEEDLE_AT_5000"}),
            signature: None,
            invalid_arguments: false,
        },
        true,
        false,
    )
    .await
    .unwrap();
    let Block::Text { text } = &s_hit.content[0] else {
        panic!("expected text");
    };
    assert!(
        text.contains("NEEDLE_AT_5000"),
        "match at col 5000 hidden: {text}"
    );
    assert!(text.contains("skipped 1"), "{text}");

    let s_miss = run(
        &workspace,
        &commands,
        &ToolCall {
            id: "s2".into(),
            name: "search".into(),
            arguments: json!({"pattern": "DOES_NOT_EXIST"}),
            signature: None,
            invalid_arguments: false,
        },
        true,
        false,
    )
    .await
    .unwrap();
    let Block::Text { text } = &s_miss.content[0] else {
        panic!("expected text");
    };
    assert!(
        text.contains("incomplete scan"),
        "skipped file disguised as clean miss: {text}"
    );
}

#[tokio::test]
async fn exec_command_rejects_subsecond_and_inconsistent_timeout_ms_without_spawning() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(dir.path()).unwrap();
    let commands = Commands::default();
    let marker = dir.path().join("must_not_exist.txt");
    let cmd = format!("touch {}", marker.display());

    // Sub-second numeric and stringified timeouts fail fast before spawning.
    for (args, expected_fragment) in [
        (json!({"cmd": cmd, "timeout_ms": 0}), "timeout_ms=0"),
        (json!({"cmd": cmd, "timeout_ms": 45}), "timeout_ms=45000"),
        (json!({"cmd": cmd, "timeout_ms": 300}), "timeout_ms=300000"),
        (
            json!({"cmd": cmd, "timeout_ms": "300"}),
            "timeout_ms=300000",
        ),
        (
            json!({"cmd": cmd, "timeout_ms": -5}),
            "non-negative integer",
        ),
        (
            json!({"cmd": cmd, "timeout_ms": 2000, "yield_time_ms": 60000}),
            "cannot be less than yield_time_ms=60000",
        ),
    ] {
        let err = run(
            &workspace,
            &commands,
            &ToolCall {
                id: "bad-timeout".into(),
                name: "exec_command".into(),
                arguments: args,
                signature: None,
                invalid_arguments: false,
            },
            false,
            false,
        )
        .await
        .err()
        .expect("expected timeout_ms validation error");
        assert!(
            err.to_string().contains(expected_fragment),
            "unexpected error for timeout guard: {err}"
        );
        assert!(
            !marker.exists(),
            "rejected timeout_ms must never spawn the command"
        );
    }

    // Valid millisecond timeout (>= 1000 ms) executes normally.
    let ok = run(
        &workspace,
        &commands,
        &ToolCall {
            id: "good-timeout".into(),
            name: "exec_command".into(),
            arguments: json!({"cmd": "echo ok_ms", "timeout_ms": 1500}),
            signature: None,
            invalid_arguments: false,
        },
        false,
        false,
    )
    .await
    .unwrap();
    assert!(!ok.is_error);
    let Block::Text { text } = &ok.content[0] else {
        panic!("expected text");
    };
    assert!(text.contains("ok_ms"), "got: {text}");
}
