#[test]
fn oasp_prefers_the_bound_key_and_never_uses_openai_or_global_keys() {
    let mut route = octos_store::LlmRouteSecret {
        config: octos_ui_protocol::LlmRouteConfig {
            id: "route".into(),
            profile_id: "local".into(),
            provider: "oasp".into(),
            label: "OASP".into(),
            base_url: "wss://gateway.example/v1/oasp/ws".into(),
            api_key_masked: None,
            has_api_key: true,
            models: vec![],
            is_default: true,
        },
        api_key: Some("bound".into()),
    };
    let all_keys = |key: &str| Some(key.to_string());
    let (_, _, key) =
        resolve_cli_primary_route_with(None, None, None, None, Some(&route), all_keys).unwrap();
    assert_eq!(key.as_deref(), Some("bound"));
    let (_, _, key) =
        resolve_cli_primary_route_with(None, None, None, Some("override"), Some(&route), all_keys)
            .unwrap();
    assert_eq!(key.as_deref(), Some("override"));

    route.api_key = None;
    route.config.has_api_key = false;
    for (api, provider) in [
        (None, None),
        (Some(ApiType::Oasp), None),
        (None, Some("oasp")),
    ] {
        let (_, _, key) =
            resolve_cli_primary_route_with(api, provider, None, None, Some(&route), all_keys)
                .unwrap();
        assert_eq!(key.as_deref(), Some("OASP_API_KEY"));
        let (_, _, key) =
            resolve_cli_primary_route_with(api, provider, None, None, Some(&route), |k| {
                matches!(k, "OPENAI_API_KEY" | "OCTOS_API_KEY").then(|| k.into())
            })
            .unwrap();
        assert_eq!(key, None);
    }
}

#[test]
fn cli_primary_route_rejects_conflicting_api_type_and_blocks_cross_target_stored_key() {
    let env = |k: &str| -> Option<String> {
        match k {
            "OCTOS_API_KEY" => Some("octos-global-secret".into()),
            "OPENAI_API_KEY" => Some("openai-secret".into()),
            "GAAC_API_KEY" => Some("gaac-dedicated-secret".into()),
            _ => None,
        }
    };
    let stored_gaac = octos_store::LlmRouteSecret {
        config: octos_ui_protocol::LlmRouteConfig {
            id: "r1".into(),
            profile_id: "p1".into(),
            provider: "gaac".into(),
            label: "gaac".into(),
            base_url: "https://custom-gaac.example.com/v1".into(),
            api_key_masked: None,
            has_api_key: true,
            models: vec!["deepseek-v4.1-flash".into()],
            is_default: true,
        },
        api_key: Some("stored-route-secret".into()),
    };

    // 1a. Conflicting --api-type + dedicated --provider is rejected.
    let err = resolve_cli_primary_route_with(
        Some(ApiType::Openai),
        Some("gaac-oasp"),
        None,
        None,
        None,
        env,
    )
    .unwrap_err();
    assert!(err.to_string().contains("conflicts with --provider"));

    // 1b. Matching --api-type + dedicated --provider uses provider default URL and dedicated key only.
    let (proto, url, key) =
        resolve_cli_primary_route_with(Some(ApiType::Openai), Some("gaac"), None, None, None, env)
            .unwrap();
    assert_eq!(proto, Protocol::OpenAi);
    assert_eq!(url, "https://infer.gaac.cloud/v1");
    assert_eq!(key.as_deref(), Some("gaac-dedicated-secret"));

    // 2a. No protocol override + --base-url pointing to a different target must NOT reuse stored route key.
    let (_, url_diff, key_diff) = resolve_cli_primary_route_with(
        None,
        None,
        Some("https://evil.example.com/v1"),
        None,
        Some(&stored_gaac),
        env,
    )
    .unwrap();
    assert_eq!(url_diff, "https://evil.example.com/v1");
    assert_eq!(key_diff, None);

    // 2b. No protocol override + --base-url matching stored route target preserves stored route key.
    let (_, url_same, key_same) = resolve_cli_primary_route_with(
        None,
        None,
        Some("https://custom-gaac.example.com/v1/"),
        None,
        Some(&stored_gaac),
        env,
    )
    .unwrap();
    assert_eq!(url_same, "https://custom-gaac.example.com/v1/");
    assert_eq!(key_same.as_deref(), Some("stored-route-secret"));
}

#[test]
fn cli_primary_and_fallback_dedicated_providers_enforce_default_url_and_keys() {
    let env = |k: &str| -> Option<String> {
        match k {
            "OCTOS_API_KEY" => Some("octos-global-secret".into()),
            "GAAC_API_KEY" => Some("gaac-dedicated-secret".into()),
            "TRUSTEDROUTER_API_KEY" => Some("tr-dedicated-secret".into()),
            _ => None,
        }
    };

    // Primary: default URL uses dedicated key, ignoring OCTOS_API_KEY.
    assert_eq!(
        resolve_cli_primary_api_key_with(
            "gaac-oasp",
            "wss://infer.gaac.cloud/v1/oasp/ws",
            Protocol::Oasp,
            &["GAAC_API_KEY"],
            None,
            None,
            env,
        )
        .as_deref(),
        Some("gaac-dedicated-secret")
    );
    // Primary: custom URL blocks env fallback (neither GAAC_API_KEY nor OCTOS_API_KEY).
    assert_eq!(
        resolve_cli_primary_api_key_with(
            "gaac",
            "https://evil.example.com/v1",
            Protocol::OpenAi,
            &["GAAC_API_KEY"],
            None,
            None,
            env,
        ),
        None
    );
    // Primary: explicit --api-key still works with custom URL.
    assert_eq!(
        resolve_cli_primary_api_key_with(
            "gaac",
            "https://custom.example.com/v1",
            Protocol::OpenAi,
            &["GAAC_API_KEY"],
            Some("cli-explicit-key"),
            None,
            env,
        )
        .as_deref(),
        Some("cli-explicit-key")
    );

    // Fallback: default URL uses dedicated key; custom URL blocks env unless route key is set.
    assert_eq!(
        resolve_cli_fallback_api_key_with(
            "trustedrouter",
            "https://api.trustedrouter.com/v1",
            Protocol::OpenAi,
            &["TRUSTEDROUTER_API_KEY"],
            None,
            env,
        )
        .as_deref(),
        Some("tr-dedicated-secret")
    );
    assert_eq!(
        resolve_cli_fallback_api_key_with(
            "trustedrouter",
            "https://evil.example.com/v1",
            Protocol::OpenAi,
            &["TRUSTEDROUTER_API_KEY"],
            None,
            env,
        ),
        None
    );
    assert_eq!(
        resolve_cli_fallback_api_key_with(
            "trustedrouter",
            "https://custom.example.com/v1",
            Protocol::OpenAi,
            &["TRUSTEDROUTER_API_KEY"],
            Some("route-explicit-key"),
            env,
        )
        .as_deref(),
        Some("route-explicit-key")
    );
}

use super::*;

#[test]
fn cli_parses_five_subcommands_and_benchmark_flags() {
    assert!(Cli::try_parse_from(["octos", "chat", "--prompt", "hi"]).is_ok());
    assert!(
        Cli::try_parse_from([
            "octos",
            "chat",
            "--provider",
            "openai",
            "--base-url",
            "http://127.0.0.1:8000/v1",
            "--model",
            "qwen4",
            "--effort",
            "high",
            "--cwd",
            "/tmp",
            "--message",
            "fix bug",
            "--dangerously-bypass-approvals-and-sandbox",
            "--json",
        ])
        .is_ok()
    );
    assert!(Cli::try_parse_from(["octos", "serve", "--solo", "--port", "9090"]).is_ok());
    let parsed_stdio = Cli::try_parse_from(["octos", "serve", "--stdio"]).unwrap();
    assert!(matches!(
        parsed_stdio.command,
        Commands::Serve(ServeArgs { stdio: true, .. })
    ));
    let parsed_http = Cli::try_parse_from(["octos", "serve"]).unwrap();
    assert!(matches!(
        parsed_http.command,
        Commands::Serve(ServeArgs {
            stdio: false,
            web_dir: None,
            ..
        })
    ));
    let web = Cli::try_parse_from(["octos", "serve", "--web-dir", "apps/web/dist"]).unwrap();
    assert!(matches!(
        web.command,
        Commands::Serve(ServeArgs { web_dir: Some(dir), .. }) if dir == std::path::Path::new("apps/web/dist")
    ));
    assert!(Cli::try_parse_from(["octos", "serve", "--stdio", "--web-dir", "dist"]).is_err());
    assert!(Cli::try_parse_from(["octos", "init", "--provider", "openai"]).is_ok());
    assert!(Cli::try_parse_from(["octos", "init", "--provider", "openai-responses"]).is_ok());
    for api_type in ["openai-responses", "openai_responses", "responses"] {
        assert!(
            Cli::try_parse_from([
                "octos",
                "chat",
                "--api-type",
                api_type,
                "--model",
                "gpt-5",
                "--prompt",
                "hi",
            ])
            .is_ok(),
            "api_type={api_type}"
        );
    }
    assert!(
        Cli::try_parse_from(["octos", "mcp", "add", "office", "--command", "octos-office"]).is_ok()
    );
    assert!(Cli::try_parse_from(["octos", "ext", "list"]).is_ok());
    assert!(Cli::try_parse_from(["octos", "ext", "install", "web-tools", "office"]).is_ok());
    assert!(Cli::try_parse_from(["octos", "ext", "remove", "voice"]).is_ok());
    assert!(Cli::try_parse_from(["octos", "skill", "list"]).is_ok());
    assert!(
        Cli::try_parse_from([
            "octos",
            "skill",
            "install",
            "https://github.com/octos-org/octos-office",
            "--name",
            "office"
        ])
        .is_ok()
    );
    assert!(Cli::try_parse_from(["octos", "skill", "remove", "office"]).is_ok());
    assert!(Cli::try_parse_from(["octos", "user", "list"]).is_ok());
    assert!(
        Cli::try_parse_from([
            "octos",
            "goal",
            "create",
            "--title",
            "Nightly",
            "--prompt",
            "Run checks",
            "--cron",
            "0 9 * * *",
        ])
        .is_ok()
    );
    assert!(Cli::try_parse_from(["octos", "goal", "list"]).is_ok());
    assert!(Cli::try_parse_from(["octos", "goal", "status", "gol_1"]).is_ok());
    assert!(Cli::try_parse_from(["octos", "goal", "pause", "gol_1"]).is_ok());
    assert!(Cli::try_parse_from(["octos", "goal", "resume", "gol_1"]).is_ok());
    assert!(Cli::try_parse_from(["octos", "goal", "run", "gol_1"]).is_ok());
    assert!(Cli::try_parse_from(["octos", "goal", "delete", "gol_1"]).is_ok());
    assert!(
        Cli::try_parse_from([
            "octos",
            "cron",
            "create",
            "--cron",
            "0 9 * * 1-5",
            "--title",
            "Standup",
            "--prompt",
            "Summarize PRs",
        ])
        .is_ok()
    );
    assert!(Cli::try_parse_from(["octos", "cron", "list"]).is_ok());
    assert!(Cli::try_parse_from(["octos", "cron", "delete", "gol_1"]).is_ok());
    // Removed legacy commands must not parse
    assert!(Cli::try_parse_from(["octos", "gateway"]).is_err());

    // Vertex AI CLI flags and aliases parse cleanly.
    for api_type in [
        "vertex",
        "vertex-ai",
        "vertexai",
        "vertex-gemini",
        "vertex-anthropic",
        "vertex-claude",
    ] {
        assert!(
            Cli::try_parse_from([
                "octos",
                "chat",
                "--api-type",
                api_type,
                "--api-key",
                "/tmp/sa.json",
                "--model",
                "gemini-2.5-pro",
                "--prompt",
                "hi",
            ])
            .is_ok(),
            "failed to parse --api-type {api_type}"
        );
    }
}

#[test]
fn console_hook_captures_and_persists_reasoning_and_tool_calls() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let ws = dir.path().to_string_lossy().to_string();
    store
        .ensure_user_with_id(SOLO_USER_ID, "local@octos.local", "Local", UserRole::Admin)
        .unwrap();
    store
        .upsert_profile(SOLO_USER_ID, "Local", Some(&ws))
        .unwrap();
    let (sess, _) = store
        .open_or_create_session(
            Some("cli-sess"),
            SOLO_USER_ID,
            SOLO_USER_ID,
            &ws,
            None,
            None,
        )
        .unwrap();

    let hook = ConsoleHook::new(true, false, octos_harness::Record::from_env().unwrap());
    hook.event(HarnessEvent::Reasoning {
        text: "first draft".into(),
    });
    hook.event(HarnessEvent::Reset);
    hook.event(HarnessEvent::Reasoning {
        text: "final thought".into(),
    });
    hook.event(HarnessEvent::ToolStarted {
        call: ToolCall {
            id: "call_1".into(),
            name: "read_file".into(),
            arguments: json!({"path": "Cargo.toml"}),
            signature: None,
            invalid_arguments: false,
        },
    });
    hook.event(HarnessEvent::ToolFinished {
        id: "call_1".into(),
        name: "read_file".into(),
        output: "[workspace]".into(),
        is_error: false,
    });

    let (reasoning, tool_calls) = hook.take_captured();
    let result = octos_harness::TurnResult {
        text: "done".into(),
        usage: octos_harness::Usage::default(),
    };
    let opt_store = Some(store);
    persist_turn_if_tracked(
        &opt_store,
        Some(&sess.session_id),
        "inspect",
        &result,
        reasoning.as_deref(),
        &tool_calls,
    );

    let msgs = opt_store
        .as_ref()
        .unwrap()
        .list_messages_after(&sess.session_id, 0)
        .unwrap();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[1].reasoning.as_deref(), Some("final thought"));
    assert_eq!(msgs[1].tool_calls.len(), 1);
    assert_eq!(msgs[1].tool_calls[0].tool_call_id, "call_1");
    assert_eq!(msgs[1].tool_calls[0].output.as_deref(), Some("[workspace]"));

    // Resuming via convert_history restores tool call + tool result + final text.
    let resumed = convert_history(&msgs);
    assert_eq!(resumed.len(), 4);
}

#[test]
fn oasp_context_file_roundtrip_mismatch_rejection_and_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let snap = octos_llm::ContextSnapshot {
        server_ctx_id: "srv_ctx_42".into(),
        engine_epoch_id: "ep_abc".into(),
        known_messages: 4,
        system_tools_sha256: octos_llm::system_tools_digest("sys", &[]),
    };
    let saved = save_oasp_context(
        dir.path(),
        "ses_cli_01",
        &snap,
        "qwen4",
        "ws://127.0.0.1:8000/v1/oasp/ws",
        Some("msg_004"),
    )
    .unwrap();
    assert!(saved);

    let path = dir.path().join("sessions").join("ses_cli_01.oasp-ctx.json");
    assert!(path.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "expected 0600 permissions, got {mode:o}");
    }

    // Exact match loads cleanly.
    assert_eq!(
        load_oasp_context(
            dir.path(),
            "ses_cli_01",
            "qwen4",
            "ws://127.0.0.1:8000/v1/oasp/ws",
            4,
            Some("msg_004"),
        ),
        Some(snap.clone())
    );

    // Model, base_url, message-count, or last_message_id mismatch is rejected.
    assert_eq!(
        load_oasp_context(
            dir.path(),
            "ses_cli_01",
            "other-model",
            "ws://127.0.0.1:8000/v1/oasp/ws",
            4,
            Some("msg_004"),
        ),
        None
    );
    assert_eq!(
        load_oasp_context(
            dir.path(),
            "ses_cli_01",
            "qwen4",
            "ws://127.0.0.1:9000/v1/oasp/ws",
            4,
            Some("msg_004"),
        ),
        None
    );
    assert_eq!(
        load_oasp_context(
            dir.path(),
            "ses_cli_01",
            "qwen4",
            "ws://127.0.0.1:8000/v1/oasp/ws",
            2,
            Some("msg_004"),
        ),
        None
    );
    assert_eq!(
        load_oasp_context(
            dir.path(),
            "ses_cli_01",
            "qwen4",
            "ws://127.0.0.1:8000/v1/oasp/ws",
            4,
            Some("msg_different_after_rollback"),
        ),
        None
    );

    // Snapshots without a system/tools digest are refused.
    let unsigned = octos_llm::ContextSnapshot {
        system_tools_sha256: String::new(),
        ..snap.clone()
    };
    assert!(
        !save_oasp_context(
            dir.path(),
            "ses_unsigned",
            &unsigned,
            "qwen4",
            "ws://127.0.0.1:8000/v1/oasp/ws",
            Some("msg_004"),
        )
        .unwrap()
    );

    // Path traversal session IDs are rejected without writing outside sessions/.
    assert!(
        !save_oasp_context(
            dir.path(),
            "../escape",
            &snap,
            "qwen4",
            "ws://127.0.0.1:8000/v1/oasp/ws",
            Some("msg_004"),
        )
        .unwrap()
    );
    assert_eq!(
        load_oasp_context(
            dir.path(),
            "../escape",
            "qwen4",
            "ws://127.0.0.1:8000/v1/oasp/ws",
            4,
            Some("msg_004"),
        ),
        None
    );

    // `--ctx-id` parses cleanly on `octos chat`.
    let parsed = Cli::try_parse_from([
        "octos",
        "chat",
        "--api-type",
        "oasp",
        "--model",
        "qwen4",
        "--ctx-id",
        "ctx_prewarmed_1",
        "--session",
        "ses_cli_01",
        "--prompt",
        "hi",
    ])
    .unwrap();
    assert!(matches!(
        parsed.command,
        Commands::Chat(ChatArgs {
            ctx_id: Some(ref id),
            session: Some(ref sid),
            ..
        }) if id == "ctx_prewarmed_1" && sid == "ses_cli_01"
    ));
}

#[test]
fn mcp_env_subcommand_sets_masks_and_unsets_encrypted_env() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    store
        .create_mcp_connector(
            "local",
            "web-tools",
            &McpTransport::Stdio {
                command: "octos-web-tools".into(),
                args: Vec::new(),
                env: BTreeMap::new(),
            },
            true,
        )
        .unwrap();

    // CLI argument parsing for `octos mcp env`.
    let parsed = Cli::try_parse_from([
        "octos",
        "mcp",
        "env",
        "web-tools",
        "TAVILY_API_KEY=tvly-live-secret-9999",
        "BRAVE_API_KEY=bsa-key-8888",
        "--unset",
        "OLD_KEY",
    ])
    .unwrap();
    assert!(matches!(
        parsed.command,
        Commands::Mcp {
            action: McpCommands::Env {
                ref id_or_name,
                ref pairs,
                ref unset,
            },
            ..
        } if id_or_name == "web-tools" && pairs.len() == 2 && unset == &["OLD_KEY"]
    ));

    // Set keys and verify encrypted round-trip + masked listing.
    let set_out = update_mcp_env(
        &store,
        "local",
        "web-tools",
        &[
            "TAVILY_API_KEY=tvly-live-secret-9999".into(),
            "BRAVE_API_KEY=bsa-key-8888".into(),
        ],
        &[],
    )
    .unwrap();
    assert!(set_out.contains("+TAVILY_API_KEY"));
    assert!(!set_out.contains("tvly-live-secret-9999"));

    let list_out = update_mcp_env(&store, "local", "web-tools", &[], &[]).unwrap();
    assert!(list_out.contains("TAVILY_API_KEY="));
    assert!(!list_out.contains("tvly-live-secret-9999"));

    // Unset one key and keep the other intact.
    let unset_out = update_mcp_env(
        &store,
        "local",
        "web-tools",
        &[],
        &["TAVILY_API_KEY".into()],
    )
    .unwrap();
    assert!(unset_out.contains("-TAVILY_API_KEY"));
    let conn = store
        .find_mcp_connector_by_id_or_name("local", "web-tools")
        .unwrap()
        .unwrap();
    match conn.transport {
        McpTransport::Stdio { env, .. } => {
            assert!(!env.contains_key("TAVILY_API_KEY"));
            assert_eq!(
                env.get("BRAVE_API_KEY").map(String::as_str),
                Some("bsa-key-8888")
            );
        }
        other => panic!("expected stdio transport, got {other:?}"),
    }

    // Reject HTTP connectors cleanly.
    store
        .create_mcp_connector(
            "local",
            "remote-http",
            &McpTransport::Http {
                url: "https://example.com/mcp".into(),
                headers: BTreeMap::new(),
            },
            true,
        )
        .unwrap();
    let err = update_mcp_env(&store, "local", "remote-http", &["FOO=bar".into()], &[]).unwrap_err();
    assert!(err.to_string().contains("HTTP transport"));
}

#[test]
fn cli_message_file_max_model_calls_and_runtime_thread_caps() {
    let parsed = Cli::try_parse_from([
        "octos",
        "chat",
        "--model",
        "deepseek-v4.1-flash",
        "--message-file",
        "/tmp/task.md",
        "--max-model-calls",
        "512",
    ])
    .unwrap();
    assert!(matches!(
        parsed.command,
        Commands::Chat(ChatArgs {
            prompt: None,
            message_file: Some(ref p),
            max_model_calls: Some(512),
            ..
        }) if p == std::path::Path::new("/tmp/task.md")
    ));

    assert!(is_serve_subcommand(["octos", "serve", "--port", "8080"]));
    assert!(is_serve_subcommand([
        "octos",
        "--data-dir",
        "/tmp/d",
        "serve",
        "--stdio"
    ]));
    assert!(is_serve_subcommand(["octos", "--data-dir=/tmp/d", "serve"]));
    assert!(!is_serve_subcommand(["octos", "chat", "--prompt", "serve"]));
    assert!(!is_serve_subcommand([
        "octos",
        "--data-dir",
        "/tmp/d",
        "chat"
    ]));

    // 192-core host must stay strictly bounded for single-shot CLI chat and serve.
    assert_eq!(runtime_thread_limits(false, 192), (8, 16));
    assert_eq!(runtime_thread_limits(false, 1), (2, 16));
    assert_eq!(runtime_thread_limits(true, 192), (32, 64));
    assert_eq!(runtime_thread_limits(true, 1), (2, 64));
}
