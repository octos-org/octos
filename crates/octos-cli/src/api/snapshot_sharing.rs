use super::{AppState, handlers, notification_events::owner_key, workspace_registry};
use crate::runtime::{
    chat_workspace, session::project_sessions_root, session_ownership::raw_storage_identity,
};
use axum::{
    Router,
    body::to_bytes,
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use chrono::{DateTime, TimeDelta, Utc};
use eyre::{Result, WrapErr, ensure};
#[cfg(unix)]
use octos_bus::session::delivery::{DeliveryWorkspace, WorkspaceDelivery};
use octos_bus::{
    session::Session,
    session_artifacts::{
        ArtifactRetentionPolicy, DeliveredDownloadOpen, open_delivered_for_message,
    },
};
use octos_core::{MessageRole, SessionKey, snapshot_shares as wire};
use octos_store::snapshot_share_auth::{Limits, Store};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};
use url::Url;

const SNAPSHOT_BYTES: usize = 4 * 1024 * 1024;
const TRANSCRIPT_BYTES: u64 = 32 * 1024 * 1024;

pub(crate) struct Sharing {
    store: Store,
    viewer: Url,
    reads: Mutex<ReadLimits>,
}

struct ReadLimits {
    since: Instant,
    total: usize,
    ips: HashMap<IpAddr, usize>,
}

impl ReadLimits {
    fn admit(&mut self, ip: IpAddr) -> bool {
        if self.since.elapsed().as_secs() >= 60 {
            self.since = Instant::now();
            self.total = 0;
            self.ips.clear();
        }
        if self.total >= 600 {
            return false;
        }
        self.total += 1;
        let count = self.ips.entry(ip).or_default();
        *count += 1;
        *count <= 120
    }
}

fn origin(raw: &str) -> Result<Url> {
    let url = Url::parse(raw)?;
    ensure!(
        matches!(url.scheme(), "https" | "http")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path() == "/",
        "expected an HTTP origin"
    );
    Ok(url)
}

pub(crate) async fn start(
    state: &Arc<AppState>,
    data_dir: &Path,
    viewer: Option<&str>,
    web: Option<&str>,
    port: Option<u16>,
) -> Result<Option<tokio::task::JoinSet<()>>> {
    let dir = data_dir.join("snapshot-shares");
    let publication = match (viewer, port) {
        (None, None) if !dir.try_exists()? => return Ok(None),
        (None, None) => None,
        (Some(viewer), Some(port)) => {
            let viewer = origin(viewer).wrap_err("invalid share viewer origin")?;
            let web = origin(web.ok_or_else(|| eyre::eyre!("sharing requires --web-url"))?)?;
            ensure!(
                viewer.origin() != web.origin(),
                "share viewer must use a separate origin"
            );
            ensure!(port > 0, "share reader requires a nonzero port");
            let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
                .await
                .wrap_err("bind isolated share reader")?;
            Some((viewer, listener))
        }
        _ => eyre::bail!("share viewer origin and reader port must be set together"),
    };
    if publication.is_some() && !dir.try_exists()? {
        octos_bus::media::ensure_private_dir(&dir)?;
    }
    let store = Store::open(
        &dir,
        Limits {
            default_lifetime: TimeDelta::days(1),
            max_lifetime: TimeDelta::days(7),
            per_owner: 32,
            snapshot_bytes: SNAPSHOT_BYTES,
            total_bytes: 128 * 1024 * 1024,
            max_records: 2048,
            retired_operation_retention: TimeDelta::days(7),
        },
    )?;
    store.set_enabled(publication.is_some())?;
    let Some((viewer, listener)) = publication else {
        return Ok(None);
    };
    let sharing = Arc::new(Sharing {
        store,
        viewer,
        reads: Mutex::new(ReadLimits {
            since: Instant::now(),
            total: 0,
            ips: HashMap::new(),
        }),
    });
    state
        .ui_protocol
        .snapshot_sharing
        .set(sharing.clone())
        .map_err(|_| eyre::eyre!("snapshot sharing was already configured"))?;
    let router = Router::new()
        .route("/api/shared/read", post(read))
        .with_state((state.clone(), sharing));
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(async move {
        if let Err(error) = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        {
            tracing::error!(%error, "snapshot share listener stopped");
        }
    });
    Ok(Some(tasks))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Token {
    token: String,
}

async fn read(
    State((state, sharing)): State<(Arc<AppState>, Arc<Sharing>)>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    let origin = sharing.viewer.origin().ascii_serialization();
    let admitted = match sharing.reads.lock() {
        Ok(mut limits) => limits.admit(peer.ip()),
        Err(_) => return response(StatusCode::SERVICE_UNAVAILABLE, ""),
    };
    if !admitted {
        return response(StatusCode::TOO_MANY_REQUESTS, "");
    }
    let unavailable = || response(StatusCode::NOT_FOUND, "");
    if headers
        .get_all(header::ORIGIN)
        .iter()
        .any(|value| value.as_bytes() != origin.as_bytes())
    {
        return unavailable();
    }
    let Ok(body) = to_bytes(request.into_body(), 256).await else {
        return unavailable();
    };
    let Ok(Token { token }) = serde_json::from_slice(&body) else {
        return unavailable();
    };
    match tokio::task::spawn_blocking(move || {
        sharing.store.read(&token, |owner, reference| {
            let (profile, _, _): (String, DateTime<Utc>, Option<DateTime<Utc>>) =
                serde_json::from_str(owner)?;
            Ok(current_owner(&state, &profile)?.as_deref() == Some(owner)
                && source(&state, &profile, reference)?.is_some())
        })
    })
    .await
    {
        Ok(Ok(Some(bytes))) => response(StatusCode::OK, bytes),
        Ok(Ok(None)) => unavailable(),
        Ok(Err(error)) => {
            tracing::warn!(%error, "snapshot share storage read failed");
            unavailable()
        }
        Err(error) => {
            tracing::warn!(%error, "snapshot share read task failed");
            unavailable()
        }
    }
}

fn response(status: StatusCode, body: impl IntoResponse) -> Response {
    (
        status,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CONTENT_TYPE, "application/json"),
        ],
        body,
    )
        .into_response()
}

fn current_owner(state: &AppState, profile: &str) -> Result<Option<String>> {
    let Some(users) = &state.user_store else {
        return Ok(None);
    };
    if users.get(profile)?.is_none() {
        return Ok(None);
    }
    owner_key(state, profile).map(Some)
}

struct Source {
    key: SessionKey,
    root: PathBuf,
    profile_root: PathBuf,
    chat_root: Option<PathBuf>,
}

fn source(state: &AppState, profile: &str, reference: &str) -> Result<Option<Source>> {
    let Ok(profile_root) = handlers::resolve_profile_data_dir_by_id(state, profile) else {
        return Ok(None);
    };
    let Some((session, cwd)) =
        workspace_registry::notification_session(state, &profile_root, profile, reference)
    else {
        return Ok(None);
    };
    let key = raw_storage_identity(&session);
    if crate::peers::app_binding::resolve_session_app_binding(&profile_root.join("peers"), &key)
        .is_bound_or_refused()
    {
        return Ok(None);
    }
    let chat = chat_workspace::lookup(&profile_root, &key)?;
    let root = cwd
        .as_deref()
        .filter(|_| state.session_cache.sessions_in_cwd() && chat.is_none())
        .map(|cwd| project_sessions_root(cwd, profile))
        .unwrap_or_else(|| profile_root.clone());
    if workspace_registry::preflight_session_record(&root, &key).is_err() {
        return Ok(None);
    }
    Ok(Some(Source {
        key,
        root,
        profile_root,
        chat_root: chat.map(|chat| chat.root),
    }))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    cursor: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Revoke {
    share_id: String,
}

pub(crate) const METHODS: [&str; 3] = [wire::CREATE, wire::LIST, wire::REVOKE];

async fn manage(
    state: &Arc<AppState>,
    connection: &Owner,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value> {
    use serde_json::json;
    let profile = connection.profile.as_str();
    let sharing = state
        .ui_protocol
        .snapshot_sharing
        .get()
        .ok_or_else(|| eyre::eyre!("snapshot sharing disabled"))?;
    let owner = connection.key.clone();
    ensure!(
        current_owner(state, profile)?.as_deref() == Some(owner.as_str()),
        "snapshot share owner unavailable"
    );
    match method {
        wire::LIST => {
            let List { cursor } = serde_json::from_value(params)?;
            let (shares, next_cursor) = sharing.store.list(&owner, cursor.as_deref())?;
            Ok(json!({ "shares": shares, "next_cursor": next_cursor }))
        }
        wire::REVOKE => {
            let Revoke { share_id } = serde_json::from_value(params)?;
            ensure!(
                sharing.store.revoke(&owner, &share_id)?,
                "snapshot share unavailable"
            );
            Ok(json!({ "share_id": share_id, "state": "revoked" }))
        }
        wire::CREATE => {
            let mut params: wire::CreateParams = serde_json::from_value(params)?;
            let profile_root = handlers::resolve_profile_data_dir_by_id(state, profile)
                .map_err(|_| eyre::eyre!("snapshot profile unavailable"))?;
            let reference =
                workspace_registry::share_session_ref(&profile_root, profile, &params.session_id)?
                    .ok_or_else(|| eyre::eyre!("snapshot session unavailable or ambiguous"))?;
            let target = source(state, profile, &reference)?
                .ok_or_else(|| eyre::eyre!("snapshot session unavailable"))?;
            let delivery = match &params.source {
                wire::Source::Artifact { reference } => {
                    let origin = Delivery::resolve(state, profile, &target, reference).await?;
                    Some((origin, reference.clone()))
                }
                wire::Source::Conversation => None,
            };
            params.session_id = reference.clone();
            let publication = sharing.clone();
            let state = state.clone();
            let profile = profile.to_owned();
            let created = octos_bus::session::with_session_snapshot(
                target.root,
                target.key,
                TRANSCRIPT_BYTES,
                move |session| {
                    ensure!(
                        current_owner(&state, &profile)?.as_deref() == Some(owner.as_str())
                            && source(&state, &profile, &reference)?.is_some(),
                        "snapshot session no longer available"
                    );
                    publication
                        .store
                        .create(&owner, &params, |budget| match delivery {
                            Some((origin, reference)) => {
                                origin.capture(&session, &reference, budget)
                            }
                            None => capture(session, budget),
                        })
                },
            )
            .await?;
            if let Some(token) = created.token {
                let mut link = sharing.viewer.join("share/")?;
                link.set_fragment(Some(&token));
                Ok(json!({ "share": created.share, "url": link.as_str() }))
            } else {
                Ok(json!({ "share": created.share, "status": "already_created" }))
            }
        }
        _ => eyre::bail!("unknown snapshot share method"),
    }
}

fn capture(session: Session, budget: usize) -> Result<(String, wire::Snapshot)> {
    let mut messages = Vec::new();
    let mut remaining = budget;
    for row in session
        .messages
        .into_iter()
        .filter(|row| row.source.is_none())
    {
        let role = match row.role {
            MessageRole::User => wire::PublicRole::User,
            MessageRole::Assistant => wire::PublicRole::Assistant,
            _ => continue,
        };
        if row.content.is_empty() {
            continue;
        }
        remaining = remaining
            .checked_sub(row.content.len())
            .ok_or_else(|| eyre::eyre!("snapshot exceeds the byte limit"))?;
        messages.push(wire::PublicMessage {
            role,
            text: row.content,
        });
    }
    Ok((
        "Conversation".to_owned(),
        wire::Snapshot::Conversation { messages },
    ))
}

enum Delivery {
    Retained(PathBuf, ArtifactRetentionPolicy),
    #[cfg(unix)]
    Chat(DeliveryWorkspace, WorkspaceDelivery, DateTime<Utc>),
}

impl Delivery {
    async fn resolve(
        state: &AppState,
        profile: &str,
        target: &Source,
        reference: &str,
    ) -> Result<Self> {
        let Some(chat_root) = target.chat_root.as_ref() else {
            return Ok(Self::Retained(
                target.profile_root.clone(),
                super::delivered_media::retention_policy(state, profile),
            ));
        };
        #[cfg(unix)]
        {
            let workspace = DeliveryWorkspace::open(chat_root)?;
            let (timestamp, origin) = octos_bus::SessionManager::open(&target.root)?
                .committed_delivery_row(&target.key, &workspace, reference)
                .await?
                .ok_or_else(|| eyre::eyre!("retained delivery unavailable"))?;
            Ok(Self::Chat(workspace, origin, timestamp))
        }
        #[cfg(not(unix))]
        {
            let _ = (chat_root, reference);
            eyre::bail!("chat delivery unavailable")
        }
    }

    fn capture(
        self,
        session: &Session,
        reference: &str,
        budget: usize,
    ) -> Result<(String, wire::Snapshot)> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use std::io::Read;

        let mut rows = session.messages.iter().filter(|row| {
            row.role == MessageRole::Assistant
                && row.source.is_none()
                && row.media.iter().any(|item| item == reference)
        });
        let row = rows
            .next()
            .filter(|_| rows.next().is_none())
            .ok_or_else(|| eyre::eyre!("retained delivery unavailable or ambiguous"))?;
        let limit = (budget / 4 * 3) as u64;
        let bytes = match self {
            #[cfg(unix)]
            Self::Chat(workspace, origin, timestamp) => {
                ensure!(timestamp == row.timestamp, "delivery no longer available");
                origin.snapshot_bytes(&workspace, reference, limit)?
            }
            Self::Retained(root, policy) => {
                let message_id = row
                    .client_message_id
                    .as_deref()
                    .and_then(|id| uuid::Uuid::parse_str(id).ok())
                    .ok_or_else(|| eyre::eyre!("retained delivery unavailable"))?;
                let DeliveredDownloadOpen::Present { file, .. } =
                    open_delivered_for_message(&root, &session.key, reference, policy, message_id)?
                else {
                    eyre::bail!("retained delivery unavailable");
                };
                let mut bytes = Vec::new();
                file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
                ensure!(
                    bytes.len() as u64 <= limit,
                    "snapshot exceeds the byte limit"
                );
                bytes
            }
        };
        let path = Path::new(reference);
        let filename = path
            .file_name()
            .and_then(|value| value.to_str())
            .ok_or_else(|| eyre::eyre!("delivery has no filename"))?
            .to_owned();
        Ok((
            filename.clone(),
            wire::Snapshot::Artifact {
                filename,
                media_type: handlers::workspace_mime_type(path).to_owned(),
                content_base64: STANDARD.encode(bytes),
            },
        ))
    }
}

pub(crate) struct Owner {
    profile: String,
    key: String,
}

pub(crate) fn connection_owner(
    state: &AppState,
    identity: Option<&super::router::AuthIdentity>,
) -> Option<Owner> {
    state.ui_protocol.snapshot_sharing.get()?;
    let Some(super::router::AuthIdentity::User { id, .. }) = identity else {
        return None;
    };
    match current_owner(state, id) {
        Ok(Some(key)) => Some(Owner {
            profile: id.clone(),
            key,
        }),
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(%error, "snapshot share owner unavailable");
            None
        }
    }
}

pub(crate) fn advertise(capabilities: &mut octos_core::ui_protocol::UiProtocolCapabilities) {
    capabilities
        .supported_methods
        .extend(METHODS.map(str::to_owned));
    capabilities
        .supported_features
        .push(wire::FEATURE.to_owned());
}

pub(crate) async fn rpc(
    state: &Arc<AppState>,
    owner: Option<&Owner>,
    request: &octos_core::ui_protocol::RpcRequest<serde_json::Value>,
) -> Result<serde_json::Value, octos_core::ui_protocol::RpcError> {
    use octos_core::ui_protocol::RpcError;
    let owner = owner.ok_or_else(|| RpcError::method_not_supported(request.method.as_str()))?;
    manage(state, owner, &request.method, request.params.clone())
        .await
        .map_err(|error| {
            tracing::warn!(%error, "snapshot share request failed");
            RpcError::invalid_params("Snapshot share request could not be completed")
        })
}
