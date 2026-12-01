//! On-demand inventory of the two local model services (UPCR-2026-R86FDE405).
use std::{collections::HashSet, net::Ipv4Addr, time::Duration};

use futures::{SinkExt, StreamExt};
use reqwest::{Client, RequestBuilder, StatusCode};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    WebSocketStream, client_async_with_config,
    tungstenite::{Error as WsError, Message, protocol::WebSocketConfig},
};
use uuid::Uuid;

pub(super) const METHOD: &str = "onboarding/local_models";
const OLLAMA_TAGS: &str = "http://127.0.0.1:11434/api/tags";
const OLLAMA_SHOW: &str = "http://127.0.0.1:11434/api/show";
const LM_STUDIO_MODELS: &str = "http://127.0.0.1:1234/api/v1/models";
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_MODELS: usize = 64;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const SERVICE_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Serialize)]
struct Model {
    id: String,
    vision: Option<bool>,
    tools: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Available,
    Unreachable,
    AuthenticationRequired,
    InvalidResponse,
}

#[derive(Deserialize)]
struct Inventory<T> {
    models: Vec<T>,
}

impl<T> Inventory<T> {
    fn bounded(self) -> Result<Vec<T>, Status> {
        if self.models.len() > MAX_MODELS {
            return Err(Status::InvalidResponse);
        }
        Ok(self.models)
    }
}

async fn read<T: DeserializeOwned>(request: RequestBuilder) -> Result<T, Status> {
    let mut response = request.send().await.map_err(|_| Status::Unreachable)?;
    match response.status() {
        StatusCode::OK => {}
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            return Err(Status::AuthenticationRequired);
        }
        _ => return Err(Status::InvalidResponse),
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_RESPONSE_BYTES as u64)
    {
        return Err(Status::InvalidResponse);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Status::Unreachable)? {
        if chunk.len() > MAX_RESPONSE_BYTES - body.len() {
            return Err(Status::InvalidResponse);
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|_| Status::InvalidResponse)
}

#[derive(Deserialize)]
struct OllamaInfo {
    #[serde(default)]
    remote_model: String,
    #[serde(default)]
    remote_host: String,
    capabilities: Option<Vec<String>>,
}

impl OllamaInfo {
    fn remote(&self) -> bool {
        !self.remote_model.is_empty() || !self.remote_host.is_empty()
    }
}

#[derive(Deserialize)]
struct OllamaTag {
    name: String,
    #[serde(flatten)]
    info: OllamaInfo,
}

fn validate_id(id: &str) -> Result<(), Status> {
    if id.trim().is_empty()
        || id.len() > 512
        || id.starts_with('/')
        || id.contains('\\')
        || id.split('/').any(|part| matches!(part, "." | ".."))
        || id.contains(":/")
        || id.chars().any(char::is_control)
    {
        return Err(Status::InvalidResponse);
    }
    Ok(())
}

async fn ollama(client: &Client) -> Result<Vec<Model>, Status> {
    let inventory: Inventory<OllamaTag> = read(client.get(OLLAMA_TAGS)).await?;
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    for tag in inventory.bounded()? {
        validate_id(&tag.name)?;
        if tag.info.remote() || tag.name.ends_with(":cloud") || tag.name.ends_with("-cloud") {
            continue;
        }
        let info = if tag.info.capabilities.is_some() {
            tag.info
        } else {
            read(client.post(OLLAMA_SHOW).json(&json!({ "model": tag.name }))).await?
        };
        if info.remote() {
            continue;
        }
        let caps = info.capabilities.ok_or(Status::InvalidResponse)?;
        let has = |cap| caps.iter().any(|c| c == cap);
        if has("completion") && seen.insert(tag.name.clone()) {
            models.push(Model {
                id: tag.name,
                vision: Some(has("vision")),
                tools: Some(has("tools")),
            });
        }
    }
    Ok(models)
}

#[derive(Deserialize)]
struct StudioEntry {
    #[serde(rename = "type")]
    kind: String,
    key: String,
    capabilities: Option<StudioCapabilities>,
}

#[derive(Deserialize, Default)]
struct StudioCapabilities {
    vision: Option<bool>,
    trained_for_tool_use: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DownloadedModel {
    #[serde(rename = "type")]
    kind: String,
    model_key: String,
    // A missing field is not evidence of locality. Only an explicit null is.
    device_identifier: Value,
}

async fn studio_message(
    socket: &mut WebSocketStream<TcpStream>,
    request: Value,
) -> Result<Value, Status> {
    socket
        .send(Message::text(request.to_string()))
        .await
        .map_err(|_| Status::Unreachable)?;
    let message = socket
        .next()
        .await
        .ok_or(Status::Unreachable)?
        .map_err(|_| Status::InvalidResponse)?;
    let Message::Text(body) = message else {
        return Err(Status::InvalidResponse);
    };
    serde_json::from_str(body.as_str()).map_err(|_| Status::InvalidResponse)
}

// The REST inventory also serves LM Link clients. Cross-check the model key
// with the official SDK's read-only system.listDownloadedModels response.
async fn studio_local_keys() -> Result<HashSet<String>, Status> {
    let tcp = TcpStream::connect((Ipv4Addr::LOCALHOST, 1234))
        .await
        .map_err(|_| Status::Unreachable)?;
    let config = WebSocketConfig::default()
        .max_frame_size(Some(MAX_RESPONSE_BYTES))
        .max_message_size(Some(MAX_RESPONSE_BYTES));
    let (mut socket, _) = client_async_with_config("ws://127.0.0.1:1234/system", tcp, Some(config))
        .await
        .map_err(|error| match error {
            WsError::Http(response)
                if matches!(
                    response.status(),
                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
                ) =>
            {
                Status::AuthenticationRequired
            }
            _ => Status::InvalidResponse,
        })?;
    let hello = studio_message(
        &mut socket,
        json!({
            "authVersion": 1, "clientIdentifier": Uuid::new_v4(), "clientPasskey": Uuid::new_v4()
        }),
    )
    .await?;
    match hello["success"].as_bool() {
        Some(true) => {}
        Some(false) => return Err(Status::AuthenticationRequired),
        None => return Err(Status::InvalidResponse),
    }
    let response = studio_message(
        &mut socket,
        json!({
            "type": "rpcCall", "endpoint": "listDownloadedModels", "callId": 0
        }),
    )
    .await?;
    local_downloaded_keys(response)
}

fn local_downloaded_keys(mut response: Value) -> Result<HashSet<String>, Status> {
    if response["type"] != "rpcResult" || response["callId"] != 0 {
        return Err(Status::InvalidResponse);
    }
    let entries: Vec<DownloadedModel> =
        serde_json::from_value(response["result"].take()).map_err(|_| Status::InvalidResponse)?;
    if entries.len() > MAX_MODELS {
        return Err(Status::InvalidResponse);
    }
    let mut local = HashSet::new();
    let mut remote = HashSet::new();
    for entry in entries {
        if entry.kind != "llm" {
            continue;
        }
        match entry.device_identifier {
            Value::Null => {
                local.insert(entry.model_key);
            }
            Value::String(device) if !device.is_empty() => {
                remote.insert(entry.model_key);
            }
            _ => return Err(Status::InvalidResponse),
        }
    }
    local.retain(|id| !remote.contains(id));
    Ok(local)
}

async fn lm_studio(client: &Client) -> Result<Vec<Model>, Status> {
    let inventory: Inventory<StudioEntry> = read(client.get(LM_STUDIO_MODELS)).await?;
    let entries = inventory.bounded()?;
    if !entries.iter().any(|entry| entry.kind == "llm") {
        return Ok(Vec::new());
    }
    let mut local = tokio::time::timeout(REQUEST_TIMEOUT, studio_local_keys())
        .await
        .map_err(|_| Status::Unreachable)??;
    let mut models = Vec::new();
    for entry in entries {
        if entry.kind == "llm" && local.remove(&entry.key) {
            validate_id(&entry.key)?;
            let caps = entry.capabilities.unwrap_or_default();
            models.push(Model {
                id: entry.key,
                vision: caps.vision,
                tools: caps.trained_for_tool_use,
            });
        }
    }
    Ok(models)
}

async fn service(name: &str, probe: impl Future<Output = Result<Vec<Model>, Status>>) -> Value {
    let result = tokio::time::timeout(SERVICE_TIMEOUT, probe)
        .await
        .unwrap_or(Err(Status::Unreachable));
    let (status, models) = match result {
        Ok(models) => (Status::Available, models),
        Err(status) => (status, Vec::new()),
    };
    json!({ "service": name, "status": status, "models": models })
}

pub(super) async fn list() -> Value {
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(REQUEST_TIMEOUT)
        .build();
    let client = client.as_ref().ok();
    let (ollama, studio) = tokio::join!(
        service("ollama", async {
            ollama(client.ok_or(Status::Unreachable)?).await
        }),
        service("lm_studio", async {
            lm_studio(client.ok_or(Status::Unreachable)?).await
        }),
    );
    json!({ "services": [ollama, studio] })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unambiguously_local_chat_keys_are_eligible() {
        let model =
            |key, device: Value| json!({"type":"llm","modelKey":key,"deviceIdentifier":device});
        let reply = |result: Value| json!({"type":"rpcResult","callId":0,"result":result});
        let rows = json!([
            model("local", Value::Null), model("both", Value::Null),
            model("both", json!("peer")), model("linked", json!("peer")),
            {"type":"embedding","modelKey":"vectors","deviceIdentifier":null}
        ]);
        assert_eq!(
            local_downloaded_keys(reply(rows)).unwrap(),
            HashSet::from(["local".into()])
        );
        assert!(
            local_downloaded_keys(reply(json!([{"type":"llm","modelKey":"unknown"}]))).is_err()
        );
    }
}
