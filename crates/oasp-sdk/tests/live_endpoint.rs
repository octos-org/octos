//! Live integration test against a running OASP/1.0-draft endpoint.
//!
//! Run explicitly with:
//! `OASP_LIVE_URL=http://127.0.0.1:8000 OASP_LIVE_KEY_FILE=~/.omlx/api-key cargo test -p oasp-sdk --test live_endpoint -- --ignored --nocapture`

use oasp_sdk::{
    CachePolicy, CtxForkParams, CtxHintParams, CtxHintState, CtxPinParams, GenerationParams,
    GroupCreateParams, GroupPolicy, HelloParams, KvTier, OASP_PROTOCOL_VERSION, OaspClient,
    OaspEndpoint, OaspHttpClient, PinSpec, ReasoningEffort, Schedule, TaskSubmitParams, WarmMode,
    WorkloadClass,
};
use serde_json::json;

fn load_live_endpoint() -> (OaspEndpoint, String) {
    let url =
        std::env::var("OASP_LIVE_URL").unwrap_or_else(|_| "http://127.0.0.1:8000".to_string());
    let key = std::env::var("OASP_LIVE_KEY").ok().or_else(|| {
        std::env::var("OASP_LIVE_KEY_FILE").ok().and_then(|p| {
            let expanded = if let Some(rest) = p.strip_prefix("~/") {
                std::env::var_os("HOME")
                    .map(|h| std::path::PathBuf::from(h).join(rest))
                    .unwrap_or_else(|| std::path::PathBuf::from(&p))
            } else {
                std::path::PathBuf::from(p)
            };
            std::fs::read_to_string(expanded)
                .ok()
                .map(|s| s.trim().to_string())
        })
    });
    let model = std::env::var("OASP_LIVE_MODEL")
        .unwrap_or_else(|_| "DeepSeek-V4.1-Flash-1017-oQ4e-ngram-mtp".to_string());
    let ep = OaspEndpoint::parse(&url, key).expect("valid OASP_LIVE_URL");
    (ep, model)
}

#[tokio::test]
#[ignore = "requires live OASP endpoint (set OASP_LIVE_URL and OASP_LIVE_KEY or OASP_LIVE_KEY_FILE)"]
async fn live_oasp_end_to_end_sdk_verification() {
    let (ep, model) = load_live_endpoint();

    // 1. HTTP discovery & health
    if let Some(http) = OaspHttpClient::from_endpoint(&ep).unwrap() {
        let health = http.health().await.expect("GET /health");
        assert_eq!(health.status, "healthy");
        let models = http.models().await.expect("GET /v1/models");
        assert!(
            models.data.iter().any(|m| m.id == model),
            "model {model} not advertised in /v1/models"
        );
        let st_raw = http.state_raw().await.expect("GET /v1/oasp/state");
        assert_eq!(st_raw["protocol"], OASP_PROTOCOL_VERSION);
        println!(
            "HTTP ok: service={} version={} model={model} max_slots={}",
            health.service, health.version, st_raw["max_slots"]
        );
    }

    // 2. WebSocket handshake + telemetry
    let client = OaspClient::connect(ep.clone(), HelloParams::default())
        .await
        .expect("OASP WS connect");
    assert_eq!(client.hello().protocol, OASP_PROTOCOL_VERSION);
    let eng = client.engine_state().await.expect("engine/state.get");
    assert!(!eng.replicas.is_empty());
    println!(
        "WS hello ok: epoch={} principal={} profiles={:?}",
        client.engine_epoch_id(),
        client.hello().principal_id,
        client.hello().accepted_profiles
    );

    // 3. ctx.fork idempotency + inspect + pin + hint
    let ikey = format!("sdk-live-{}", std::process::id());
    let fork1 = client
        .ctx_fork(CtxForkParams {
            idempotency_key: Some(ikey.clone()),
            model: Some(model.clone()),
            instructions: Some("Reply in <= 12 words.".into()),
            items: Some(vec![json!({"role":"user","content":"Shared OAOSF context: 8 slots, pause_in_slot, wrr_floor."})]),
            warm: Some(WarmMode::Eager),
            pin: Some(PinSpec {
                tier: Some(KvTier::L1),
                ttl_ms: 60_000,
            }),
            ..Default::default()
        })
        .await
        .expect("ctx.fork");
    assert!(!fork1.deduplicated);
    let fork2 = client
        .ctx_fork(CtxForkParams {
            idempotency_key: Some(ikey),
            model: Some(model.clone()),
            ..Default::default()
        })
        .await
        .expect("ctx.fork retry");
    assert!(fork2.deduplicated);
    assert_eq!(fork1.ctx_id, fork2.ctx_id);

    let ins = client
        .ctx_inspect(&fork1.ctx_id)
        .await
        .expect("ctx.inspect");
    assert_eq!(ins.ctx_id, fork1.ctx_id);
    assert!(
        client
            .ctx_pin(CtxPinParams {
                ctx_id: fork1.ctx_id.clone(),
                tier: Some(KvTier::L1),
                ttl_ms: Some(60_000),
            })
            .await
            .expect("ctx.pin")
            .ok
    );
    let hint = client
        .ctx_hint(CtxHintParams {
            ctx_id: fork1.ctx_id.clone(),
            state: CtxHintState::ToolWait,
            eta_ms: Some(1500),
            target_tier: Some(KvTier::L15),
        })
        .await
        .expect("ctx.hint");
    assert!(hint.ok);

    // 4. Group fan-out with two concurrent tasks sharing fork1.ctx_id
    let grp = client
        .group_create(GroupCreateParams {
            shared_ctx_id: Some(fork1.ctx_id.clone()),
            expected_members: Some(2),
            straggler_boost: Some(true),
            ..GroupCreateParams::new(GroupPolicy::All)
        })
        .await
        .expect("group.create");

    let (mut h1, mut h2) = tokio::try_join!(
        client.task_submit(TaskSubmitParams {
            model: Some(model.clone()),
            ctx_id: Some(fork1.ctx_id.clone()),
            group_id: Some(grp.group_id.clone()),
            delta: Some(json!(["What preemption mode is listed?"])),
            generation: Some(GenerationParams {
                max_output_tokens: Some(64),
                reasoning_effort: Some(ReasoningEffort::Low),
                ..Default::default()
            }),
            cache: Some(CachePolicy {
                write: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        }),
        client.task_submit(TaskSubmitParams {
            model: Some(model.clone()),
            ctx_id: Some(fork1.ctx_id.clone()),
            group_id: Some(grp.group_id.clone()),
            delta: Some(json!(["What starvation policy is listed?"])),
            generation: Some(GenerationParams {
                max_output_tokens: Some(64),
                reasoning_effort: Some(ReasoningEffort::None),
                ..Default::default()
            }),
            cache: Some(CachePolicy {
                write: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        }),
    )
    .expect("parallel task.submit");

    let d1 = h1.events.wait_terminal().await.expect("h1 terminal");
    let d2 = h2.events.wait_terminal().await.expect("h2 terminal");
    assert_eq!(d1.event_type, "task.completed");
    assert_eq!(d2.event_type, "task.completed");
    println!(
        "Parallel group done: t1={:?} ({:?}), t2={:?} ({:?})",
        d1.completed_text(),
        d1.timing,
        d2.completed_text(),
        d2.timing
    );

    let gst = client
        .group_status(&grp.group_id)
        .await
        .expect("group.status");
    assert!(gst.satisfied);
    assert_eq!(gst.completed, 2);

    // 5. Principal privilege clamping verification via x-ominix-principal / x-ominix-max-priority
    let low_ep = ep.clone().with_principal("sdk-low-priv", Some(80));
    let low_client = OaspClient::connect(low_ep, HelloParams::default())
        .await
        .expect("low-priv connect");
    assert_eq!(low_client.hello().limits.max_priority, 80);
    let mut low_h = low_client
        .task_submit(TaskSubmitParams {
            model: Some(model),
            delta: Some(json!("Reply with exactly: CLAMP_OK")),
            schedule: Some(Schedule {
                class: Some(WorkloadClass::Interactive),
                priority: Some(220),
                ..Default::default()
            }),
            generation: Some(GenerationParams {
                max_output_tokens: Some(32),
                reasoning_effort: Some(ReasoningEffort::None),
                ..Default::default()
            }),
            cache: Some(CachePolicy {
                write: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .expect("clamped submit");
    assert!(low_h.submit.effective_schedule.clamped);
    assert_eq!(low_h.submit.effective_schedule.priority, 80);
    let low_done = low_h.events.wait_terminal().await.expect("low terminal");
    assert_eq!(low_done.event_type, "task.completed");
    low_client.close();

    // 6. Clean cascade teardown
    assert!(client.ctx_unpin(&fork1.ctx_id).await.expect("ctx.unpin").ok);
    let dropped = client
        .ctx_drop(&fork1.ctx_id, true)
        .await
        .expect("ctx.drop cascade");
    assert!(dropped.deleted);
    assert!(dropped.dropped_ids.contains(&fork1.ctx_id));
    println!("Cascade dropped: {:?}", dropped.dropped_ids);
    client.close();
}
