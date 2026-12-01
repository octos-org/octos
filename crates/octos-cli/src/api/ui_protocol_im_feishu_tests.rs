use super::super::{
    external_turns::tests::{scripted, serve, unique},
    im_config::assemble,
    tests::test_support::CHAT_PROFILE,
};
use super::*;
use sha2::{Digest, Sha256};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_json, header, path},
};

#[tokio::test]
async fn signed_private_message_replies_to_its_parent_once() {
    let (dir, _guard) = crate::runtime::chat_workspace::tempdir_with_hidden_guard();
    let model = scripted();
    let fx = serve(dir.path(), model.clone()).await;
    let session = unique("feishu");
    fx.chat(&session).await;
    let config: Vec<crate::config::ServeImChannel> = serde_json::from_value(json!([{
        "type": "feishu", "app_id": "cli_fixture4821", "webhook_port": 0,
        "app_secret_env": "SECRET", "encrypt_key_env": "KEY", "verification_token_env": "TOKEN",
        "allowed_senders": ["ou_owner"],
        "bindings": [{"chat": "oc_dm", "sender": "ou_owner", "profile": CHAT_PROFILE, "session": session.0}]
    }])).unwrap();
    let api = MockServer::start().await;
    let ok = |body: Value| ResponseTemplate::new(200).set_body_json(body);
    Mock::given(path("/auth/v3/tenant_access_token/internal"))
        .respond_with(ok(json!({"tenant_access_token": "fixture-token"})))
        .mount(&api)
        .await;
    let reply = Mock::given(path("/im/v1/messages/om_parent/reply"))
        .and(header("Authorization", "Bearer fixture-token"))
        .and(body_json(
            json!({"msg_type": "text", "content": json!({"text": "reply: hello"}).to_string()}),
        ))
        .respond_with(ok(json!({"code": 0, "data": {"message_id": "om_reply"}})))
        .expect(1)
        .mount_as_scoped(&api)
        .await;
    let mut service = assemble(
        &fx.state,
        &config,
        |_| Some("fixture".into()),
        dir.path(),
        "serve",
        |_, _| panic!("unexpected Telegram bot"),
        &api.uri(),
    )
    .await
    .unwrap();
    let address = service.callbacks[0].0.local_addr().unwrap();
    service.listen_feishu(&fx.state.im_status);
    let bot = fx.state.im_status.snapshot(Some(CHAT_PROFILE)).remove(0);
    assert_eq!(bot.account_label, "feishu…4821");
    assert_eq!(bot.state, octos_core::ui_protocol::ImBotState::Ok);

    let now = Utc::now();
    let body = json!({
        "header": {"app_id": "cli_fixture4821", "token": "fixture", "event_type": "im.message.receive_v1"},
        "event": {
            "sender": {"sender_type": "user", "sender_id": {"open_id": "ou_owner"}},
            "message": {"chat_id": "oc_dm", "chat_type": "p2p", "message_id": "om_parent",
                "create_time": now.timestamp_millis().to_string(), "message_type": "text",
                "content": json!({"text": "hello"}).to_string()}
        }
    }).to_string();
    let stamp = now.timestamp().to_string();
    let signature = Sha256::digest(format!("{stamp}noncefixture{body}"));
    let client = reqwest::Client::new();
    for _ in 0..2 {
        let response = client
            .post(format!("http://{address}/webhook/event"))
            .header("X-Lark-Request-Timestamp", &stamp)
            .header("X-Lark-Request-Nonce", "nonce")
            .header("X-Lark-Signature", format!("{signature:x}"))
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        reply.wait_until_satisfied(),
    )
    .await
    .unwrap();
    assert_eq!(*model.prompts.lock().unwrap(), ["hello"]);
}
