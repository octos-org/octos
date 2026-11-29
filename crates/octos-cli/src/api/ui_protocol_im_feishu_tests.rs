//! Drive the signed Feishu endpoint, an actual bound Chat, and a local Open API.
use super::super::{
    external_turns::tests::{restart, scripted, serve, unique},
    im_config::assemble,
    tests::test_support::CHAT_PROFILE,
};
use super::*;
use aes::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::net::TcpListener;

const KEY: &str = "fixture-encrypt-key";

async fn post_event(url: &str, id: &str, chat: &str, message: &str) {
    let now = Utc::now();
    let event = json!({
        "schema":"2.0","header":{"app_id":"cli_fixture","token":"fixture-token","event_type":"im.message.receive_v1"},
        "event":{"sender":{"sender_type":"user","sender_id":{"open_id":"ou_owner"}},
            "message":{"message_id":id, "chat_id":chat, "chat_type":"p2p","message_type":"text",
            "create_time":now.timestamp_millis().to_string(),"content":json!({"text":message}).to_string()}}
    });
    let iv = [3; 16];
    let encrypted = cbc::Encryptor::<aes::Aes256>::new(&Sha256::digest(KEY), &iv.into())
        .encrypt_padded_vec_mut::<Pkcs7>(event.to_string().as_bytes());
    let body = json!({"encrypt":STANDARD.encode([iv.as_slice(), &encrypted].concat())}).to_string();
    let stamp = now.timestamp().to_string();
    let sign = Sha256::digest(format!("{stamp}nonce{KEY}{body}"));
    let response = reqwest::Client::new()
        .post(url)
        .header("X-Lark-Request-Timestamp", stamp)
        .header("X-Lark-Request-Nonce", "nonce")
        .header("X-Lark-Signature", format!("{sign:x}"))
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

type Replies = tokio::sync::mpsc::UnboundedSender<(String, String)>;

async fn reply(
    State(replies): State<Replies>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
    Json(value): Json<Value>,
) -> Json<Value> {
    assert_eq!(headers["Authorization"], "Bearer tenant-token");
    assert_eq!(value["msg_type"], "text");
    let body: Value = serde_json::from_str(value["content"].as_str().unwrap()).unwrap();
    replies
        .send((id, body["text"].as_str().unwrap().to_owned()))
        .unwrap();
    Json(json!({"code": 0, "data": {"message_id": "om_reply"}}))
}

async fn expect_reply(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<(String, String)>,
    id: &str,
    text: &str,
) {
    let (parent, body) = tokio::time::timeout(Duration::from_secs(15), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((parent.as_str(), body.as_str()), (id, text));
}

#[tokio::test]
async fn signed_feishu_dm_replies_once_across_restart() {
    let (dir, _guard) = crate::runtime::chat_workspace::tempdir_with_hidden_guard();
    let model = scripted();
    let session = unique("feishu");
    let cfg: Vec<crate::config::ServeImChannel> = serde_json::from_value(json!([{"type":"feishu","app_id":"cli_fixture","app_secret_env":"SECRET",
        "encrypt_key_env":"KEY","verification_token_env":"TOKEN","webhook_port":0,"allowed_senders":["ou_owner"],
        "bindings":[{"chat":"oc_bound","sender":"ou_owner","profile":CHAT_PROFILE,"session":session.0}]}])).unwrap();
    let env = |key: &str| match key {
        "SECRET" => Some("fixture-secret".into()),
        "KEY" => Some(KEY.into()),
        "TOKEN" => Some("fixture-token".into()),
        _ => None,
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let token = post(|Json(creds): Json<Value>| async move {
        assert_eq!(
            creds,
            json!({"app_id":"cli_fixture","app_secret":"fixture-secret"})
        );
        Json(json!({"code":0,"tenant_access_token":"tenant-token"}))
    });
    let api = Router::new()
        .route("/auth/v3/tenant_access_token/internal", token)
        .route("/im/v1/messages/{id}/reply", post(reply))
        .with_state(tx);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_url = format!("http://{}", listener.local_addr().unwrap());
    let fake = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let owners = tempfile::tempdir().unwrap();
    for (id, text) in [("om_first", "first"), ("om_second", "second")] {
        let first = id == "om_first";
        let fx = if first {
            serve(dir.path(), model.clone()).await
        } else {
            restart(dir.path(), model.clone()).await
        };
        if first {
            fx.chat(&session).await;
        }
        let mut service = assemble(
            &fx.state,
            &cfg,
            env,
            owners.path(),
            "serve",
            |_, _| panic!("unexpected Telegram bot"),
            &api_url,
        )
        .await
        .unwrap();
        let url = format!(
            "http://{}/webhook/event",
            service.callbacks[0].0.local_addr().unwrap()
        );
        service.listen_feishu();
        if !first {
            post_event(&url, "om_first", "oc_bound", "first").await;
        }
        post_event(&url, id, "oc_bound", text).await;
        expect_reply(&mut rx, id, &format!("reply: {text}")).await;
        post_event(&url, id, "oc_bound", text).await;
        post_event(&url, "om_other", "oc_other", "unbound").await;
        expect_reply(&mut rx, "om_other", "This chat is not linked to octos.").await;
    }
    assert_eq!(*model.prompts.lock().unwrap(), ["first", "second"]);
    fake.abort();
}
