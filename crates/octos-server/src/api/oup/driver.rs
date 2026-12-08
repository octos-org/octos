//! Unified WebSocket and stdio OUP connection driver, frame parser, and command dispatcher.

use super::*;

/// #924 BLOCK 5 — outcome of the WS upgrade Origin gate.
///
/// CORS doesn't apply to WS handshakes, so without this gate a browser
/// tab on any origin could open the socket as long as it has a valid
/// token. Non-browser clients (TUI, gateway, scripts, server-to-server)
/// typically omit the Origin header — allow that. Some server-to-server
/// clients send the header with an empty value (`Origin: `); treat
/// present-but-empty as absent and allow. A header with non-ASCII
/// bytes (`to_str().is_err()`) still rejects — that is malformed input,
/// not the same as omitting the header.
///
/// PR #929: the bare `<base_domain>` host (the canonical landing URL,
/// e.g. `https://ocean.ominix.io/chat`) is also allowed when the request
/// is authenticated. See `decide_ws_origin_gate` for the rationale.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum WsOriginDecision {
    Allow,
    RejectDisallowed { origin: String },
    RejectMalformed,
}

pub(super) fn decide_ws_origin_gate(
    headers: &HeaderMap,
    base_domain: Option<&str>,
    appui_allowed_origins: &[String],
    is_authenticated: bool,
) -> WsOriginDecision {
    let Some(origin) = headers.get(axum::http::header::ORIGIN) else {
        return WsOriginDecision::Allow;
    };
    match origin.to_str() {
        Ok(origin_str) if origin_str.trim().is_empty() => WsOriginDecision::Allow,
        Ok(origin_str) => {
            let allowed =
                crate::api::router::browser_origin_allowlist(base_domain, appui_allowed_origins);
            if allowed.iter().any(|s| s == origin_str) {
                return WsOriginDecision::Allow;
            }
            // Per-tenant browser origins: `https://<tenant>.<base_domain>`.
            // Hosted multi-tenant minis route by subdomain (dspfac.<base>,
            // alice.<base>, ...) and the static CORS allowlist only covers
            // app./admin./api. — adding every tenant up front isn't
            // feasible. Accept any single-label subdomain of the configured
            // base_domain so per-tenant browsers can open the WS. Tenants
            // are sandboxed at the auth layer; the Origin gate is the
            // cross-site protection (rejecting `evil.com` browser tabs).
            if let Some(base) = base_domain {
                if let Some(host) = origin_str.strip_prefix("https://") {
                    let expected_suffix = format!(".{base}");
                    if let Some(tenant) = host.strip_suffix(&expected_suffix) {
                        // Single label only: non-empty, no dots, no port.
                        if !tenant.is_empty() && !tenant.contains('.') && !tenant.contains(':') {
                            return WsOriginDecision::Allow;
                        }
                    }
                    // PR #929 bug-fix: the bare `<base_domain>` is the
                    // canonical landing URL (`https://ocean.ominix.io/chat`,
                    // `https://crew.ominix.io/chat`). The pre-fix gate only
                    // accepted `<tenant>.<base>` subdomains, so users hitting
                    // the bare host got HTTP 403 "disallowed origin" on the
                    // WS upgrade. Allow `https://<base>` (no subdomain, no
                    // port) ONLY when the request is already authenticated —
                    // unauthenticated deployments rely on the Origin gate as
                    // their sole CSRF protection and must keep the strict
                    // tenant-subdomain rule.
                    if is_authenticated && host == base {
                        return WsOriginDecision::Allow;
                    }
                }
            }
            WsOriginDecision::RejectDisallowed {
                origin: origin_str.to_string(),
            }
        }
        Err(_) => WsOriginDecision::RejectMalformed,
    }
}

/// `octos serve --host-managed`: the WS upgrade Origin gate.
///
/// Only the host's configured origins are trusted (no legacy, development or
/// per-tenant entries). A browser always sends `Origin` on a WebSocket
/// handshake, so an upgrade carrying the browser-only `Sec-Fetch-*` headers
/// WITHOUT `Origin` is refused; a non-browser client (the host itself, a
/// terminal UI) sends neither and is admitted to the token check.
///
/// Origin is only a guard against other web pages driving a browser that
/// holds a token. It is not authentication: any local process can send any
/// Origin. The token is the control.
pub(super) fn decide_host_managed_ws_origin_gate(
    headers: &HeaderMap,
    state: &AppState,
) -> WsOriginDecision {
    let origin = headers
        .get(axum::http::header::ORIGIN)
        .map(|value| value.to_str().map(str::trim));
    match origin {
        Some(Err(_)) => WsOriginDecision::RejectMalformed,
        Some(Ok(origin)) if !origin.is_empty() => {
            if state
                .appui_allowed_origins
                .iter()
                .any(|allowed| allowed == origin)
            {
                WsOriginDecision::Allow
            } else {
                WsOriginDecision::RejectDisallowed {
                    origin: origin.to_owned(),
                }
            }
        }
        _ => {
            let browser = ["sec-fetch-mode", "sec-fetch-site", "sec-fetch-dest"]
                .iter()
                .any(|name| headers.contains_key(*name));
            if browser {
                WsOriginDecision::RejectDisallowed {
                    origin: String::new(),
                }
            } else {
                WsOriginDecision::Allow
            }
        }
    }
}

pub(super) fn decide_ui_ws_origin_gate(
    headers: &HeaderMap,
    state: &AppState,
    is_authenticated: bool,
) -> WsOriginDecision {
    if state.host_managed.is_some() {
        return decide_host_managed_ws_origin_gate(headers, state);
    }
    decide_ws_origin_gate(
        headers,
        state.base_domain.as_deref(),
        &state.appui_allowed_origins,
        is_authenticated,
    )
}

pub(super) fn decide_session_ingress_ws_origin_gate(
    headers: &HeaderMap,
    state: &AppState,
) -> WsOriginDecision {
    // The work secret authenticates and scopes the session independently.
    // It does not replace the browser Origin gate.
    if state.host_managed.is_some() {
        return decide_host_managed_ws_origin_gate(headers, state);
    }
    decide_ws_origin_gate(
        headers,
        state.base_domain.as_deref(),
        &state.appui_allowed_origins,
        true,
    )
}

/// GET /api/ui-protocol/ws — JSON-RPC over WebSocket for UI Protocol v1.
pub async fn ws_handler(
    State(state): State<Arc<AppState>>,
    identity: Option<Extension<AuthIdentity>>,
    browser_credential: Option<Extension<crate::api::router::BrowserCredential>>,
    headers: HeaderMap,
    uri: Uri,
    ws: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
) -> Response {
    // #923.3 + #924 BLOCK 5: gate the upgrade on Origin. See
    // `decide_ws_origin_gate` for the full decision table.
    //
    // PR #929: pass through whether the request reached the handler with
    // an authenticated identity so the gate can allow the bare
    // `<base_domain>` landing host. The auth middleware runs before this
    // handler, so `identity.is_some()` ⇔ the request carried a valid
    // bearer / OTP session / trusted-proxy `X-Profile-Id`. In no-auth
    // deployments (`has_auth == false` in `router.rs`) `identity` is
    // `None` and the gate falls back to the strict tenant-subdomain rule.
    let is_authenticated = identity.is_some();
    match decide_ui_ws_origin_gate(&headers, &state, is_authenticated) {
        WsOriginDecision::Allow => {}
        WsOriginDecision::RejectDisallowed { origin } => {
            tracing::warn!(
                target: "octos::ui_protocol::ws",
                origin = %origin,
                "rejected WS upgrade from disallowed Origin"
            );
            return (axum::http::StatusCode::FORBIDDEN, "disallowed origin").into_response();
        }
        WsOriginDecision::RejectMalformed => {
            tracing::warn!(
                target: "octos::ui_protocol::ws",
                "rejected WS upgrade: Origin header is not valid ASCII"
            );
            return (axum::http::StatusCode::FORBIDDEN, "invalid origin").into_response();
        }
    }
    let connection_profile_id = identity
        .as_ref()
        .and_then(|Extension(identity)| authenticated_profile_id(identity))
        .map(ToOwned::to_owned);
    // Hosted multi-tenant standalone serve routes by subdomain
    // (`<profile>.<base>.example.com`). Admin tokens authenticate as
    // `AuthIdentity::Admin` so `connection_profile_id` is `None`, but the
    // `Host` header still carries the per-tenant profile. Stash it on the
    // connection so per-session resolution (notably plugin work_dir →
    // file-API root) can pick the right profile data dir even for admin
    // sessions originated from a hosted subdomain.
    let routed_profile_id = crate::api::handlers::routed_profile_id_from_headers(&state, &headers);
    if let (Some(Extension(identity_inner)), Some(profile_id)) =
        (identity.as_ref(), routed_profile_id.as_ref())
    {
        if !crate::api::auth_handlers::is_authorized_for_profile(&state, identity_inner, profile_id)
        {
            tracing::warn!(
                target: "octos::ui_protocol::ws",
                identity = ?identity_inner,
                requested_profile = %profile_id,
                "WS upgrade denied: authenticated identity is not authorized for routed profile"
            );
            return (axum::http::StatusCode::FORBIDDEN, "forbidden").into_response();
        }
    }
    let ws = match ws {
        Ok(ws) => ws,
        Err(rejection) => return rejection.into_response(),
    };
    // A browser that sent its bearer as `octos.bearer.<token>` also offered
    // `octos-ui`; select that so the handshake succeeds without echoing the
    // token entry. Clients that offer no subprotocol are unaffected.
    let ws = ws.protocols([crate::api::router::UI_WS_SUBPROTOCOL]);
    let features = ConnectionUiFeatures::from_headers_and_query(&headers, uri.query());
    // M12 Phase D-1: auxiliary REST→WS dispatchers reuse the same REST
    // handlers in `handlers.rs` for business logic, which means they
    // need the same axum extractor inputs the REST routes received.
    // Snapshot the HeaderMap and AuthIdentity onto the connection so
    // each dispatcher arm can re-build the extractor tuple without a
    // round-trip back through the router. None of the existing dispatch
    // arms read these; only the new aux-REST-to-WS arms do.
    let auth_identity = identity.map(|Extension(identity)| identity);
    #[cfg(unix)]
    let headers = session_instructions::retain_query_auth(headers, uri.query());
    ws.on_upgrade(move |socket| {
        ui_protocol_connection(
            socket,
            state,
            UiProtocolConnectionOptions {
                browser_credential: browser_credential.map(|Extension(value)| value),
                connection_profile_id,
                routed_profile_id,
                features,
                headers,
                identity: auth_identity,
                session_ingress_scope: None,
            },
        )
    })
}

#[derive(Clone)]
pub(crate) struct SessionIngressScope {
    pub(super) session_id: SessionKey,
    pub(super) token: String,
    pub(super) grant_created_at: chrono::DateTime<chrono::Utc>,
}

/// Upgrade a work-secret authenticated socket into the UI Protocol dispatcher.
///
/// The route that calls this function has already validated the token for
/// `session_id`. The dispatcher revalidates on every client text frame and applies
/// a session-scope gate before executing any RPC.
pub(crate) async fn ws_handler_for_session_ingress(
    state: Arc<AppState>,
    session_id: SessionKey,
    grant: octos_agent::bridge::work_secret::WorkSecretGrantRecord,
    token: String,
    headers: HeaderMap,
    uri: Uri,
    ws: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
) -> Response {
    match decide_session_ingress_ws_origin_gate(&headers, &state) {
        WsOriginDecision::Allow => {}
        WsOriginDecision::RejectDisallowed { origin } => {
            tracing::warn!(
                target: "octos::ui_protocol::session_ingress",
                origin = %origin,
                "rejected session ingress WS upgrade from disallowed Origin"
            );
            return (axum::http::StatusCode::FORBIDDEN, "disallowed origin").into_response();
        }
        WsOriginDecision::RejectMalformed => {
            return (axum::http::StatusCode::FORBIDDEN, "invalid origin").into_response();
        }
    }
    let ws = match ws {
        Ok(ws) => ws,
        Err(rejection) => return rejection.into_response(),
    };
    let connection_profile_id = grant
        .profile_id
        .or_else(|| session_id.profile_id().map(ToOwned::to_owned));
    let auth_identity = connection_profile_id.clone().map(|id| AuthIdentity::User {
        id,
        account_created_at: None,
        role: UserRole::User,
    });
    let features = ConnectionUiFeatures::from_headers_and_query(&headers, uri.query());
    let scope = SessionIngressScope {
        session_id,
        token,
        grant_created_at: grant.created_at,
    };
    ws.on_upgrade(move |socket| {
        ui_protocol_connection(
            socket,
            state,
            UiProtocolConnectionOptions {
                browser_credential: None,
                connection_profile_id,
                routed_profile_id: None,
                features,
                headers,
                identity: auth_identity,
                session_ingress_scope: Some(scope),
            },
        )
    })
}

/// Transport-specific connection state carried through the unified OUP
/// command dispatcher so WebSocket and stdio share one 70-arm `UiCommand`
/// match without duplicating handler dispatch.
pub(super) enum OupTransportMode<'a> {
    WebSocket {
        connection_identity: Option<&'a AuthIdentity>,
        browser_credential: Option<&'a crate::api::router::BrowserCredential>,
        connection_profile_id: Option<&'a str>,
        routed_profile_id: Option<&'a str>,
        session_open_profile_id: &'a mut Option<String>,
        connection_is_external: bool,
        external_opened_sessions: &'a mut HashSet<String>,
        session_ingress_scope: Option<&'a SessionIngressScope>,
    },
    Stdio {
        connection_profile_id: &'a mut Option<String>,
    },
}

pub(super) struct OupConnectionDispatchCtx<'a> {
    pub(super) ws: &'a WsConnection,
    pub(super) state: &'a Arc<AppState>,
    pub(super) ledger: &'a Arc<UiProtocolLedger>,
    pub(super) contracts: &'a Arc<UiProtocolContractStores>,
    pub(super) active_turns: &'a SharedActiveTurns,
    pub(super) connection_turns: &'a SharedConnectionTurns,
    pub(super) live_forwarders: &'a SharedLiveForwarders,
    pub(super) connection_headers: &'a HeaderMap,
    pub(super) features: ConnectionUiFeatures,
    pub(super) btw_aside_tasks: &'a mut Vec<tokio::task::JoinHandle<()>>,
    pub(super) mode: OupTransportMode<'a>,
}

impl OupConnectionDispatchCtx<'_> {
    pub(super) fn is_ws(&self) -> bool {
        matches!(self.mode, OupTransportMode::WebSocket { .. })
    }

    pub(super) fn connection_profile_id(&self) -> Option<&str> {
        match &self.mode {
            OupTransportMode::WebSocket {
                connection_profile_id,
                ..
            } => *connection_profile_id,
            OupTransportMode::Stdio {
                connection_profile_id,
            } => connection_profile_id.as_deref(),
        }
    }

    pub(super) fn pinned_profile_id(&self) -> Option<&str> {
        match &self.mode {
            OupTransportMode::WebSocket {
                connection_profile_id,
                ..
            } => *connection_profile_id,
            OupTransportMode::Stdio { .. } => None,
        }
    }

    pub(super) fn routed_profile_id(&self) -> Option<&str> {
        match &self.mode {
            OupTransportMode::WebSocket {
                routed_profile_id, ..
            } => *routed_profile_id,
            OupTransportMode::Stdio { .. } => None,
        }
    }

    /// Authenticated tenant gate passed to permission/router/commit handlers.
    /// Stdio is a local single-user transport with no authenticated tenant
    /// scope, so `tenant_gate_profile_id` is `None` while `fallback_profile_id`
    /// carries the last opened profile for resolution.
    pub(super) fn tenant_gate_profile_id(&self) -> Option<&str> {
        match &self.mode {
            OupTransportMode::WebSocket {
                connection_profile_id,
                ..
            } => *connection_profile_id,
            OupTransportMode::Stdio { .. } => None,
        }
    }

    pub(super) fn fallback_profile_id(&self) -> Option<&str> {
        match &self.mode {
            OupTransportMode::WebSocket {
                routed_profile_id, ..
            } => *routed_profile_id,
            OupTransportMode::Stdio {
                connection_profile_id,
            } => connection_profile_id.as_deref(),
        }
    }

    pub(super) fn turn_commit_fallback_profile_id(&self) -> Option<&str> {
        match &self.mode {
            OupTransportMode::WebSocket {
                routed_profile_id,
                session_open_profile_id,
                ..
            } => routed_profile_id.or(session_open_profile_id.as_deref()),
            OupTransportMode::Stdio {
                connection_profile_id,
            } => connection_profile_id.as_deref(),
        }
    }

    pub(super) fn turn_commit_actor(&self) -> &'static str {
        match &self.mode {
            OupTransportMode::WebSocket {
                connection_identity,
                ..
            } => {
                if connection_identity.is_some() {
                    "ws"
                } else {
                    "anonymous"
                }
            }
            OupTransportMode::Stdio { .. } => "stdio",
        }
    }

    pub(super) fn connection_identity(&self) -> Option<&AuthIdentity> {
        match &self.mode {
            OupTransportMode::WebSocket {
                connection_identity,
                ..
            } => *connection_identity,
            OupTransportMode::Stdio { .. } => None,
        }
    }

    pub(super) fn connection_is_external(&self) -> bool {
        match &self.mode {
            OupTransportMode::WebSocket {
                connection_is_external,
                ..
            } => *connection_is_external,
            OupTransportMode::Stdio { .. } => false,
        }
    }

    pub(super) fn external_connection_id(&self) -> Option<ConnectionId> {
        self.connection_is_external()
            .then(|| self.ws.connection_id())
    }
}

#[allow(clippy::too_many_arguments)]
/// Periodic recovery for continuations; ready workflow events are delivered
/// immediately through the orchestrator's ready channel.
pub(super) fn appui_recovery_tick() -> tokio::time::Interval {
    let period = Duration::from_secs(2);
    let first = tokio::time::Instant::now();
    let mut timer = tokio::time::interval_at(first, period);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    timer
}

pub(super) async fn run_connection_housekeeping_tick(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    contracts: &Arc<UiProtocolContractStores>,
    active_turns: &SharedActiveTurns,
    connection_turns: &SharedConnectionTurns,
    _live_forwarders: &SharedLiveForwarders,
    profile_filter: Option<&str>,
    drain_continuations: bool,
    restrict_to_open_sessions: bool,
    features: ConnectionUiFeatures,
    last_session_keepalive: &mut Option<std::time::Instant>,
    last_orchestration: &mut HashMap<SessionKey, SessionOrchestrationEvent>,
) {
    let open_sessions: std::collections::HashSet<SessionKey> = ws.open_wire_ids();
    if appui_keepalive_due(
        last_session_keepalive,
        std::time::Instant::now(),
        appui_session_keepalive_interval(state.session_cache.idle_ttl()),
    ) {
        appui_keep_open_sessions_alive(state, &open_sessions).await;
    }
    if drain_continuations {
        drain_appui_due_master_continuations(
            None,
            ws,
            state,
            ledger,
            contracts,
            active_turns,
            connection_turns,
            profile_filter,
            &open_sessions,
            restrict_to_open_sessions,
            features,
        )
        .await;
    }
    emit_session_orchestration_updates(ws, ledger, active_turns, last_orchestration).await;
}

/// Unified typed `UiCommand` dispatcher shared by both WebSocket
/// (`ui_protocol_connection`) and stdio (`stdio_connection_with_io_policy`).
pub(super) async fn dispatch_ui_command(
    ctx: &mut OupConnectionDispatchCtx<'_>,
    id: String,
    command: UiCommand,
) {
    let ws = ctx.ws;
    let state = ctx.state;
    let ledger = ctx.ledger;
    let contracts = ctx.contracts;
    let active_turns = ctx.active_turns;
    let connection_turns = ctx.connection_turns;
    let live_forwarders = ctx.live_forwarders;
    let connection_headers = ctx.connection_headers;
    let features = ctx.features;
    let is_ws = ctx.is_ws();
    let connection_profile_id = ctx.connection_profile_id().map(ToOwned::to_owned);
    let connection_profile_id = connection_profile_id.as_deref();
    let pinned_profile_id = ctx.pinned_profile_id().map(ToOwned::to_owned);
    let pinned_profile_id = pinned_profile_id.as_deref();
    let routed_profile_id = ctx.routed_profile_id().map(ToOwned::to_owned);
    let routed_profile_id = routed_profile_id.as_deref();
    let tenant_gate_profile_id = ctx.tenant_gate_profile_id().map(ToOwned::to_owned);
    let tenant_gate_profile_id = tenant_gate_profile_id.as_deref();
    let fallback_profile_id = ctx.fallback_profile_id().map(ToOwned::to_owned);
    let fallback_profile_id = fallback_profile_id.as_deref();
    let turn_commit_fallback_profile_id =
        ctx.turn_commit_fallback_profile_id().map(ToOwned::to_owned);
    let turn_commit_fallback_profile_id = turn_commit_fallback_profile_id.as_deref();
    let turn_commit_actor = ctx.turn_commit_actor();
    let connection_identity = ctx.connection_identity();
    let connection_is_external = ctx.connection_is_external();
    let external_connection_id = ctx.external_connection_id();

    if let Err(error) = crate::api::team_revocation::authorize_ui_command(
        state,
        connection_identity,
        connection_profile_id.or(routed_profile_id),
        &command,
    ) {
        let _ = send_rpc_error(ws, Some(id), error);
        return;
    }

    let opened = or_reply!(
        ws,
        id,
        ws.store_for_prompt_response(state, connection_profile_id, ledger, contracts, &command,)
    );
    let ledger = opened.as_ref().map(|store| &store.ledger).unwrap_or(ledger);
    match command {
        UiCommand::ProfileLocalCreate(params) => {
            match create_or_get_local_profile_for_connection(
                state,
                connection_identity,
                connection_is_external,
                ws.session_ingress,
                params,
            ) {
                Ok(result) => {
                    let _ = send_ui_rpc_result(ws, id, UiRpcResult::ProfileLocalCreate(result));
                }
                Err(error) => {
                    let _ = send_rpc_error(ws, Some(id), error);
                }
            }
        }
        UiCommand::SessionExecutionEnvironmentRead(params) => {
            handle_session_execution_environment_read(ws, state, connection_profile_id, id, params)
                .await;
        }
        UiCommand::WorkspaceList(_) => {
            crate::api::workspace_protocol::handle_workspace_list(
                ws,
                state,
                connection_profile_id,
                id,
            )
            .await;
        }
        UiCommand::WorkspaceRegister(params) => {
            crate::api::workspace_protocol::handle_workspace_register(
                ws,
                state,
                connection_profile_id,
                id,
                params,
            )
            .await;
        }
        UiCommand::WorkspaceGet(params) => {
            crate::api::workspace_protocol::handle_workspace_get(
                ws,
                state,
                connection_profile_id,
                id,
                params,
            )
            .await;
        }
        UiCommand::CatalogBootstrap(params) => {
            let busy_sessions = active_turn_sessions(active_turns).await;
            crate::api::workspace_protocol::handle_catalog_bootstrap(
                ws,
                state,
                connection_identity,
                connection_profile_id,
                routed_profile_id,
                connection_is_external,
                id,
                busy_sessions,
                params,
            )
            .await;
        }
        UiCommand::SessionCreate(params) => {
            handle_session_create(
                ws,
                state,
                ledger,
                &contracts.approvals,
                &contracts.user_questions,
                live_forwarders,
                connection_profile_id,
                pinned_profile_id,
                features,
                id,
                params,
            )
            .await;
        }
        UiCommand::SessionChatCreate(params) => {
            handle_session_chat_create(ws, state, connection_profile_id, id, params).await;
        }
        UiCommand::LaunchResolve(params) => {
            if is_ws {
                handle_ws_launch_resolve(ws, state, connection_identity, features, id, params)
                    .await;
            } else {
                // Stdio has no authenticated identity. A prior session/open
                // must not narrow this probe or apply admin-owned sticky rules.
                handle_stdio_launch_resolve(ws, state, connection_profile_id, features, id, params)
                    .await;
            }
        }
        UiCommand::SessionOpen(params) => match &mut ctx.mode {
            OupTransportMode::WebSocket {
                connection_profile_id: ws_profile_id,
                routed_profile_id: ws_routed_profile_id,
                browser_credential: ws_browser_credential,
                session_open_profile_id,
                connection_is_external,
                external_opened_sessions,
                session_ingress_scope,
                ..
            } => {
                if let Some(reference) = params.session_ref.as_deref() {
                    let resolved = crate::api::workspace_registry::resolve_session_ref(
                        state,
                        *ws_profile_id,
                        reference,
                    )
                    .ok()
                    .map(|record| record.session_id);
                    let ingress_allowed = session_ingress_scope.as_ref().is_none_or(|scope| {
                        resolved.as_deref() == Some(scope.session_id.0.as_str())
                    });
                    let external_allowed = !*connection_is_external
                        || resolved
                            .as_ref()
                            .is_some_and(|session| external_opened_sessions.contains(session));
                    if !ingress_allowed || !external_allowed {
                        let _ = send_rpc_error(
                            ws,
                            Some(id),
                            RpcError::permission_denied(
                                "session_ref is outside the session authorized for this connection",
                            )
                            .with_data(json!({ "kind": "external_session_not_opened" })),
                        );
                        return;
                    }
                }
                // gap #2 (codex P2): record the profile this open RESOLVES to so
                // a None-scoped (admin) connection's later turn/start +
                // continuation drain can recover it, committed only on success.
                // For a None connection `handle_session_open` ->
                // `validate_session_scope` resolves
                // `params.profile_id.or(session_id.profile_id())`, so mirror that
                // exactly — do NOT carry the previous session's profile onto a
                // profile-less open (that would mis-bind a session opened under
                // the default/_main runtime to the prior profile). For an
                // authenticated connection this value is unused downstream
                // (connection_profile_id dominates the turn + drain filter); the
                // auth gate stays in handle_session_open.
                let resolved_open_profile = params
                    .profile_id
                    .clone()
                    .or_else(|| params.session_id.profile_id().map(ToOwned::to_owned));
                let opened_ref = params.session_ref.clone();
                let opened_session = params.session_id.0.clone();
                let opened = handle_session_open_with_mode(
                    ws,
                    state,
                    ledger,
                    &contracts.approvals,
                    &contracts.user_questions,
                    live_forwarders,
                    *ws_profile_id,
                    // Frozen at WS upgrade (and at session-ingress upgrade),
                    // never rebound for the life of this connection.
                    *ws_profile_id,
                    features,
                    id,
                    params,
                    session_ingress_scope.is_some(),
                    false,
                )
                .await;
                if opened && *connection_is_external {
                    // Only a successful open lets an external client answer
                    // this session's prompts.
                    external_opened_sessions.insert(opened_session.clone());
                }
                if opened {
                    // codex P2 (re-review): a successful open always resolves to
                    // a concrete runtime — a profile-less default open resolves
                    // to MAIN_PROFILE_ID, not "no profile". Record that concrete
                    // profile so the per-connection drain filter
                    // (`connection.or(routed).or(session_open)`) scopes to this
                    // session's profile instead of degrading to `None` (= ALL
                    // profiles) for an unscoped/admin connection, which would let
                    // it drain unrelated profiles' continuations.
                    let open_prof =
                        resolved_open_profile.unwrap_or_else(|| MAIN_PROFILE_ID.to_owned());
                    browser_view::bind_session_owner(
                        state,
                        *ws_browser_credential,
                        (*ws_routed_profile_id).or(*ws_profile_id),
                        &open_prof,
                        &opened_session,
                        opened_ref.as_deref(),
                    )
                    .await;
                    **session_open_profile_id = Some(open_prof);
                }
            }
            OupTransportMode::Stdio {
                connection_profile_id: stdio_profile_id,
            } => {
                let next_connection_profile_id =
                    stdio_session_open_candidate_profile(&params, stdio_profile_id.as_deref());
                let opened = handle_session_open_with_mode(
                    ws,
                    state,
                    ledger,
                    &contracts.approvals,
                    &contracts.user_questions,
                    live_forwarders,
                    next_connection_profile_id.as_deref(),
                    // NOT pinned: stdio rebinds `connection_profile_id`
                    // after every successful open, so a later open under
                    // another profile retargets this session's turns exactly
                    // as `session_open_profile_id` does on the WS path.
                    None,
                    features,
                    id,
                    params,
                    false,
                    false,
                )
                .await;
                if opened {
                    **stdio_profile_id = next_connection_profile_id;
                }
            }
        },
        UiCommand::TurnStart(params) => {
            let (turn_profile_owned, turn_routed) = if is_ws {
                (
                    connection_profile_id.map(ToOwned::to_owned),
                    routed_profile_id,
                )
            } else {
                (
                    params
                        .session_id
                        .profile_id()
                        .map(ToOwned::to_owned)
                        .or_else(|| connection_profile_id.map(ToOwned::to_owned)),
                    None,
                )
            };
            handle_turn_start(
                ws,
                state,
                ledger,
                contracts,
                active_turns,
                connection_turns,
                turn_profile_owned.as_deref(),
                turn_routed,
                features,
                id,
                params,
            )
            .await;
        }
        UiCommand::TurnInterrupt(params) => {
            handle_turn_interrupt(
                ws,
                state,
                ledger,
                active_turns,
                contracts,
                connection_profile_id,
                id,
                params,
            )
            .await;
        }
        UiCommand::ApprovalRespond(params) => {
            // The stdio peer is the process owner, never external.
            SessionTurnService::new(state, ledger)
                .handle_approval_respond(
                    ws,
                    contracts,
                    connection_profile_id,
                    routed_profile_id,
                    id,
                    params,
                )
                .await;
        }
        UiCommand::ApprovalScopesList(params) => {
            handle_approval_scopes_list(ws, &contracts.scopes, connection_profile_id, id, params)
                .await;
        }
        UiCommand::ApprovalScopesRevoke(params) => {
            handle_approval_scopes_revoke(ws, &contracts.scopes, connection_profile_id, id, params)
                .await;
        }
        UiCommand::UserQuestionRespond(params) => {
            let session = params.session_id.clone();
            handle_user_question_respond(
                ws,
                state,
                contracts,
                connection_profile_id,
                external_connection_id,
                id,
                params,
            )
            .await;
            ledger.pending.touch(&session);
        }
        UiCommand::DiffPreviewGet(params) => {
            let store = diff_preview_store(state, contracts.as_ref()).await;
            handle_diff_preview_get(ws, store.as_ref(), connection_profile_id, id, params).await;
        }
        UiCommand::TaskOutputRead(params) => {
            handle_task_output_read(ws, state, connection_profile_id, id, params).await;
        }
        UiCommand::TaskArtifactList(params) => {
            handle_task_artifact_list(ws, state, connection_profile_id, features, id, params).await;
        }
        UiCommand::TaskArtifactRead(params) => {
            handle_task_artifact_read(ws, state, connection_profile_id, features, id, params).await;
        }
        UiCommand::TaskList(params) => {
            handle_task_list(ws, state, connection_profile_id, id, params).await;
        }
        UiCommand::TaskCancel(params) => {
            handle_task_cancel(ws, state, connection_profile_id, id, params).await;
        }
        UiCommand::TaskRestartFromNode(params) => {
            handle_task_restart_from_node(ws, state, connection_profile_id, id, params).await;
        }
        UiCommand::SessionHydrate(params) => {
            handle_session_hydrate(
                ws,
                state,
                ledger,
                &contracts.approvals,
                &contracts.user_questions,
                active_turns,
                connection_profile_id,
                routed_profile_id,
                features,
                id,
                params,
            )
            .await;
        }
        UiCommand::SessionRollback(params) => {
            handle_session_rollback(
                ws,
                state,
                ledger,
                active_turns,
                connection_profile_id,
                routed_profile_id,
                id,
                params,
            )
            .await;
        }
        UiCommand::SessionAppendMessage(params) => {
            rpc_history_append::handle_session_append_message(
                ws,
                state,
                ledger,
                connection_profile_id,
                routed_profile_id,
                id,
                params,
            )
            .await;
        }
        UiCommand::SessionFork(params) => {
            handle_session_fork(
                ws,
                state,
                connection_profile_id,
                routed_profile_id,
                id,
                params,
            )
            .await;
        }
        UiCommand::ThreadGraphGet(params) => {
            handle_thread_graph_get(
                ws,
                state,
                ledger,
                active_turns,
                connection_profile_id,
                routed_profile_id,
                id,
                params,
            )
            .await;
        }
        UiCommand::TurnStateGet(params) => {
            handle_turn_state_get(
                ws,
                state,
                ledger,
                active_turns,
                connection_profile_id,
                routed_profile_id,
                features,
                id,
                params,
            )
            .await;
        }
        UiCommand::SessionBtw(params) => {
            let aside = handle_session_btw(
                ws,
                state,
                ledger,
                active_turns,
                connection_profile_id,
                routed_profile_id,
                id,
                params,
            )
            .await;
            if let Some(task) = aside {
                ctx.btw_aside_tasks.retain(|task| !task.is_finished());
                ctx.btw_aside_tasks.push(task);
            }
        }
        UiCommand::PermissionProfileList(params) => {
            match permission_profile_list_result(
                state,
                params,
                tenant_gate_profile_id,
                fallback_profile_id,
            )
            .await
            {
                Ok(result) => {
                    let _ = send_ui_rpc_result(ws, id, UiRpcResult::PermissionProfileList(result));
                }
                Err(error) => {
                    let _ = send_rpc_error(ws, Some(id), error);
                }
            }
        }
        UiCommand::PermissionProfileSet(params) => {
            match permission_profile_set_result(
                state,
                params,
                tenant_gate_profile_id,
                fallback_profile_id,
            )
            .await
            {
                Ok(result) => {
                    let _ = send_ui_rpc_result(ws, id, UiRpcResult::PermissionProfileSet(result));
                }
                Err(error) => {
                    let _ = send_rpc_error(ws, Some(id), error);
                }
            }
        }
        // -------- M12 Phase D-1 auxiliary REST → WS dispatchers --------
        //
        // Each arm below delegates to the same REST handler in
        // `crates/octos-cli/src/api/handlers.rs` (or
        // `auth_handlers.rs`) that the REST route uses. We rebuild
        // the axum extractor tuple from the snapshotted connection
        // headers + identity, await the handler, and forward the
        // JSON body as the WS RPC result. No business logic is
        // duplicated; the REST endpoints stay unchanged.
        UiCommand::SessionList(params) => {
            handle_session_list(
                ws,
                state,
                connection_headers,
                connection_identity,
                connection_profile_id,
                connection_is_external,
                features,
                id,
                params,
            )
            .await;
        }
        UiCommand::SessionSnapshot(params) => {
            handle_session_snapshot(
                ws,
                state,
                connection_headers,
                connection_identity,
                id,
                params,
            )
            .await;
        }
        UiCommand::SessionMessagesPage(params) => {
            handle_session_messages_page(
                ws,
                state,
                connection_headers,
                connection_identity,
                connection_profile_id,
                id,
                params,
            )
            .await;
        }
        UiCommand::SessionPendingList(params) => {
            handle_session_pending_list(
                ws,
                state,
                ledger,
                contracts,
                connection_profile_id,
                id,
                params,
            );
        }
        UiCommand::SessionStatusGet(params) => {
            handle_session_status_get(
                ws,
                state,
                connection_headers,
                connection_identity,
                connection_profile_id,
                routed_profile_id,
                features,
                id,
                params,
            )
            .await;
        }
        UiCommand::TurnCommitPrepare(params) => {
            turn_commit::respond(
                ws,
                state,
                tenant_gate_profile_id,
                turn_commit_fallback_profile_id,
                turn_commit_actor,
                id,
                turn_commit::Operation::Prepare(params),
            )
            .await;
        }
        UiCommand::TurnCommitApply(params) => {
            turn_commit::respond(
                ws,
                state,
                tenant_gate_profile_id,
                turn_commit_fallback_profile_id,
                turn_commit_actor,
                id,
                turn_commit::Operation::Apply(params),
            )
            .await;
        }
        UiCommand::SessionFilesList(params) => {
            handle_session_files_list(
                ws,
                state,
                connection_headers,
                connection_identity,
                id,
                params,
            )
            .await;
        }
        UiCommand::SessionFilesRead(params) => {
            if let OupTransportMode::WebSocket {
                connection_is_external: true,
                external_opened_sessions,
                ..
            } = &ctx.mode
                && let Err(error) = crate::api::host_managed::external_session_file_read_permitted(
                    external_opened_sessions,
                    &params.session_id,
                )
            {
                let _ = send_rpc_error(ws, Some(id), error);
            } else {
                handle_session_files_read(
                    ws,
                    state,
                    connection_headers,
                    connection_identity,
                    id,
                    params,
                )
                .await;
            }
        }
        UiCommand::SessionTasksList(params) => {
            handle_session_tasks_list(
                ws,
                state,
                connection_headers,
                connection_identity,
                id,
                params,
            )
            .await;
        }
        UiCommand::SessionWorkspaceGet(params) => {
            handle_session_workspace_get(
                ws,
                state,
                connection_headers,
                connection_identity,
                id,
                params,
            )
            .await;
        }
        UiCommand::SessionTitleSet(params) => {
            handle_session_title_set(
                ws,
                state,
                connection_headers,
                connection_identity,
                id,
                params,
            )
            .await;
        }
        UiCommand::SessionDelete(params) => {
            handle_session_delete(
                ws,
                state,
                connection_headers,
                connection_identity,
                live_forwarders,
                ledger,
                id,
                params,
            )
            .await;
        }
        UiCommand::SystemStatusGet(params) => {
            handle_system_status_get(ws, state, id, params).await;
        }
        UiCommand::ImStatusGet(params) => {
            im_status::handle_im_status_get(ws, state, connection_profile_id, id, params).await;
        }
        UiCommand::ContentList(params) => {
            handle_content_list(
                ws,
                state,
                connection_headers,
                connection_identity,
                is_ws,
                id,
                params,
            )
            .await;
        }
        UiCommand::ContentDelete(params) => {
            handle_content_delete(
                ws,
                state,
                connection_headers,
                connection_identity,
                is_ws,
                id,
                params,
            )
            .await;
        }
        UiCommand::ContentBulkDelete(params) => {
            handle_content_bulk_delete(
                ws,
                state,
                connection_headers,
                connection_identity,
                is_ws,
                id,
                params,
            )
            .await;
        }
        UiCommand::MemoryOverview(params) => {
            handle_memory_overview(
                ws,
                state,
                connection_headers,
                connection_identity,
                is_ws,
                id,
                params,
            )
            .await;
        }
        UiCommand::MemoryEntity(params) => {
            handle_memory_entity(
                ws,
                state,
                connection_headers,
                connection_identity,
                is_ws,
                id,
                params,
            )
            .await;
        }
        UiCommand::MemorySearch(params) => {
            handle_memory_search(
                ws,
                state,
                connection_headers,
                connection_identity,
                is_ws,
                id,
                params,
            )
            .await;
        }
        UiCommand::MemoryLoad(params) => {
            handle_memory_load(
                ws,
                state,
                connection_headers,
                connection_identity,
                is_ws,
                id,
                params,
            )
            .await;
        }
        UiCommand::MemoryRequest(params) => {
            handle_memory_request(
                ws,
                state,
                connection_headers,
                connection_identity,
                is_ws,
                id,
                params,
            )
            .await;
        }
        UiCommand::MemoryPromote(params) => {
            handle_memory_promote(
                ws,
                state,
                connection_headers,
                connection_identity,
                is_ws,
                id,
                params,
            )
            .await;
        }
        UiCommand::MemoryEntries(params) => {
            handle_memory_entries(
                ws,
                state,
                connection_headers,
                connection_identity,
                is_ws,
                id,
                params,
            )
            .await;
        }
        UiCommand::MemoryEdit(params) => {
            handle_memory_edit(
                ws,
                state,
                connection_headers,
                connection_identity,
                is_ws,
                id,
                params,
            )
            .await;
        }
        command @ (UiCommand::MemoryRecords(_)
        | UiCommand::MemoryRecordSources(_)
        | UiCommand::MemoryRecordDelete(_)) => {
            memory_records::handle(
                ws,
                state,
                connection_headers,
                connection_identity,
                is_ws,
                id,
                command,
            )
            .await;
        }
        UiCommand::MemoryDelete(params) => {
            handle_memory_delete(
                ws,
                state,
                connection_headers,
                connection_identity,
                is_ws,
                id,
                params,
            )
            .await;
        }
        UiCommand::MemoryIngest(params) => {
            handle_memory_ingest(
                ws,
                state,
                connection_headers,
                connection_identity,
                is_ws,
                id,
                params,
            )
            .await;
        }
        command @ (UiCommand::CronCreate(_)
        | UiCommand::CronUpdate(_)
        | UiCommand::CronRunNow(_)
        | UiCommand::CronRuns(_)) => {
            if is_ws {
                handle_cron_configuration(
                    ws,
                    state,
                    connection_headers,
                    connection_identity,
                    true,
                    id,
                    command,
                    features.cron_management,
                )
                .await;
            } else {
                let _ = send_rpc_error(ws, Some(id), auth_unavailable_error(command.method()));
            }
        }
        UiCommand::CronDelete(params) => {
            handle_cron_delete(
                ws,
                state,
                connection_headers,
                connection_identity,
                is_ws,
                id,
                params,
            )
            .await;
        }
        UiCommand::CronList(params) => {
            handle_cron_list(
                ws,
                state,
                connection_headers,
                connection_identity,
                is_ws,
                id,
                params,
            )
            .await;
        }
        UiCommand::CronToggle(params) => {
            handle_cron_toggle(
                ws,
                state,
                connection_headers,
                connection_identity,
                is_ws,
                id,
                params,
            )
            .await;
        }
        UiCommand::RouterSetMode(params) => {
            // stdio is a local single-user transport with no authenticated
            // tenant scope, so `tenant_gate_profile_id` is `None` (no
            // cross-tenant enforcement); `fallback_profile_id` remains the
            // resolution fallback. Only the hosted WS path, which carries an
            // authenticated `connection_profile_id`, enforces the tenant gate.
            handle_router_set_mode(
                ws,
                state,
                tenant_gate_profile_id,
                fallback_profile_id,
                id,
                params,
            )
            .await;
        }
        UiCommand::RouterGetMetrics(params) => {
            handle_router_get_metrics(
                ws,
                state,
                tenant_gate_profile_id,
                fallback_profile_id,
                id,
                params,
            )
            .await;
        }
        UiCommand::SmartHomeStatusGet(params) => {
            handle_smart_home_status_get(
                ws,
                state,
                connection_headers,
                connection_identity,
                is_ws,
                id,
                params,
            )
            .await;
        }
        UiCommand::SmartHomeDeviceList(params) => {
            handle_smart_home_device_list(
                ws,
                state,
                connection_headers,
                connection_identity,
                is_ws,
                id,
                params,
            )
            .await;
        }
        UiCommand::SmartHomeDeviceCommand(params) => {
            handle_smart_home_device_command(
                ws,
                state,
                connection_headers,
                connection_identity,
                is_ws,
                id,
                params,
            )
            .await;
        }
        UiCommand::SmartHomeCameraStreamStart(params) => {
            handle_smart_home_camera_stream_start(
                ws,
                state,
                connection_headers,
                connection_identity,
                is_ws,
                id,
                params,
            )
            .await;
        }
        UiCommand::SmartHomeCameraStreamStop(params) => {
            handle_smart_home_camera_stream_stop(
                ws,
                state,
                connection_headers,
                connection_identity,
                is_ws,
                id,
                params,
            )
            .await;
        }
    }
}

pub(super) struct UiProtocolConnectionOptions {
    pub(super) browser_credential: Option<crate::api::router::BrowserCredential>,
    pub(super) connection_profile_id: Option<String>,
    pub(super) routed_profile_id: Option<String>,
    pub(super) features: ConnectionUiFeatures,
    pub(super) headers: HeaderMap,
    pub(super) identity: Option<AuthIdentity>,
    pub(super) session_ingress_scope: Option<SessionIngressScope>,
}

pub(super) async fn ui_protocol_connection(
    socket: WebSocket,
    state: Arc<AppState>,
    options: UiProtocolConnectionOptions,
) {
    let UiProtocolConnectionOptions {
        browser_credential,
        connection_profile_id,
        routed_profile_id,
        mut features,
        headers: connection_headers,
        identity: connection_identity,
        session_ingress_scope,
    } = options;
    // Count the negotiated mode once for this successfully upgraded UI
    // Protocol connection. Later client_hello renegotiation does not create a
    // second connection and therefore must not increment this counter again.
    record_ui_protocol_connection_mode(features, "ws");
    // `octos serve --host-managed`: anything but the host token (including a
    // work-secret session-ingress connection) is an external client.
    let connection_is_external =
        crate::api::host_managed::is_external(&state, connection_identity.as_ref());
    // Sessions this external connection opened; it answers prompts only there.
    let mut external_opened_sessions: HashSet<String> = HashSet::new();
    // Turn ownership is NOT tracked here by turn id (ids are client-chosen):
    // the active-turn registry and each pending approval or question record
    // the owning connection, and the handlers check it (UPCR-2026-036).
    let (ws_sink, mut ws_rx) = socket.split();
    // Decouple the network sink from request handlers via a bounded channel
    // and a dedicated drainer task. No handler ever holds a lock across an
    // await on the socket — that fixes the slow-client wedge.
    let (writer_tx, writer_rx) = mpsc::channel::<WsMessage>(WS_WRITER_CHANNEL_CAPACITY);
    let (frames, frame_rx) = tokio::sync::watch::channel(None);
    let browser_authenticated = matches!(
        &connection_identity,
        Some(AuthIdentity::Admin)
            | Some(AuthIdentity::User {
                account_created_at: Some(_),
                ..
            })
    ) && browser_credential.is_some()
        && !connection_is_external
        && session_ingress_scope.is_none();
    features.browser_view &= browser_authenticated;
    features.browser_handoff &= browser_authenticated && features.browser_view;
    features.browser_effects &= browser_authenticated && features.browser_handoff;
    features.browser_agent_input &= browser_authenticated && features.browser_handoff;
    // A socket opened with a user session bearer lives only as long as that
    // session: logout, revocation, expiry or account deletion closes it.
    let user_session_credential = browser_credential
        .clone()
        .filter(|_| matches!(&connection_identity, Some(AuthIdentity::User { .. })));
    let mut browser_connection = browser_view::BrowserConnection::new(
        browser_credential.filter(|_| browser_authenticated),
        routed_profile_id
            .clone()
            .or_else(|| connection_profile_id.clone()),
        frames,
    );
    let mut writer_handle = tokio::spawn(writer::run(ws_sink, writer_rx, frame_rx));
    let mut ws = WsConnection {
        browser_authenticated,
        session_ingress: session_ingress_scope.is_some(),
        notification_identity: connection_identity
            .clone()
            .filter(|_| state.host_managed.is_none() && session_ingress_scope.is_none()),
        ..WsConnection::new_with_runtime(writer_tx, state.server_runtime().clone())
    };
    features.notification_access = ws.notification_identity.is_some();
    features.job_control_access =
        connection_identity.is_some() && !connection_is_external && session_ingress_scope.is_none();
    features.spend_access =
        spend_rpc::settings_owner(&ws, &state, &connection_headers, None).is_ok();
    ws.snapshot_owner =
        crate::api::snapshot_sharing::connection_owner(&state, ws.notification_identity.as_ref())
            .map(Arc::new);
    features.snapshot_sharing = ws.snapshot_owner.is_some();
    features.team_workspaces = crate::api::team_auth::available(
        &state,
        ws.notification_identity.is_some(),
        connection_is_external,
        ws.session_ingress,
        features.stdio_transport,
    );
    ws.set_external(connection_is_external);
    if !ws.server_owns_turns() {
        features.chat_connector_consent = false;
        features.mcp_text = false;
    }
    features.local_model_operator = matches!(connection_identity, Some(AuthIdentity::Admin))
        && connection_profile_id.is_none()
        && routed_profile_id.is_none()
        && session_ingress_scope.is_none();
    let is_direct_admin = !connection_is_external
        && session_ingress_scope.is_none()
        && is_authenticated_admin_identity(&state, connection_identity.as_ref());
    features.admin_llm_operator = is_direct_admin;
    features.admin_onboarding = is_direct_admin && supports_admin_local_onboarding(&state);
    if connection_is_external {
        features.session_workspace_cwd = false;
    }
    // Codex #1336 round-2 BLOCKER 1: seed the per-connection feature
    // snapshot from the negotiated `features` so direct-sends apply
    // the same capability filter the broadcast forwarder uses BEFORE
    // any RPC traffic. `handle_client_hello_rpc` updates the snapshot
    // again when the client re-negotiates after the handshake.
    ws.update_live_features(features);
    let active_turns = state.server_runtime().active_turns.clone();
    let connection_turns: SharedConnectionTurns = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    let live_forwarders: SharedLiveForwarders = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    let contracts = state.server_runtime().contracts.clone();
    let mut ingress_revoked = false;
    let ledger = event_ledger(&state).await;
    let turn_profile = connection_profile_id.as_deref().unwrap_or(MAIN_PROFILE_ID);
    let ingress_profile = session_ingress_scope.as_ref().map(|scope| {
        ingress_background_profile(&state, &scope.session_id, connection_profile_id.as_deref())
    });
    if let (Some(scope), Some(profile)) = (session_ingress_scope.as_ref(), ingress_profile.as_ref())
    {
        match bind_ingress_generation(
            &state,
            &contracts,
            &ledger,
            &active_turns,
            scope,
            profile,
            turn_profile,
        )
        .await
        {
            Ok((generation, lifetime)) => {
                ws.ingress_generation = Some(generation);
                ws._ingress_scope_lifetime = Some(lifetime);
            }
            Err((code, reason)) => {
                let _ = close_ws_with_code(&ws, code, reason);
                return;
            }
        }
    }
    // Force lazy init of the diff-preview store on this connection so
    // its disk recovery + write-ahead path is wired up before any
    // approval flow can `upsert_file_mutation`. Subsequent calls reuse
    // the same `Arc`. Without `state.sessions` (headless smoke) this
    // installs the ephemeral RAM-only fallback.
    let _ = diff_preview_store(&state, contracts.as_ref()).await;
    let connection_profile_id = connection_profile_id.as_deref();
    let routed_profile_id = routed_profile_id.as_deref();
    // mini5 soak gap #2: the profile a `session/open` bound this connection to.
    // The WS connection's authenticated `connection_profile_id` is frozen at
    // upgrade time and an admin / unscoped connection (`connection_profile_id ==
    // None`) carries no profile, so a later `turn/start` resolved to `<unset>`
    // and the per-connection continuation drain filtered by `None`. Mirror the
    // stdio handler (`stdio_session_open_candidate_profile` ->
    // `connection_profile_id_owned`): remember the profile a successful
    // `session/open` resolved to and use it as a fallback for both the turn
    // profile and the drain filter. For an authenticated profile-scoped
    // connection this is a no-op (validate_authenticated_session_scope already
    // forces the session to that profile); it only fills the gap left by
    // None-scoped (admin) connections, which are authorized for every profile.
    let mut session_open_profile_id: Option<String> = None;
    // Detached `session/btw` aside tasks spawned by this connection. Aborted
    // at teardown: an aside holds a WsConnection clone (writer sender), so an
    // orphaned one would keep paid provider work running — and hold the stdio
    // writer open past EOF — for up to its 30s timeout after the client left.
    let mut btw_aside_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    // Last-emitted whole-job orchestration status per session (dedup so only
    // changes hit the wire). Drives the client's composer top-border indicator.
    let mut last_orchestration: HashMap<SessionKey, SessionOrchestrationEvent> = HashMap::new();

    // #924 BLOCK 1: wake the read loop the instant a lifecycle/RPC
    // send marks the connection failed. Without this, an idle socket
    // with a failed write side would sit in `ws_rx.next().await`
    // forever — the cleanup path only ran when the next client frame
    // arrived, leaving subscribers and ledger fan-out registered.
    let failed_notify = ws.failed_notify();
    let mut last_session_keepalive: Option<std::time::Instant> = None;
    // #2447: inbound-frame liveness meter, refreshed by every frame the peer
    // sends (the Pongs our binary Pings elicit included). The keepalive tick
    // below closes the connection once it goes stale.
    let mut last_inbound = std::time::Instant::now();
    let mut workflow_ready = default_agent_orchestrator().subscribe_ready();
    let mut team_revocations = state
        .team_workspaces
        .as_ref()
        .map(|t| t.subscribe_revocations());
    let mut appui_continuation_tick = appui_recovery_tick();
    // Frames the housekeeping drain lifted off the socket while an inline
    // dispatch was running. They are replayed through the per-frame path
    // below — draining must never swallow one, or its JSON-RPC id is never
    // answered and a pipelining client hangs (#2447 review).
    let mut drained_frames: std::collections::VecDeque<WsMessage> =
        std::collections::VecDeque::new();

    loop {
        // #924 round-2 BLOCK: close the lost-notify race. `notify_waiters`
        // is only received by `Notified` futures that exist at the time of
        // the call, and it stashes no permit. So we:
        //   1. Bail eagerly if the latch is already set.
        //   2. Construct `notified()` BEFORE the second latch check — this
        //      means any subsequent `mark_failed` either (a) is caught by
        //      the re-check below, or (b) fires `notify_waiters` against
        //      this future, which then resolves when the select polls it.
        //   3. Re-check the latch after creating the future to catch the
        //      "fired between is_failed and notified()" ordering.
        if ws.is_failed() {
            break;
        }
        let notified = failed_notify.notified();
        tokio::pin!(notified);
        if ws.is_failed() {
            break;
        }

        let msg = if let Some(frame) = drained_frames.pop_front() {
            // Replay a frame the housekeeping drain lifted off the socket: it
            // takes the exact per-frame path below, so its id gets answered.
            frame
        } else {
            tokio::select! {
            biased;
            _ = &mut notified => {
                // Latch arm only fires when the connection is failed; no
                // need to re-load — the Notify is private to `mark_failed`.
                break;
            }
            rev_res = async {
                match team_revocations.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                apply_team_revocation_recv(
                    rev_res,
                    &mut team_revocations,
                    &ws,
                    &state,
                    connection_identity.as_ref(),
                    connection_profile_id.or(routed_profile_id).or(session_open_profile_id.as_deref()),
                    (&live_forwarders, &active_turns, &connection_turns, &contracts, &ledger),
                )
                .await;
                continue;
            }
            _ = appui_continuation_tick.tick() => {
                workspace_team_rpc::emit_updates(&ws, &state).await;
                emit_pending_updates(&ws, &state, &ledger);
                // The select is `biased`: this housekeeping arm is polled
                // before the read arm, so frames that queued behind a slow
                // inline dispatch would sit in the kernel buffer while the
                // deadline check below reads a stale meter. Give the read
                // side one non-blocking pass first — queued frames go to
                // `drained_frames` for replay, never dropped.
                let read_gone = drain_queued_ws_frames(
                    &mut ws_rx,
                    &mut drained_frames,
                    &mut last_inbound,
                )
                .await;
                if read_gone {
                    break;
                }
                // #2447: no inbound frame for the liveness deadline — the peer
                // is half-open. Close and fall through to the normal
                // disconnect cleanup, or the connection's live forwarders
                // (and every session the AppUI keepalive renews for them)
                // pin cache slots until the process dies.
                if last_inbound.elapsed() >= ws_liveness_deadline() {
                    metrics::counter!("ws.connection.liveness_timeout").increment(1);
                    tracing::warn!(
                        target: "octos::ui_protocol::ws",
                        idle_for = ?last_inbound.elapsed(),
                        "no inbound frames within liveness deadline; closing half-open connection"
                    );
                    let _ = close_ws_with_code(&ws, 1001, "liveness timeout");
                    break;
                }
                let profile_filter = connection_profile_id
                    .or(routed_profile_id)
                    .or(session_open_profile_id.as_deref());
                // `octos serve --host-managed`: an external connection never
                // runs background continuations (the system agent's wakes,
                // loops, goals); they would run with its restricted tools and
                // stream to it. The host's connection or the global drain
                // runs them.
                run_connection_housekeeping_tick(
                    &ws,
                    &state,
                    &ledger,
                    &contracts,
                    &active_turns,
                    &connection_turns,
                    &live_forwarders,
                    profile_filter,
                    !connection_is_external,
                    false,
                    features,
                    &mut last_session_keepalive,
                    &mut last_orchestration,
                )
                .await;
                continue;
            }
            next = ws_rx.next() => match next {
                Some(Ok(msg)) => msg,
                Some(Err(_)) | None => break,
            },
            ready = workflow_ready.recv() => {
                if let Ok((target, profile)) = ready && !connection_is_external {
                    let wire = wire_key_from_goal_key(&target);
                    let open: std::collections::HashSet<SessionKey> = ws.open_wire_ids().contains(&wire).then_some(wire).into_iter().collect();
                    drain_appui_due_master_continuations(Some((target, profile)), &ws, &state, &ledger,
                        &contracts, &active_turns, &connection_turns,
                        connection_profile_id.or(routed_profile_id).or(session_open_profile_id.as_deref()),
                        &open, false, features).await;
                }
                continue;
            }
            }
        };
        last_inbound = std::time::Instant::now();
        // #922.2: stop dispatch once a lifecycle/RPC send has been
        // marked fatal so we don't quietly accept further requests we
        // can never reply to. The cleanup below still appends terminal
        // events / cancels approvals via `abort_connection_turns`.
        if ws.is_failed() {
            break;
        }
        let text = match msg {
            WsMessage::Text(text) => text,
            WsMessage::Close(_) => break,
            WsMessage::Ping(_) => continue,
            _ => continue,
        };
        if let Some(scope) = session_ingress_scope.as_ref() {
            // A replacement may deliberately reuse the same token string. The
            // socket belongs only to the grant revision presented at bind;
            // validating the newer record must not keep the old socket alive.
            if !matches!(
                state.work_secret_store.validate(&scope.session_id.0, &scope.token),
                Ok(grant) if grant.created_at == scope.grant_created_at
            ) {
                ingress_revoked = true;
                let _ = close_ws_with_code(&ws, 1008, "session_ingress_revoked");
                break;
            }
        }
        if let Some(credential) = user_session_credential.as_ref()
            && crate::api::router::resolve_identity_public(&state, &credential.0)
                .await
                .as_ref()
                != connection_identity.as_ref()
        {
            let _ = close_ws_with_code(&ws, 1008, "credential_revoked");
            break;
        }

        let request = match parse_ws_text_frame(text.as_str()) {
            Ok(ParsedFrame::Request(request)) => request,
            Ok(ParsedFrame::Notification(method)) => {
                // #922.1: known inbound notifications (no `id`) are
                // accepted silently. Unknown notifications get a debug
                // trace but no reply — a notification by spec has no
                // response.
                if !is_known_inbound_notification(&method) {
                    tracing::debug!(
                        target: "octos::ui_protocol::ws",
                        method = %method,
                        "ignoring unknown inbound notification"
                    );
                }
                continue;
            }
            Err(error) => {
                // Lifecycle: client violated the wire contract. We try to
                // tell them, but proceed regardless — the read loop is
                // independent of the write side.
                let _ = send_rpc_error(&ws, None, error);
                if text.len() > MAX_TEXT_FRAME_BYTES {
                    break;
                }
                continue;
            }
        };
        let id = request.id.clone();
        if matches!(
            request.method.as_str(),
            "session/open" | APPUI_METHOD_CONFIG_CAPABILITIES_LIST
        ) {
            features.spend_access = spend_rpc::settings_owner(
                &ws,
                &state,
                &connection_headers,
                session_open_profile_id.as_deref(),
            )
            .is_ok();
        }
        if handle_client_hello_rpc(
            &ws,
            &state,
            id.clone(),
            &request,
            &mut features,
            &connection_headers,
        ) {
            if !features.browser_view || !features.workspace_session_refs_v1 {
                browser_connection.end(&ws, "disabled");
            }
            continue;
        }
        // SECURITY (#1594): `handle_raw_appui_rpc` dispatches raw methods BEFORE
        // `route_rpc_command`, so they never reach the typed
        // `validate_session_ingress_command_scope` gate below. The raw handlers
        // resolve their profile/session targets from request params
        // independently of the credential (`raw_profile_id` prefers
        // `params.profile_id`; autonomy targeting broadens to the base session
        // key), so a per-session work-secret could drive autonomy on a sibling
        // session or mutate an arbitrary profile. A caller-supplied `session_id`
        // check alone cannot close that gap. Since legitimate ingress clients
        // (the work-secret bridge) use only the typed surface, deny the entire
        // raw surface for session-ingress connections — typed methods still flow
        // to `validate_session_ingress_command_scope` untouched.
        if session_ingress_scope.is_some()
            && raw_method_is_dispatched(&request.method, features.stdio_transport)
        {
            let _ = send_rpc_error(
                &ws,
                Some(id),
                RpcError::invalid_request(
                    "session ingress credentials may not call raw (non-session-routed) methods",
                ),
            );
            continue;
        }
        // `octos serve --host-managed`: an external client may call only an
        // allowlist of methods, never on a host-owned app peer's session,
        // and answers prompts only on sessions it opened (UPCR-2026-036).
        if connection_is_external {
            if let Err(error) = crate::api::host_managed::external_gate(
                &request.method,
                &request.params,
                &external_opened_sessions,
            ) {
                let _ = send_rpc_error(&ws, Some(id), error);
                continue;
            }
        }
        // UPCR-2026-035 (#2571): the turns of a registered host peer's
        // session are driven by its host connection only.
        if let Some(error) = refuse_foreign_host_peer_session_call(
            &state,
            &ws,
            &request.method,
            &request.params,
            connection_profile_id,
        ) {
            let _ = send_rpc_error(&ws, Some(id), error);
            continue;
        }
        if request.method == mcp_text::RESPOND {
            mcp_text::dispatch(&ws, &request, features.mcp_text);
            continue;
        }
        if browser_view::is_method(request.method.as_str()) {
            let bv = features.browser_view && features.workspace_session_refs_v1;
            let bh = features.browser_handoff && bv;
            let be = features.browser_effects && bh;
            let ba = features.browser_agent_input && bh;
            browser_connection
                .request(&ws, &state, &request, bv, bh, be, ba)
                .await;
            continue;
        }
        if handle_raw_appui_rpc_with_identity(
            &ws,
            &state,
            &ledger,
            &contracts,
            &active_turns,
            &connection_turns,
            features,
            &connection_headers,
            connection_identity.as_ref(),
            connection_profile_id,
            session_open_profile_id.as_deref(),
            id.clone(),
            &request,
        )
        .await
        {
            continue;
        }
        let command = or_reply!(&ws, id, route_rpc_command(request, features), continue);
        if let Some(scope) = session_ingress_scope.as_ref() {
            if let Err(error) = validate_session_ingress_command_scope(&command, &scope.session_id)
            {
                let _ = send_rpc_error(&ws, Some(id), error);
                continue;
            }
        }

        dispatch_ui_command(
            &mut OupConnectionDispatchCtx {
                ws: &ws,
                state: &state,
                ledger: &ledger,
                contracts: &contracts,
                active_turns: &active_turns,
                connection_turns: &connection_turns,
                live_forwarders: &live_forwarders,
                connection_headers: &connection_headers,
                features,
                btw_aside_tasks: &mut btw_aside_tasks,
                mode: OupTransportMode::WebSocket {
                    connection_identity: connection_identity.as_ref(),
                    browser_credential: browser_connection.credential(),
                    connection_profile_id,
                    routed_profile_id,
                    session_open_profile_id: &mut session_open_profile_id,
                    connection_is_external,
                    external_opened_sessions: &mut external_opened_sessions,
                    session_ingress_scope: session_ingress_scope.as_ref(),
                },
            },
            id,
            command,
        )
        .await;
    }

    // Detach delivery, not admitted work. New authenticated session/open
    // subscriptions use the existing scope and ownership checks.
    ws.mark_failed();
    if ingress_revoked
        && let Some(scope) = session_ingress_scope.as_ref()
        && let Some(generation) = ws.ingress_generation
    {
        abort_revoked_ingress_background_work(
            &active_turns,
            &contracts,
            &ledger,
            &scope.session_id,
            ingress_profile.as_deref().unwrap_or(MAIN_PROFILE_ID),
            turn_profile,
            generation,
        )
        .await;
    }
    if ws.server_owns_turns() {
        detach_connection_turns(&active_turns, &connection_turns, &contracts.scopes).await;
    } else {
        abort_connection_turns(
            &active_turns,
            &connection_turns,
            &contracts.scopes,
            &ledger,
            &contracts.approvals,
            &contracts.user_questions,
        )
        .await;
    }
    // UPCR-2026-035: a closed connection is no peer's tool host any more.
    crate::peers::host_tools::drop_routes_for_connection(ws.connection_id.0);
    release_connection_client_commands(&state, ws.connection_id).await;
    abort_live_forwarders(&live_forwarders, &ledger).await;
    abort_btw_aside_tasks(&mut btw_aside_tasks).await;
    // Turn tasks retain a sender for durable publication. Close the writer
    // independently, allowing an already queued auth-expiry close to flush.
    // A stalled network sink must not keep this connection alive indefinitely.
    let _ = ws.writer.try_send(WsMessage::Close(None));
    if tokio::time::timeout(Duration::from_secs(1), &mut writer_handle)
        .await
        .is_err()
    {
        writer_handle.abort();
        let _ = writer_handle.await;
    }
}

/// Cap on how long stdio shutdown waits for in-flight turns to finalize.
pub(super) const STDIO_SHUTDOWN_TURN_DRAIN_MAX: std::time::Duration =
    std::time::Duration::from_secs(10);

/// Wait (bounded by `max`) until none of THIS connection's turns is still
/// live in the process-global `active_turns` registry.
///
/// Stdin EOF ends the stdio loop, and returning from `stdio_connection`
/// exits the process — dropping the runtime and CANCELLING any in-flight
/// turn task mid-finalization (assistant persistence, usage records, the
/// terminal `turn/completed` ledger append). The client is already gone so
/// nothing new can start; draining briefly turns "the answer and the turn's
/// terminal state were lost" into "the next hydrate shows the completed
/// turn". Scoped to `connection_turns` so turns owned by other connections
/// never block this exit, and terminal-but-not-yet-cleaned entries do not
/// hold shutdown open. Returns `false` on deadline.
pub(super) async fn drain_connection_turns_for_shutdown(
    active_turns: &SharedActiveTurns,
    connection_turns: &SharedConnectionTurns,
    max: std::time::Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + max;
    loop {
        let owned = connection_turns.lock().await.clone();
        let mut live: Vec<SessionKey> = Vec::new();
        {
            let active = active_turns.lock().await;
            for (session_id, registered) in &owned {
                let Some(turn) = active.get(session_id) else {
                    continue;
                };
                if !registered.matches(turn) {
                    continue;
                }
                // Terminal entries stay registered until cleanup — the turn
                // already finalized, so it must not hold shutdown open.
                let state = turn.state.lock().await;
                if !matches!(*state, TurnState::Terminal(_)) {
                    live.push(session_id.clone());
                }
            }
        }
        if live.is_empty() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            tracing::warn!(
                target: "octos::ui_protocol::stdio",
                sessions = ?live,
                "stdio shutdown: in-flight turns did not finalize before the drain deadline"
            );
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

pub async fn stdio_connection(state: Arc<AppState>) -> eyre::Result<()> {
    stdio_connection_with_io(state, tokio::io::stdin(), tokio::io::stdout()).await
}

/// Lifecycle owned by a local frontend, not a second execution policy.
/// Admission starts reserved for its foreground input; the adapter explicitly
/// enables background dispatch while it is listening for that work.
#[derive(Clone, Default)]
pub struct EmbeddedStdioControl {
    pub shutdown: tokio_util::sync::CancellationToken,
    pub continuations_enabled: Arc<std::sync::atomic::AtomicBool>,
}

pub async fn embedded_stdio_connection_with_io<R, W>(
    state: Arc<AppState>,
    stdin_reader: R,
    stdout_writer: W,
    control: EmbeddedStdioControl,
) -> eyre::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    stdio_connection_with_io_policy(state, stdin_reader, stdout_writer, Some(control)).await
}

pub(crate) async fn stdio_connection_with_io<R, W>(
    state: Arc<AppState>,
    stdin_reader: R,
    stdout_writer: W,
) -> eyre::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    stdio_connection_with_io_policy(state, stdin_reader, stdout_writer, None).await
}

pub(super) async fn stdio_connection_with_io_policy<R, W>(
    state: Arc<AppState>,
    stdin_reader: R,
    stdout_writer: W,
    embedded: Option<EmbeddedStdioControl>,
) -> eyre::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (writer_tx, writer_rx) =
        std::sync::mpsc::sync_channel::<WsMessage>(WS_WRITER_CHANNEL_CAPACITY);
    let ws = WsConnection::new_stdio_with_runtime(writer_tx, state.server_runtime().clone());
    let (writer_done_tx, mut writer_done_rx) = oneshot::channel();
    let writer_failure_signal = ws.failure_signal();
    let writer_handle = std::thread::Builder::new()
        .name("octos-appui-stdio-writer".into())
        .spawn(move || {
            let result = stdio_writer_loop_sync_to(writer_rx, stdout_writer, writer_failure_signal);
            let _ = writer_done_tx.send(result);
            // Tests observe the failure latch through this notify, so fire it
            // only once the loop has fully finished: `mark_failed` (which the
            // dispatch loop's `is_failed` checks read) has run by then, while
            // at the failing write itself it has not.
        })
        .map_err(|error| eyre::eyre!("failed to spawn AppUI stdio writer: {error}"))?;
    let active_turns = state.server_runtime().active_turns.clone();
    let connection_turns: SharedConnectionTurns = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    let live_forwarders: SharedLiveForwarders = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    let contracts = state.server_runtime().contracts.clone();
    let ledger = event_ledger(&state).await;
    let _ = diff_preview_store(&state, contracts.as_ref()).await;
    let mut features = ConnectionUiFeatures::stdio_defaults();
    // A stdio client may send client_hello as its first request. Defer the
    // one connection sample until that first request so a v2 hello is counted
    // as v2 rather than as the temporary legacy default. A non-hello first
    // request resolves to the stdio defaults and is recorded as legacy.
    let mut connection_mode_recorded = false;
    // See the ws loop's twin: detached asides must not outlive this stdio
    // connection (they hold the writer sender → EOF shutdown would block).
    let mut btw_aside_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    let connection_headers = HeaderMap::new();
    let mut connection_profile_id_owned: Option<String> = None;
    let mut last_orchestration: HashMap<SessionKey, SessionOrchestrationEvent> = HashMap::new();
    let mut last_session_keepalive: Option<std::time::Instant> = None;
    let mut workflow_ready = default_agent_orchestrator().subscribe_ready();
    let mut appui_continuation_tick = appui_recovery_tick();
    let failed_notify = ws.failed_notify();
    let mut writer_finished = false;
    let mut writer_exit_error: Option<eyre::Report> = None;

    let mut stdin = StdioNdjsonReader::new(stdin_reader);
    let dispatch = async {
        loop {
            if ws.is_failed() {
                break;
            }
            let notified = failed_notify.notified();
            tokio::pin!(notified);
            if ws.is_failed() {
                break;
            }
            let text = tokio::select! {
                biased;
                _ = &mut notified => {
                    break;
                }
                _ = appui_continuation_tick.tick() => {
                    workspace_team_rpc::emit_updates(&ws, &state).await;
                    emit_pending_updates(&ws, &state, &ledger);
                    if embedded.as_ref().is_some_and(|control| !control.continuations_enabled.load(Ordering::Acquire)) {
                        continue;
                    }
                    run_connection_housekeeping_tick(
                        &ws,
                        &state,
                        &ledger,
                        &contracts,
                        &active_turns,
                        &connection_turns,
                        &live_forwarders,
                        connection_profile_id_owned.as_deref(),
                        true,
                        embedded.is_some(),
                        features,
                        &mut last_session_keepalive,
                        &mut last_orchestration,
                    )
                    .await;
                    continue;
                }
                ready = workflow_ready.recv() => {
                    if let Ok((target, profile)) = ready && embedded.as_ref().is_none_or(|control| control.continuations_enabled.load(Ordering::Acquire)) {
                        let wire = wire_key_from_goal_key(&target);
                        let open: std::collections::HashSet<SessionKey> = ws.open_wire_ids().contains(&wire).then_some(wire).into_iter().collect();
                        drain_appui_due_master_continuations(Some((target, profile)), &ws, &state, &ledger,
                            &contracts, &active_turns, &connection_turns, connection_profile_id_owned.as_deref(),
                            &open, embedded.is_some(), features).await;
                    }
                    continue;
                }
                writer_result = &mut writer_done_rx => {
                    ws.mark_failed();
                    writer_finished = true;
                    writer_exit_error = Some(match writer_result {
                        Ok(Ok(())) => eyre::eyre!("AppUI stdio writer stopped before stdin closed"),
                        Ok(Err(error)) => eyre::eyre!("AppUI stdio writer failed: {error}"),
                        Err(error) => eyre::eyre!("AppUI stdio writer thread failed: {error}"),
                    });
                    break;
                }
                frame = stdin.next_frame() => {
                    match frame? {
                        StdioFrameRead::Frame(text) => text,
                        StdioFrameRead::Eof => break,
                        StdioFrameRead::TooLarge => {
                            let _ = send_rpc_error(&ws, None, app_ui_codec::frame_too_large_error());
                            continue;
                        }
                    }
                }
            };
            if ws.is_failed() {
                break;
            }
            let request = match parse_ws_text_frame(text.as_str()) {
                Ok(ParsedFrame::Request(request)) => request,
                Ok(ParsedFrame::Notification(method)) => {
                    if !is_known_inbound_notification(&method) {
                        tracing::debug!(
                            target: "octos::ui_protocol::stdio",
                            method = %method,
                            "ignoring unknown inbound notification"
                        );
                    }
                    continue;
                }
                Err(error) => {
                    let _ = send_rpc_error(&ws, None, error);
                    continue;
                }
            };
            let id = request.id.clone();
            // stdio transport is never a session-ingress socket.
            if handle_client_hello_rpc(
                &ws,
                &state,
                id.clone(),
                &request,
                &mut features,
                &connection_headers,
            ) {
                if !connection_mode_recorded {
                    record_ui_protocol_connection_mode(features, "stdio");
                    connection_mode_recorded = true;
                }
                continue;
            }
            if !connection_mode_recorded {
                record_ui_protocol_connection_mode(features, "stdio");
                connection_mode_recorded = true;
            }
            let connection_profile_id = connection_profile_id_owned.as_deref();
            // UPCR-2026-035 (#2571): the same host-peer confinement as the WS
            // loop, from the persisted tool set (so it holds after a restart).
            if let Some(error) = refuse_foreign_host_peer_session_call(
                &state,
                &ws,
                &request.method,
                &request.params,
                connection_profile_id,
            ) {
                let _ = send_rpc_error(&ws, Some(id), error);
                continue;
            }

            if handle_raw_appui_rpc(
                &ws,
                &state,
                &ledger,
                &contracts,
                &active_turns,
                &connection_turns,
                features,
                connection_profile_id,
                id.clone(),
                &request,
            )
            .await
            {
                continue;
            }

            let command = or_reply!(&ws, id, route_rpc_command(request, features), continue);

            dispatch_ui_command(
                &mut OupConnectionDispatchCtx {
                    ws: &ws,
                    state: &state,
                    ledger: &ledger,
                    contracts: &contracts,
                    active_turns: &active_turns,
                    connection_turns: &connection_turns,
                    live_forwarders: &live_forwarders,
                    connection_headers: &connection_headers,
                    features,
                    btw_aside_tasks: &mut btw_aside_tasks,
                    mode: OupTransportMode::Stdio {
                        connection_profile_id: &mut connection_profile_id_owned,
                    },
                },
                id,
                command,
            )
            .await;
        }
        Ok::<(), eyre::Report>(())
    };
    // Cancel dispatch cooperatively, including a pending RPC handler, then run
    // the SAME connection-owned cleanup. Never abort the cleanup future itself.
    let dispatch_result = if let Some(control) = embedded.as_ref() {
        tokio::select! {
            biased;
            _ = control.shutdown.cancelled() => Ok(()),
            result = dispatch => result,
        }
    } else {
        dispatch.await
    };

    // Let in-flight turns finalize (persist + ledger terminal) before the
    // process exit cancels their tasks — see drain_connection_turns_for_shutdown.
    // An explicit embedded close instead cancels its own pending work below.
    if embedded.is_none() {
        drain_connection_turns_for_shutdown(
            &active_turns,
            &connection_turns,
            STDIO_SHUTDOWN_TURN_DRAIN_MAX,
        )
        .await;
    }
    abort_btw_aside_tasks(&mut btw_aside_tasks).await;
    crate::peers::host_tools::drop_routes_for_connection(ws.connection_id.0);
    release_connection_client_commands(&state, ws.connection_id).await;
    cleanup_stdio_connection_resources(
        &active_turns,
        &connection_turns,
        &live_forwarders,
        contracts.as_ref(),
        ledger.as_ref(),
    )
    .await;
    // All accepted output is ahead of this FIFO Close. Do not wait for every
    // background sender clone to disappear before letting the writer exit.
    // Offload blocking channel send and OS thread join to Tokio's blocking pool
    // so stdio teardown never stalls an async executor worker.
    ws.mark_failed();
    if !writer_finished && let Some(writer) = ws.stdio_writer.as_ref() {
        if let Err(std::sync::mpsc::TrySendError::Full(close_msg)) =
            writer.try_send(WsMessage::Close(None))
        {
            let writer = writer.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = writer.send(close_msg);
            })
            .await;
        }
    }
    drop(ws);
    if writer_finished {
        let joined = tokio::task::spawn_blocking(move || writer_handle.join()).await;
        if joined
            .map_err(|_| ())
            .and_then(|res| res.map_err(|_| ()))
            .is_err()
        {
            return Err(eyre::eyre!("AppUI stdio writer thread panicked"));
        }
        if let Some(error) = writer_exit_error {
            return Err(error);
        }
        return dispatch_result;
    }
    let writer_result = writer_done_rx.await;
    let joined = tokio::task::spawn_blocking(move || writer_handle.join()).await;
    if joined
        .map_err(|_| ())
        .and_then(|res| res.map_err(|_| ()))
        .is_err()
    {
        return Err(eyre::eyre!("AppUI stdio writer thread panicked"));
    }
    match writer_result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => return Err(eyre::eyre!("AppUI stdio writer failed: {error}")),
        Err(error) => return Err(eyre::eyre!("AppUI stdio writer thread failed: {error}")),
    }
    dispatch_result
}

pub(super) enum StdioFrameRead {
    Frame(String),
    Eof,
    TooLarge,
}

pub(super) struct StdioNdjsonReader<R> {
    pub(super) reader: R,
    pub(super) buffer: Vec<u8>,
}

impl<R> StdioNdjsonReader<R>
where
    R: AsyncRead + Unpin,
{
    pub(super) fn new(reader: R) -> Self {
        Self {
            reader,
            buffer: Vec::with_capacity(8 * 1024),
        }
    }

    pub(super) async fn next_frame(&mut self) -> eyre::Result<StdioFrameRead> {
        loop {
            if let Some(newline) = self.buffer.iter().position(|byte| *byte == b'\n') {
                let mut line: Vec<u8> = self.buffer.drain(..=newline).collect();
                if line.len() > MAX_TEXT_FRAME_BYTES + 1 {
                    return Ok(StdioFrameRead::TooLarge);
                }
                app_ui_codec::strip_ndjson_line_ending_bytes(&mut line);
                if line.len() > MAX_TEXT_FRAME_BYTES {
                    return Ok(StdioFrameRead::TooLarge);
                }
                let text = String::from_utf8(line)
                    .map_err(|err| eyre::eyre!("AppUI stdio frame is not UTF-8: {err}"))?;
                return Ok(StdioFrameRead::Frame(text));
            }

            if self.buffer.len() > MAX_TEXT_FRAME_BYTES {
                // R-03: bytes retained past an oversized line's boundary may
                // already exceed the cap on their own — the next frame is
                // itself oversized. The `==` check below only fires when the
                // buffer reached the cap through capped reads, so handle the
                // `>` case explicitly: drop the prefix and drain to this
                // line's own newline instead of growing the buffer one byte
                // at a time past the cap.
                self.buffer.clear();
                self.drain_until_line_boundary().await?;
                return Ok(StdioFrameRead::TooLarge);
            }

            if self.buffer.len() == MAX_TEXT_FRAME_BYTES {
                let mut byte = [0_u8; 1];
                let read = self.reader.read(&mut byte).await?;
                if read == 0 {
                    let line = std::mem::take(&mut self.buffer);
                    let text = String::from_utf8(line)
                        .map_err(|err| eyre::eyre!("AppUI stdio frame is not UTF-8: {err}"))?;
                    return Ok(StdioFrameRead::Frame(text));
                }
                if byte[0] == b'\n' {
                    let mut line = std::mem::take(&mut self.buffer);
                    app_ui_codec::strip_ndjson_line_ending_bytes(&mut line);
                    let text = String::from_utf8(line)
                        .map_err(|err| eyre::eyre!("AppUI stdio frame is not UTF-8: {err}"))?;
                    return Ok(StdioFrameRead::Frame(text));
                }
                self.buffer.clear();
                self.drain_until_line_boundary().await?;
                return Ok(StdioFrameRead::TooLarge);
            }

            let mut chunk = [0_u8; 8192];
            let remaining_before_limit = MAX_TEXT_FRAME_BYTES.saturating_sub(self.buffer.len());
            let read_len = remaining_before_limit.min(chunk.len()).max(1);
            let read = self.reader.read(&mut chunk[..read_len]).await?;
            if read == 0 {
                if self.buffer.is_empty() {
                    return Ok(StdioFrameRead::Eof);
                }
                let line = std::mem::take(&mut self.buffer);
                if line.len() > MAX_TEXT_FRAME_BYTES {
                    return Ok(StdioFrameRead::TooLarge);
                }
                let text = String::from_utf8(line)
                    .map_err(|err| eyre::eyre!("AppUI stdio frame is not UTF-8: {err}"))?;
                return Ok(StdioFrameRead::Frame(text));
            }
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }

    pub(super) async fn drain_until_line_boundary(&mut self) -> eyre::Result<()> {
        let mut chunk = [0_u8; 8192];
        loop {
            let read = self.reader.read(&mut chunk).await?;
            if read == 0 {
                return Ok(());
            }
            // R-03: consume only up to the first newline. Bytes past it are
            // the start of the NEXT frame and must stay buffered — the
            // pre-fix shape discarded the whole chunk, swallowing a legal
            // RPC (and its id) along with the oversized line, or truncating
            // the following frame when only its prefix had arrived.
            if let Some(pos) = chunk[..read].iter().position(|byte| *byte == b'\n') {
                self.buffer.extend_from_slice(&chunk[pos + 1..read]);
                return Ok(());
            }
        }
    }
}

pub(super) fn stdio_writer_loop_sync_to<W>(
    rx: std::sync::mpsc::Receiver<WsMessage>,
    writer: W,
    failure_signal: ConnectionFailureSignal,
) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(|error| {
            std::io::Error::other(format!("build AppUI stdio writer runtime: {error}"))
        })?;
    runtime.block_on(async move {
        let mut stdout = BufWriter::new(writer);
        while let Ok(message) = rx.recv() {
            if !write_stdio_message(&mut stdout, message, &failure_signal).await? {
                break;
            }
        }
        Ok(())
    })
}

pub(super) async fn write_stdio_message<W>(
    stdout: &mut BufWriter<W>,
    message: WsMessage,
    failure_signal: &ConnectionFailureSignal,
) -> std::io::Result<bool>
where
    W: AsyncWrite + Unpin,
{
    match message {
        WsMessage::Text(text) => {
            let write_result = async {
                stdout.write_all(text.as_bytes()).await?;
                stdout.write_all(b"\n").await?;
                stdout.flush().await
            }
            .await;
            if let Err(error) = write_result {
                failure_signal.mark_failed();
                return Err(error);
            }
            Ok(true)
        }
        WsMessage::Close(_) => Ok(false),
        WsMessage::Ping(_) | WsMessage::Pong(_) | WsMessage::Binary(_) => Ok(true),
    }
}

/// Abort every detached `session/btw` aside this connection spawned and await
/// each JoinHandle (abort → future dropped → the in-flight guard's Drop frees
/// the busy slot, and the task's WsConnection clone releases the writer).
pub(super) async fn abort_btw_aside_tasks(tasks: &mut Vec<tokio::task::JoinHandle<()>>) {
    for task in tasks.drain(..) {
        task.abort();
        let _ = task.await;
    }
}

/// A closed connection no longer vouches for the slash commands it declared
/// on `session/open`; drop them so later turns (loops, cron, peers) don't
/// advertise a client that is gone.
pub(super) async fn release_connection_client_commands(
    state: &AppState,
    connection_id: ConnectionId,
) {
    state
        .ui_protocol
        .workspace_teams
        .disconnect(connection_id.0);
    state
        .session_cache
        .release_client_commands(connection_id.0)
        .await;
}

pub(super) async fn cleanup_stdio_connection_resources(
    active_turns: &SharedActiveTurns,
    connection_turns: &SharedConnectionTurns,
    live_forwarders: &SharedLiveForwarders,
    contracts: &UiProtocolContractStores,
    ledger: &UiProtocolLedger,
) {
    abort_connection_turns(
        active_turns,
        connection_turns,
        &contracts.scopes,
        ledger,
        &contracts.approvals,
        &contracts.user_questions,
    )
    .await;
    abort_live_forwarders(live_forwarders, ledger).await;
}

pub(super) async fn abort_live_forwarders(
    forwarders: &SharedLiveForwarders,
    ledger: &UiProtocolLedger,
) {
    let drained: Vec<(SessionKey, tokio::task::JoinHandle<()>)> = {
        let mut guard = forwarders.lock().await;
        guard.drain().collect()
    };
    if drained.is_empty() {
        return;
    }
    // #923.2 + #924 NIT 8: abort every forwarder, then `await` each
    // JoinHandle so the receiver-drop has provably happened before we
    // prune. The old `yield_now()` was a single scheduling hint and
    // could lose the race under load — leaving the ledger
    // broadcaster believing it still had a live subscriber. Awaiting
    // the JoinHandle is the canonical "task is fully done" signal in
    // tokio. We ignore the JoinError for aborted tasks (that's the
    // expected shape).
    let mut drained_sessions: Vec<SessionKey> = Vec::with_capacity(drained.len());
    for (session_id, handle) in drained {
        handle.abort();
        let _ = handle.await;
        drained_sessions.push(session_id);
    }
    for session_id in drained_sessions {
        ledger.prune_subscriber_if_idle(&session_id);
        // #436 P1 #5 — a closing peer session must stop being an injection
        // target so `peer_send_input` fails cleanly (or re-homes on reopen)
        // rather than queuing into a dead session; also frees a registry slot.
        evict_peer_wire_session(&session_id);
    }
}

/// #922.1: JSON-RPC envelopes with no `id` are notifications, not
/// requests. The protocol's bridge sends a `ping` notification every
/// 30s; the legacy parser required `RpcRequest.id: String`, so the
/// server replied with a `parse_error` for every keepalive. The
/// resulting noise also masked real parse errors.
///
/// #924 NIT 6: distinguish notifications from requests by KEY
/// PRESENCE on `id`, not by null-check. A JSON-RPC envelope with
/// `id: null` is malformed (per spec §4 the `id` of a request must
/// be a String / Number / NULL only for the response correlation
/// reserved use); routing it as a "notification" silently swallowed
/// what should be a loud parse error. The rule:
///
/// - `id` absent       → Notification (today's `ping`/etc.)
/// - `id` is String    → Request (our server's expected shape)
/// - `id` is Number    → Reject with parse_error (we require String)
/// - `id` is null/etc. → Reject with parse_error
///
/// Unparseable frames continue to return `Err(RpcError)` so the
/// existing "lifecycle: client violated wire contract" branch fires.
#[derive(Debug)]
pub(super) enum ParsedFrame {
    Request(RpcRequest<Value>),
    Notification(String),
}

pub(super) fn parse_ws_text_frame(text: &str) -> Result<ParsedFrame, RpcError> {
    match app_ui_codec::parse_text_frame(text)? {
        AppUiFrame::Request(request) => Ok(ParsedFrame::Request(request)),
        AppUiFrame::Notification(notification) => {
            Ok(ParsedFrame::Notification(notification.method))
        }
        AppUiFrame::Response(_) | AppUiFrame::Error(_) => Err(RpcError::parse_error(
            "client frame must be a JSON-RPC request or notification",
        )),
    }
}

/// Inbound notifications the server accepts (no reply emitted).
pub(super) fn is_known_inbound_notification(method: &str) -> bool {
    matches!(method, "ping")
}

#[derive(Debug, Clone)]
pub(super) struct PreAdmittedVoice {
    pub(super) transcript: String,
}

/// Wire form of `selection.context_window` (#2187): accepts ANY JSON integer
/// (signed or unsigned 64-bit) so out-of-`u32` values reach the typed
/// `llm_param_out_of_range` check instead of serde's generic deserialize
/// error. Non-integers (floats, strings) still fail deserialization as
/// before — those are type errors, not range errors.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WireContextWindow(pub(super) i128);

impl<'de> Deserialize<'de> for WireContextWindow {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct IntVisitor;
        impl serde::de::Visitor<'_> for IntVisitor {
            type Value = WireContextWindow;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("an integer context window budget")
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
                Ok(WireContextWindow(i128::from(value)))
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                Ok(WireContextWindow(i128::from(value)))
            }
        }
        deserializer.deserialize_i128(IntVisitor)
    }
}

/// Known keys per container level of the AppUI LLM schema (#2166). The
/// pre-pass in [`reject_unknown_llm_upsert_fields`] walks these so ONE
/// error can name every rejected field instead of only the first.
pub(super) const LLM_UPSERT_KNOWN_TOP: &[&str] =
    &["profile_id", "selection", "api_key", "set_primary"];
pub(super) const LLM_SELECTION_KNOWN: &[&str] = &[
    "family_id",
    "model_id",
    "route",
    "model_hints",
    "context_window",
    "temperature",
    "top_p",
    "reasoning_effort",
];
pub(super) const LLM_ROUTE_KNOWN: &[&str] =
    &["route_id", "label", "base_url", "api_key_env", "api_type"];
pub(super) const LLM_MODEL_HINTS_KNOWN: &[&str] = &[
    "uses_completion_tokens",
    "fixed_temperature",
    "lacks_vision",
    "merge_system_messages",
    "reasoning_style",
];
/// Fields a client may plausibly send on this RPC that are REAL but owned
/// by a different contract tier. They get a dedicated typed error pointing
/// at the owner instead of a generic "unknown field".
pub(super) const LLM_FOREIGN_FIELDS: &[(&str, &str)] = &[
    (
        "selection.max_output_tokens",
        "profile gateway `max_output_tokens` ([gateway] max_output_tokens in the \
         profile config) — a per-model output cap is not part of the AppUI model \
         schema",
    ),
    (
        "max_output_tokens",
        "profile gateway `max_output_tokens` ([gateway] max_output_tokens in the \
         profile config)",
    ),
];

/// Pre-pass for the AppUI LLM mutation RPCs (#2166): collect EVERY unknown
/// field (with its dotted path) and every foreign-owned field BEFORE any
/// store mutation, so the caller gets one typed `invalid_params` naming all
/// of them and the prior configuration is untouched. serde's
/// `deny_unknown_fields` (on the structs above) remains as the second
/// layer for shapes this walk does not model.
pub(super) fn reject_unknown_llm_upsert_fields(params: &Value) -> Result<(), RpcError> {
    let Some(obj) = params.as_object() else {
        return Ok(()); // non-object falls through to serde's own type error
    };
    let selection_obj = obj.get("selection").and_then(Value::as_object);
    let contains_foreign = |path: &str| match path.split_once('.') {
        Some(("selection", key)) => {
            selection_obj.is_some_and(|selection| selection.contains_key(key))
        }
        _ => obj.contains_key(path),
    };
    let mut unknown: Vec<String> = obj
        .keys()
        .filter(|key| !LLM_UPSERT_KNOWN_TOP.contains(&key.as_str()))
        .filter(|key| {
            // Only TOP-LEVEL foreign paths exclude a top-level key: a literal
            // dotted key at the top level (legal in JSON) is an unknown key,
            // not the nested foreign field (#2187).
            !LLM_FOREIGN_FIELDS
                .iter()
                .any(|(path, _)| !path.contains('.') && *path == key.as_str())
        })
        .map(String::clone)
        .collect();

    if let Some(selection) = selection_obj {
        for key in selection.keys() {
            let path = format!("selection.{key}");
            if LLM_FOREIGN_FIELDS.iter().any(|(known, _)| *known == path) {
                continue;
            }
            if !LLM_SELECTION_KNOWN.contains(&key.as_str()) {
                unknown.push(path);
            }
        }
        if let Some(route) = selection.get("route").and_then(Value::as_object) {
            unknown.extend(
                route
                    .keys()
                    .filter(|key| !LLM_ROUTE_KNOWN.contains(&key.as_str()))
                    .map(|key| format!("selection.route.{key}")),
            );
        }
        if let Some(hints) = selection.get("model_hints").and_then(Value::as_object) {
            unknown.extend(
                hints
                    .keys()
                    .filter(|key| !LLM_MODEL_HINTS_KNOWN.contains(&key.as_str()))
                    .map(|key| format!("selection.model_hints.{key}")),
            );
        }
    }

    let foreign: Vec<&str> = LLM_FOREIGN_FIELDS
        .iter()
        .filter(|(path, _)| contains_foreign(path))
        .map(|(path, _)| *path)
        .collect();

    if !foreign.is_empty() {
        let owners: Vec<Value> = foreign
            .iter()
            .map(|path| {
                let owner = LLM_FOREIGN_FIELDS
                    .iter()
                    .find(|(known, _)| known == path)
                    .map(|(_, owner)| *owner)
                    .unwrap_or("another configuration contract");
                json!({ "field": path, "owner": owner })
            })
            .collect();
        let mut message = format!(
            "field(s) {} belong to a different configuration contract and are not \
             accepted by profile/llm/upsert",
            foreign.join(", ")
        );
        let mut data = json!({
            "kind": "llm_param_owned_elsewhere",
            "rejected_fields": foreign,
            "owners": owners,
        });
        // #2187: unknown fields in the SAME request are rejected too — name
        // them in this error instead of dropping them behind the foreign arm.
        if !unknown.is_empty() {
            unknown.sort();
            message.push_str(&format!(
                "; unknown field(s): {} — profile/llm/upsert accepts a typed schema and \
                 never silently discards fields",
                unknown.join(", ")
            ));
            data["unknown_fields"] = json!(unknown);
        }
        return Err(RpcError::invalid_params(message).with_data(data));
    }

    if !unknown.is_empty() {
        unknown.sort();
        return Err(RpcError::invalid_params(format!(
            "unknown field(s): {} — profile/llm/upsert accepts a typed schema and \
             never silently discards fields",
            unknown.join(", ")
        ))
        .with_data(json!({
            "kind": "llm_unknown_fields",
            "rejected_fields": unknown,
        })));
    }
    Ok(())
}

/// Range/finite validation for the typed inference fields (#2166): runs
/// BEFORE any store mutation, so an invalid value leaves the prior
/// configuration untouched. (JSON cannot carry NaN/Inf, but the guard keeps
/// the invariant local to the schema instead of trusting the transport.)
pub(super) fn validate_llm_inference_fields(selection: &RawLlmSelection) -> Result<(), RpcError> {
    fn check_f64_range(
        value: Option<f64>,
        field: &str,
        range: &str,
        min: f64,
        max: f64,
    ) -> Result<(), RpcError> {
        let Some(value) = value else {
            return Ok(());
        };
        if !value.is_finite() {
            return Err(RpcError::invalid_params(format!(
                "selection.{field} must be a finite number"
            ))
            .with_data(json!({
                "kind": "llm_param_non_finite",
                "field": format!("selection.{field}"),
            })));
        }
        if !(min..=max).contains(&value) {
            return Err(RpcError::invalid_params(format!(
                "selection.{field} must be in {range}, got {value}"
            ))
            .with_data(json!({
                "kind": "llm_param_out_of_range",
                "field": format!("selection.{field}"),
                "range": range,
            })));
        }
        Ok(())
    }
    check_f64_range(selection.temperature, "temperature", "0.0..=2.0", 0.0, 2.0)?;
    check_f64_range(selection.top_p, "top_p", "0.0..=1.0", 0.0, 1.0)?;
    // #2187: the wire type accepts any JSON integer precisely so out-of-u32
    // values land here (typed range kind) rather than in serde's generic
    // deserialize error.
    if let Some(context_window) = selection.context_window {
        let range = format!("1..={}", u32::MAX);
        if !(1..=i128::from(u32::MAX)).contains(&context_window.0) {
            return Err(RpcError::invalid_params(format!(
                "selection.context_window must be in {range}, got {}",
                context_window.0
            ))
            .with_data(json!({
                "kind": "llm_param_out_of_range",
                "field": "selection.context_window",
                "range": range,
            })));
        }
    }
    Ok(())
}

/// Shared param pipeline for `profile/llm/upsert` / `test` /
/// `fetch_models`: unknown-field pre-pass → typed deserialize (with
/// `deny_unknown_fields`) → range validation. One place so Test and Save
/// can never drift.
pub(super) fn parse_llm_selection_params(
    request: &RpcRequest<Value>,
) -> Result<RawProfileLlmUpsertParams, RpcError> {
    reject_unknown_llm_upsert_fields(&request.params)?;
    let params: RawProfileLlmUpsertParams = parse_raw_params(request)?;
    validate_llm_inference_fields(&params.selection)?;
    Ok(params)
}

pub(crate) fn parse_raw_params<T>(request: &RpcRequest<Value>) -> Result<T, RpcError>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_value(request.params.clone())
        .map_err(|err| RpcError::invalid_params(format!("{} params: {err}", request.method)))
}

pub(super) fn parse_optional_raw_params<T>(request: &RpcRequest<Value>) -> Result<T, RpcError>
where
    T: serde::de::DeserializeOwned + Default,
{
    if request.params.is_null() {
        return Ok(T::default());
    }
    parse_raw_params(request)
}
