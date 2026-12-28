use super::*;
use crate::{Block, Options, StopReason};
use futures::stream;
use std::sync::Mutex;

struct StaticStreamProvider {
    items: Vec<Result<Event, Error>>,
}

impl LlmProvider for StaticStreamProvider {
    fn stream(&self, _request: Request) -> BoxStream<'static, Result<Event, Error>> {
        let mut out = Vec::with_capacity(self.items.len());
        for item in &self.items {
            out.push(match item {
                Ok(Event::TextDelta(t)) => Ok(Event::TextDelta(t.clone())),
                Ok(Event::Done { reason, blocks }) => Ok(Event::Done {
                    reason: *reason,
                    blocks: blocks.clone(),
                }),
                Ok(Event::Reset) => Ok(Event::Reset),
                Err(Error::Http { status, message }) => Err(Error::Http {
                    status: *status,
                    message: message.clone(),
                }),
                Err(Error::Interrupted(m)) => Err(Error::Interrupted(m.clone())),
                Err(Error::Protocol(m)) => Err(Error::Protocol(m.clone())),
                _ => continue,
            });
        }
        Box::pin(stream::iter(out))
    }
}

fn dummy_request() -> Request {
    Request {
        system: String::new(),
        messages: Vec::new(),
        tools: Vec::new(),
        options: Options::default(),
        context_id: None,
    }
}

#[tokio::test]
async fn model_limits_follow_route_cooldown() {
    let route = |model: &str| {
        let http = crate::HttpProvider::new(
            crate::Protocol::OpenAi,
            "http://127.0.0.1:8000/v1",
            None,
            model,
        )
        .unwrap();
        NamedProvider::new(model, Arc::new(http))
    };
    let primary = "DeepSeek-V4.1-Flash";
    let backup = "claude-3-haiku-20240307";
    let routes = FallbackProvider::new(route(primary), vec![route(backup)]);
    assert_eq!(routes.model_limits().await, crate::model_limits(primary));
    routes.mark_cooldown(0);
    assert_eq!(routes.model_limits().await, crate::model_limits(backup));
    routes.clear_cooldown(0);
    assert_eq!(routes.model_limits().await, crate::model_limits(primary));
}

#[tokio::test]
async fn truncation_predicts_the_responding_backup_when_both_routes_were_cooling() {
    let primary = StaticStreamProvider {
        items: vec![Err(Error::Http {
            status: 503,
            message: "unavailable".into(),
        })],
    };
    let backup = StaticStreamProvider {
        items: vec![Ok(Event::Done {
            reason: StopReason::MaxTokens,
            blocks: vec![],
        })],
    };
    let fp = FallbackProvider::new(
        NamedProvider::new("primary", Arc::new(primary)),
        vec![NamedProvider::new("backup", Arc::new(backup)).with_max_output_tokens(Some(65_536))],
    );
    fp.mark_cooldown(0);
    fp.mark_cooldown(1);
    let events: Vec<_> = fp.stream(dummy_request()).collect().await;
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev,Ok(Event::Telemetry(data))
        if data["phase"]=="route_truncation" && data["next_route_limit"]==65_536))
    );
    assert_eq!(fp.candidate_order()[0], 1);
}

#[tokio::test]
async fn fails_over_on_retryable_status_and_notifies() {
    let primary = NamedProvider::new(
        "openai/primary",
        Arc::new(StaticStreamProvider {
            items: vec![
                Ok(Event::TextDelta("partial".into())),
                Err(Error::Http {
                    status: 429,
                    message: "rate limited".into(),
                }),
            ],
        }),
    );
    let backup = NamedProvider::new(
        "anthropic/backup",
        Arc::new(StaticStreamProvider {
            items: vec![
                Ok(Event::TextDelta("ok from backup".into())),
                Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text {
                        text: "ok from backup".into(),
                    }],
                }),
            ],
        }),
    );

    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_cb = seen.clone();
    let fp = FallbackProvider::new(primary, vec![backup]).with_on_failover(move |ev| {
        seen_cb.lock().unwrap().push(ev);
    });

    let events: Vec<_> = fp.stream(dummy_request()).collect().await;
    assert!(events.iter().any(|e| matches!(e, Ok(Event::Reset))));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Ok(Event::TextDelta(t)) if t == "ok from backup"))
    );
    assert!(events.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));

    let log = seen.lock().unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].from, "openai/primary");
    assert_eq!(log[0].to, "anthropic/backup");
}

#[tokio::test]
async fn does_not_failover_on_non_retryable_400() {
    let primary = NamedProvider::new(
        "openai/primary",
        Arc::new(StaticStreamProvider {
            items: vec![Err(Error::Http {
                status: 400,
                message: "bad request".into(),
            })],
        }),
    );
    let backup = NamedProvider::new(
        "anthropic/backup",
        Arc::new(StaticStreamProvider {
            items: vec![Ok(Event::TextDelta("should not run".into()))],
        }),
    );

    let fp = FallbackProvider::new(primary, vec![backup]);
    let events: Vec<_> = fp.stream(dummy_request()).collect().await;
    assert_eq!(events.len(), 1);
    assert!(matches!(events[0], Err(Error::Http { status: 400, .. })));
}

#[tokio::test]
async fn fails_over_on_auth_billing_not_found_and_quota_and_cools_down_primary() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingProvider {
        hits: Arc<AtomicUsize>,
        error_status: Option<(u16, &'static str)>,
    }

    impl LlmProvider for CountingProvider {
        fn stream(&self, _request: Request) -> BoxStream<'static, Result<Event, Error>> {
            self.hits.fetch_add(1, Ordering::SeqCst);
            if let Some((status, msg)) = self.error_status {
                return Box::pin(stream::iter(vec![Err(Error::Http {
                    status,
                    message: msg.into(),
                })]));
            }
            Box::pin(stream::iter(vec![
                Ok(Event::TextDelta("backup ok".into())),
                Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text {
                        text: "backup ok".into(),
                    }],
                }),
            ]))
        }
    }

    for (status, msg) in [
        (401, "invalid api key"),
        (402, "payment required"),
        (403, "forbidden model"),
        (404, "model not found"),
        (400, "insufficient_quota: credit balance is too low"),
    ] {
        let primary_hits = Arc::new(AtomicUsize::new(0));
        let backup_hits = Arc::new(AtomicUsize::new(0));
        let fp = FallbackProvider::new(
            NamedProvider::new(
                "primary",
                Arc::new(CountingProvider {
                    hits: primary_hits.clone(),
                    error_status: Some((status, msg)),
                }),
            ),
            vec![NamedProvider::new(
                "backup",
                Arc::new(CountingProvider {
                    hits: backup_hits.clone(),
                    error_status: None,
                }),
            )],
        )
        .with_cooldown(Duration::from_secs(60));

        // First call hits primary (fails) and switches to backup.
        let events1: Vec<_> = fp.stream(dummy_request()).collect().await;
        assert!(
            events1.iter().any(|e| matches!(e, Ok(Event::Done { .. }))),
            "expected failover for HTTP {status} ({msg})"
        );
        assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
        assert_eq!(backup_hits.load(Ordering::SeqCst), 1);

        // Second call during cooldown skips dead primary and goes straight to backup.
        let events2: Vec<_> = fp.stream(dummy_request()).collect().await;
        assert!(events2.iter().any(|e| matches!(e, Ok(Event::Done { .. }))));
        assert_eq!(
            primary_hits.load(Ordering::SeqCst),
            1,
            "primary must stay skipped while cooled down"
        );
        assert_eq!(backup_hits.load(Ordering::SeqCst), 2);
    }

    // Once cooldown expires, primary is probed again.
    let primary_hits = Arc::new(AtomicUsize::new(0));
    let backup_hits = Arc::new(AtomicUsize::new(0));
    let fp = FallbackProvider::new(
        NamedProvider::new(
            "primary",
            Arc::new(CountingProvider {
                hits: primary_hits.clone(),
                error_status: Some((503, "down")),
            }),
        ),
        vec![NamedProvider::new(
            "backup",
            Arc::new(CountingProvider {
                hits: backup_hits.clone(),
                error_status: None,
            }),
        )],
    )
    .with_cooldown(Duration::from_millis(20));

    let _ = fp.stream(dummy_request()).collect::<Vec<_>>().await;
    assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
    tokio::time::sleep(Duration::from_millis(35)).await;
    let _ = fp.stream(dummy_request()).collect::<Vec<_>>().await;
    assert_eq!(primary_hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn session_control_lazily_materializes_and_cleans_up_backup_and_primary_contexts() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    struct ContextRoute {
        prefix: &'static str,
        next_id: AtomicU64,
        fail: AtomicBool,
        events: Arc<Mutex<Vec<String>>>,
    }

    impl ContextRoute {
        fn new(prefix: &'static str, fail: bool) -> Arc<Self> {
            Arc::new(Self {
                prefix,
                next_id: AtomicU64::new(1),
                fail: AtomicBool::new(fail),
                events: Arc::new(Mutex::new(Vec::new())),
            })
        }
    }

    impl SessionControl for ContextRoute {
        fn create_context<'a>(
            &'a self,
            parent: Option<&'a str>,
        ) -> BoxFuture<'a, Result<String, Error>> {
            let id = format!(
                "{}-{}",
                self.prefix,
                self.next_id.fetch_add(1, Ordering::Relaxed)
            );
            self.events
                .lock()
                .unwrap()
                .push(format!("create({parent:?})->{id}"));
            Box::pin(async move { Ok(id) })
        }

        fn drop_context<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
            self.events.lock().unwrap().push(format!("drop({id})"));
            Box::pin(async { Ok(()) })
        }

        fn pin_context<'a>(
            &'a self,
            id: &'a str,
            _ttl: Duration,
        ) -> BoxFuture<'a, Result<(), Error>> {
            self.events.lock().unwrap().push(format!("pin({id})"));
            Box::pin(async { Ok(()) })
        }

        fn hint_tool_wait<'a>(
            &'a self,
            id: &'a str,
            _eta: Duration,
        ) -> BoxFuture<'a, Result<(), Error>> {
            self.events.lock().unwrap().push(format!("hint({id})"));
            Box::pin(async { Ok(()) })
        }
    }

    impl LlmProvider for ContextRoute {
        fn stream(&self, request: Request) -> BoxStream<'static, Result<Event, Error>> {
            self.events
                .lock()
                .unwrap()
                .push(format!("stream({:?})", request.context_id));
            if self.fail.load(Ordering::SeqCst) {
                return Box::pin(stream::iter(vec![Err(Error::Http {
                    status: 503,
                    message: "overloaded".into(),
                })]));
            }
            Box::pin(stream::iter(vec![Ok(Event::Done {
                reason: StopReason::EndTurn,
                blocks: vec![Block::Text {
                    text: format!("ok-{}", self.prefix),
                }],
            })]))
        }

        fn control(&self) -> Option<&dyn SessionControl> {
            Some(self)
        }
    }

    // Plain non-context routes still advertise no SessionControl.
    let plain = FallbackProvider::new(
        NamedProvider::new("p1", Arc::new(StaticStreamProvider { items: vec![] })),
        vec![NamedProvider::new(
            "p2",
            Arc::new(StaticStreamProvider { items: vec![] }),
        )],
    );
    assert!(plain.control().is_none());

    // Non-context failing primary + context-capable backup: backup context is created lazily
    // only when failover occurs, reused across turns, receives pin/hint, and is dropped.
    let backup = ContextRoute::new("bak", false);
    let fp = FallbackProvider::new(
        NamedProvider::new(
            "http/primary",
            Arc::new(StaticStreamProvider {
                items: vec![Err(Error::Http {
                    status: 503,
                    message: "down".into(),
                })],
            }),
        ),
        vec![NamedProvider::new("oasp/backup", backup.clone())],
    );
    let ctrl = fp.control().expect("backup supports SessionControl");
    let logical = ctrl.create_context(None).await.unwrap();
    assert!(
        backup.events.lock().unwrap().is_empty(),
        "backup context must stay lazy before failover"
    );
    let mut req = dummy_request();
    req.context_id = Some(logical.clone());
    let _: Vec<_> = fp.stream(req.clone()).collect().await;
    let _: Vec<_> = fp.stream(req).collect().await;
    ctrl.hint_tool_wait(&logical, Duration::from_secs(5))
        .await
        .unwrap();
    ctrl.pin_context(&logical, Duration::from_secs(60))
        .await
        .unwrap();
    ctrl.drop_context(&logical).await.unwrap();
    assert_eq!(
        *backup.events.lock().unwrap(),
        vec![
            "create(None)->bak-1",
            "stream(Some(\"bak-1\"))",
            "stream(Some(\"bak-1\"))",
            "hint(bak-1)",
            "pin(bak-1)",
            "drop(bak-1)",
        ]
    );

    // Two context-capable routes: primary runs Turn 1, then fails over to backup on Turn 2.
    // Forking copies materialized routes and drop cleans up both routes.
    let p_route = ContextRoute::new("pri", false);
    let b_route = ContextRoute::new("bak", false);
    let fp2 = FallbackProvider::new(
        NamedProvider::new("oasp/primary", p_route.clone()),
        vec![NamedProvider::new("oasp/backup", b_route.clone())],
    );
    let ctrl2 = fp2.control().unwrap();
    let parent = ctrl2.create_context(None).await.unwrap();
    let mut req2 = dummy_request();
    req2.context_id = Some(parent.clone());
    let _: Vec<_> = fp2.stream(req2.clone()).collect().await;
    p_route.fail.store(true, Ordering::SeqCst);
    let _: Vec<_> = fp2.stream(req2).collect().await;
    let child = ctrl2.create_context(Some(&parent)).await.unwrap();
    ctrl2.drop_context(&parent).await.unwrap();
    ctrl2.drop_context(&child).await.unwrap();
    assert_eq!(
        *p_route.events.lock().unwrap(),
        vec![
            "create(None)->pri-1",
            "stream(Some(\"pri-1\"))",
            "stream(Some(\"pri-1\"))",
            "create(Some(\"pri-1\"))->pri-2",
            "drop(pri-1)",
            "drop(pri-2)",
        ]
    );
    assert_eq!(
        *b_route.events.lock().unwrap(),
        vec![
            "create(None)->bak-1",
            "stream(Some(\"bak-1\"))",
            "create(Some(\"bak-1\"))->bak-2",
            "drop(bak-1)",
            "drop(bak-2)",
        ]
    );
}

#[tokio::test]
async fn fallback_forwards_system_root_warmup_snapshot_and_deferred_seed() {
    use std::sync::atomic::AtomicU64;

    struct RichContextRoute {
        prefix: &'static str,
        next_id: AtomicU64,
        events: Arc<Mutex<Vec<String>>>,
    }

    impl RichContextRoute {
        fn new(prefix: &'static str) -> Arc<Self> {
            Arc::new(Self {
                prefix,
                next_id: AtomicU64::new(1),
                events: Arc::new(Mutex::new(Vec::new())),
            })
        }
    }

    impl SessionControl for RichContextRoute {
        fn create_context<'a>(
            &'a self,
            _parent: Option<&'a str>,
        ) -> BoxFuture<'a, Result<String, Error>> {
            let id = format!(
                "{}-{}",
                self.prefix,
                self.next_id.fetch_add(1, Ordering::Relaxed)
            );
            self.events.lock().unwrap().push(format!("create->{id}"));
            Box::pin(async move { Ok(id) })
        }

        fn create_context_with_system_root<'a>(
            &'a self,
            system: &'a str,
            _tools: &'a [ToolSpec],
        ) -> BoxFuture<'a, Result<Option<String>, Error>> {
            let id = format!(
                "{}-root-{}",
                self.prefix,
                self.next_id.fetch_add(1, Ordering::Relaxed)
            );
            self.events
                .lock()
                .unwrap()
                .push(format!("sys_root({system})->{id}"));
            Box::pin(async move { Ok(Some(id)) })
        }

        fn drop_context<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
            self.events.lock().unwrap().push(format!("drop({id})"));
            Box::pin(async { Ok(()) })
        }

        fn pin_context<'a>(
            &'a self,
            _id: &'a str,
            _ttl: Duration,
        ) -> BoxFuture<'a, Result<(), Error>> {
            Box::pin(async { Ok(()) })
        }

        fn hint_tool_wait<'a>(
            &'a self,
            _id: &'a str,
            _eta: Duration,
        ) -> BoxFuture<'a, Result<(), Error>> {
            Box::pin(async { Ok(()) })
        }

        fn snapshot_context(&self, id: &str) -> Option<ContextSnapshot> {
            Some(ContextSnapshot {
                server_ctx_id: format!("srv-{id}"),
                engine_epoch_id: "ep1".into(),
                known_messages: 2,
                system_tools_sha256: crate::system_tools_digest("sys", &[]),
            })
        }

        fn seed_context(
            &self,
            id: &str,
            snapshot: ContextSnapshot,
            _system: String,
            _tools: Vec<ToolSpec>,
            _sent: Vec<Message>,
        ) {
            self.events
                .lock()
                .unwrap()
                .push(format!("seed({id},{})", snapshot.server_ctx_id));
        }
    }

    impl LlmProvider for RichContextRoute {
        fn stream(&self, request: Request) -> BoxStream<'static, Result<Event, Error>> {
            self.events
                .lock()
                .unwrap()
                .push(format!("stream({:?})", request.context_id));
            Box::pin(stream::iter(vec![Ok(Event::Done {
                reason: StopReason::EndTurn,
                blocks: vec![Block::Text { text: "ok".into() }],
            })]))
        }

        fn control(&self) -> Option<&dyn SessionControl> {
            Some(self)
        }
    }

    let primary = RichContextRoute::new("pri");
    let backup = RichContextRoute::new("bak");
    let fp = FallbackProvider::new(
        NamedProvider::new("oasp/primary", primary.clone()),
        vec![NamedProvider::new("oasp/backup", backup.clone())],
    );
    let ctrl = fp.control().unwrap();

    // System-root warmup selects primary non-cooled route and streams directly onto it.
    let child = ctrl
        .create_context_with_system_root("sys-child", &[])
        .await
        .unwrap()
        .expect("logical child id");
    let mut req = dummy_request();
    req.context_id = Some(child.clone());
    let _: Vec<_> = fp.stream(req).collect().await;
    ctrl.drop_context(&child).await.unwrap();

    // Deferred seed on freshly created logical context applies when primary materializes.
    let resumed = ctrl.create_context(None).await.unwrap();
    let snap = ContextSnapshot {
        server_ctx_id: "srv-prev".into(),
        engine_epoch_id: "ep1".into(),
        known_messages: 2,
        system_tools_sha256: crate::system_tools_digest("sys", &[]),
    };
    ctrl.seed_context(&resumed, snap, "sys".into(), Vec::new(), Vec::new());
    let mut req2 = dummy_request();
    req2.context_id = Some(resumed.clone());
    let _: Vec<_> = fp.stream(req2).collect().await;
    assert_eq!(
        ctrl.snapshot_context(&resumed),
        Some(ContextSnapshot {
            server_ctx_id: "srv-pri-2".into(),
            engine_epoch_id: "ep1".into(),
            known_messages: 2,
            system_tools_sha256: crate::system_tools_digest("sys", &[]),
        })
    );
    ctrl.drop_context(&resumed).await.unwrap();

    assert_eq!(
        *primary.events.lock().unwrap(),
        vec![
            "sys_root(sys-child)->pri-root-1",
            "stream(Some(\"pri-root-1\"))",
            "drop(pri-root-1)",
            "create->pri-2",
            "seed(pri-2,srv-prev)",
            "stream(Some(\"pri-2\"))",
            "drop(pri-2)",
        ]
    );
    assert!(backup.events.lock().unwrap().is_empty());

    // Healthy non-OASP primary + OASP backup must NOT eagerly warm the cold backup.
    let cold_backup = RichContextRoute::new("cold");
    let http_plus_oasp = FallbackProvider::new(
        NamedProvider::new(
            "http/primary",
            Arc::new(StaticStreamProvider {
                items: vec![Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text { text: "ok".into() }],
                })],
            }),
        ),
        vec![NamedProvider::new("oasp/backup", cold_backup.clone())],
    );
    let mixed_ctrl = http_plus_oasp.control().unwrap();
    assert_eq!(
        mixed_ctrl
            .create_context_with_system_root("sys-child", &[])
            .await
            .unwrap(),
        None
    );
    assert!(
        cold_backup.events.lock().unwrap().is_empty(),
        "healthy non-OASP primary must keep backup system-root warmup lazy"
    );

    // Failover to an OASP backup must NOT apply primary-bound pending_seed or
    // export the backup's ctx_id as the primary snapshot.
    let failover_backup = RichContextRoute::new("fb");
    let failing_primary = FallbackProvider::new(
        NamedProvider::new(
            "http/down",
            Arc::new(StaticStreamProvider {
                items: vec![Err(Error::Http {
                    status: 503,
                    message: "down".into(),
                })],
            }),
        ),
        vec![NamedProvider::new("oasp/backup", failover_backup.clone())],
    );
    let fb_ctrl = failing_primary.control().unwrap();
    let fb_ctx = fb_ctrl.create_context(None).await.unwrap();
    fb_ctrl.seed_context(
        &fb_ctx,
        ContextSnapshot {
            server_ctx_id: "srv-primary-only".into(),
            engine_epoch_id: "ep1".into(),
            known_messages: 2,
            system_tools_sha256: crate::system_tools_digest("sys", &[]),
        },
        "sys".into(),
        Vec::new(),
        Vec::new(),
    );
    let mut req3 = dummy_request();
    req3.context_id = Some(fb_ctx.clone());
    let _: Vec<_> = failing_primary.stream(req3).collect().await;
    assert_eq!(fb_ctrl.snapshot_context(&fb_ctx), None);
    assert_eq!(
        *failover_backup.events.lock().unwrap(),
        vec!["create->fb-1", "stream(Some(\"fb-1\"))"]
    );
}

struct FlakyDropRoute {
    next_id: AtomicU64,
    fail_first_drops: AtomicU64,
    dropped: Mutex<Vec<String>>,
    drop_attempts: AtomicU64,
}

impl FlakyDropRoute {
    fn new(fail_first_drops: u64) -> Arc<Self> {
        Arc::new(Self {
            next_id: AtomicU64::new(0),
            fail_first_drops: AtomicU64::new(fail_first_drops),
            dropped: Mutex::new(Vec::new()),
            drop_attempts: AtomicU64::new(0),
        })
    }
}

impl LlmProvider for FlakyDropRoute {
    fn stream(&self, _request: Request) -> BoxStream<'static, Result<Event, Error>> {
        Box::pin(futures::stream::iter(vec![Ok(Event::Done {
            reason: StopReason::EndTurn,
            blocks: vec![Block::Text { text: "ok".into() }],
        })]))
    }

    fn control(&self) -> Option<&dyn SessionControl> {
        Some(self)
    }
}

impl SessionControl for FlakyDropRoute {
    fn create_context<'a>(
        &'a self,
        _parent: Option<&'a str>,
    ) -> BoxFuture<'a, Result<String, Error>> {
        Box::pin(async move {
            let n = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
            Ok(format!("flaky-{n}"))
        })
    }

    fn create_context_with_system_root<'a>(
        &'a self,
        _system: &'a str,
        _tools: &'a [ToolSpec],
    ) -> BoxFuture<'a, Result<Option<String>, Error>> {
        Box::pin(async move {
            let n = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
            Ok(Some(format!("flaky-root-{n}")))
        })
    }

    fn drop_context<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        let id = id.to_string();
        Box::pin(async move {
            let attempt = self.drop_attempts.fetch_add(1, Ordering::Relaxed);
            if attempt < self.fail_first_drops.load(Ordering::Relaxed) {
                return Err(Error::Http {
                    status: 503,
                    message: "transient drop failure".into(),
                });
            }
            self.dropped.lock().unwrap().push(id);
            Ok(())
        })
    }

    fn pin_context<'a>(&'a self, _id: &'a str, _ttl: Duration) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async { Ok(()) })
    }

    fn hint_tool_wait<'a>(
        &'a self,
        _id: &'a str,
        _eta: Duration,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn eviction_retries_transient_drop_and_tracks_persistent_failures() {
    // Transient single failure should succeed on retry #2 with 0 recorded failures.
    let transient = FlakyDropRoute::new(1);
    let fp = FallbackProvider::new(
        NamedProvider::new("oasp/transient", transient.clone()),
        vec![],
    );
    let ctrl = fp.control().unwrap();
    for _ in 0..=MAX_FALLBACK_CONTEXTS {
        ctrl.create_context_with_system_root("sys", &[])
            .await
            .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while transient.dropped.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("evicted context should be dropped after retry");
    assert_eq!(*transient.dropped.lock().unwrap(), vec!["flaky-root-1"]);
    assert_eq!(transient.drop_attempts.load(Ordering::Relaxed), 2);
    assert_eq!(fp.eviction_drop_failures(), 0);

    // Persistent failure exceeds bounded retries and increments eviction_drop_failures.
    let persistent = FlakyDropRoute::new(u64::MAX);
    let fp_fail = FallbackProvider::new(
        NamedProvider::new("oasp/persistent", persistent.clone()),
        vec![],
    );
    let ctrl_fail = fp_fail.control().unwrap();
    for _ in 0..=MAX_FALLBACK_CONTEXTS {
        ctrl_fail
            .create_context_with_system_root("sys", &[])
            .await
            .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while fp_fail.eviction_drop_failures() == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("persistent eviction failure should be recorded");
    assert_eq!(
        persistent.drop_attempts.load(Ordering::Relaxed),
        EVICTION_DROP_MAX_ATTEMPTS as u64
    );
    assert_eq!(fp_fail.eviction_drop_failures(), 1);
}

#[test]
fn eviction_cleans_up_remote_contexts_even_without_tokio_runtime() {
    let route = FlakyDropRoute::new(0);
    let fp = FallbackProvider::new(NamedProvider::new("oasp/non-tokio", route.clone()), vec![]);
    let ctrl = fp.control().unwrap();
    futures::executor::block_on(async {
        for _ in 0..=MAX_FALLBACK_CONTEXTS {
            ctrl.create_context_with_system_root("sys", &[])
                .await
                .unwrap();
        }
    });
    assert_eq!(*route.dropped.lock().unwrap(), vec!["flaky-root-1"]);
    assert_eq!(fp.eviction_drop_failures(), 0);
}

#[tokio::test]
async fn failover_clamps_backup_max_output_tokens_without_capping_primary() {
    struct RecordingProvider {
        seen_max: Arc<Mutex<Vec<u32>>>,
        fail: bool,
    }

    impl LlmProvider for RecordingProvider {
        fn default_max_output_tokens(&self) -> Option<u32> {
            Some(32_768)
        }

        fn stream(&self, req: Request) -> BoxStream<'static, Result<Event, Error>> {
            self.seen_max
                .lock()
                .unwrap()
                .push(req.options.max_output_tokens);
            if self.fail {
                Box::pin(futures::stream::iter(vec![Err(Error::Http {
                    status: 429,
                    message: "rate limited".into(),
                })]))
            } else {
                Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text { text: "ok".into() }],
                })]))
            }
        }
    }

    let make_req = |max_output_tokens: u32| Request {
        options: Options {
            max_output_tokens,
            ..Options::default()
        },
        ..dummy_request()
    };

    // 1. Primary (e.g., Opus 128K) keeps its full limit when healthy; backup cap does not cap primary.
    let primary_ok_seen = Arc::new(Mutex::new(Vec::new()));
    let backup_unused_seen = Arc::new(Mutex::new(Vec::new()));
    let fp_ok = FallbackProvider::new(
        NamedProvider::new(
            "primary/opus",
            Arc::new(RecordingProvider {
                seen_max: primary_ok_seen.clone(),
                fail: false,
            }),
        ),
        vec![
            NamedProvider::new(
                "backup/gemini-flash",
                Arc::new(RecordingProvider {
                    seen_max: backup_unused_seen.clone(),
                    fail: false,
                }),
            )
            .with_max_output_tokens(Some(65_536)),
        ],
    );
    let events: Vec<_> = fp_ok.stream(make_req(128_000)).collect().await;
    assert!(events.iter().all(Result::is_ok));
    assert_eq!(*primary_ok_seen.lock().unwrap(), vec![128_000]);
    assert!(backup_unused_seen.lock().unwrap().is_empty());

    // 2. When primary fails over to backup (and on subsequent cooldown turns), backup clamps to 65_536.
    let primary_fail_seen = Arc::new(Mutex::new(Vec::new()));
    let backup_seen = Arc::new(Mutex::new(Vec::new()));
    let fp_fail = FallbackProvider::new(
        NamedProvider::new(
            "primary/opus",
            Arc::new(RecordingProvider {
                seen_max: primary_fail_seen.clone(),
                fail: true,
            }),
        ),
        vec![
            NamedProvider::new(
                "backup/gemini-flash",
                Arc::new(RecordingProvider {
                    seen_max: backup_seen.clone(),
                    fail: false,
                }),
            )
            .with_max_output_tokens(Some(65_536)),
        ],
    );
    let ev1: Vec<_> = fp_fail.stream(make_req(128_000)).collect().await;
    assert!(ev1.iter().all(Result::is_ok));
    // Second call hits backup first while primary is on cooldown — still clamped to 65_536.
    let ev2: Vec<_> = fp_fail.stream(make_req(128_000)).collect().await;
    assert!(ev2.iter().all(Result::is_ok));
    // Smaller request below backup limit passes through unchanged; an unset request takes the scaled default.
    let ev3: Vec<_> = fp_fail.stream(make_req(16_384)).collect().await;
    assert!(ev3.iter().all(Result::is_ok));
    let ev4: Vec<_> = fp_fail.stream(make_req(0)).collect().await;
    assert!(ev4.iter().all(Result::is_ok));
    assert_eq!(*primary_fail_seen.lock().unwrap(), vec![128_000]);
    assert_eq!(
        *backup_seen.lock().unwrap(),
        vec![65_536, 65_536, 16_384, 32_768]
    );

    // 3. When request omits max_output_tokens, a small-output backup
    //    (e.g. Claude 3 Haiku 4096) still clamps it down to 4096.
    let haiku_seen = Arc::new(Mutex::new(Vec::new()));
    let fp_haiku = FallbackProvider::new(
        NamedProvider::new(
            "primary/fail",
            Arc::new(RecordingProvider {
                seen_max: Arc::new(Mutex::new(Vec::new())),
                fail: true,
            }),
        ),
        vec![
            NamedProvider::new(
                "backup/haiku3",
                Arc::new(RecordingProvider {
                    seen_max: haiku_seen.clone(),
                    fail: false,
                }),
            )
            .with_max_output_tokens(Some(4_096)),
        ],
    );
    let ev5: Vec<_> = fp_haiku.stream(make_req(0)).collect().await;
    assert!(ev5.iter().all(Result::is_ok));
    assert_eq!(*haiku_seen.lock().unwrap(), vec![4_096]);
}
