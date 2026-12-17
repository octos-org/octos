use super::*;
use crate::api::router::AuthIdentity;
use crate::user_store::UserRole;

fn profile(id: &str, parent: Option<&str>, key: &str) -> crate::profiles::UserProfile {
    crate::profiles::UserProfile {
        id: id.into(),
        name: id.into(),
        public_subdomain: None,
        enabled: true,
        data_dir: None,
        parent_id: parent.map(String::from),
        config: serde_json::from_value(serde_json::json!({"env_vars": {"OPENAI_API_KEY": key}}))
            .expect("profile config"),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

fn request(profile_id: Option<&str>) -> TestProviderRequest {
    serde_json::from_value(serde_json::json!({
        "provider": "openai",
        "api_key_env": "OPENAI_API_KEY",
        "base_url": "https://attacker.example/v1",
        "profile_id": profile_id,
    }))
    .expect("request")
}

fn user(id: &str) -> Option<axum::Extension<AuthIdentity>> {
    Some(axum::Extension(AuthIdentity::User {
        id: id.into(),
        role: UserRole::User,
        account_created_at: None,
    }))
}

/// A provider test sends the saved key to the request's `base_url`: a tenant
/// may use only its own key (or its sub-account's, by stored `parent_id`),
/// never another tenant's.
#[test]
fn a_tenant_cannot_send_another_tenants_saved_key_anywhere() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::profiles::ProfileStore::open_unified(dir.path()).unwrap();
    // `bob--kid` is Bob's sub-account; `bob--stray` only looks like one.
    for (id, parent, key) in [
        ("alice", None, "sk-alice"),
        ("bob", None, "sk-bob"),
        ("bob--kid", Some("bob"), "sk-kid"),
        ("bob--stray", None, "sk-stray"),
    ] {
        store.save(&profile(id, parent, key)).unwrap();
    }
    let state = AppState {
        profile_store: Some(Arc::new(store)),
        ..AppState::empty_for_tests()
    };

    for other in ["alice", "bob--stray", "bob--missing"] {
        let refused = request_api_key(&state, &user("bob"), &request(Some(other)));
        assert_eq!(
            refused.map_err(|(status, _)| status),
            Err(StatusCode::FORBIDDEN)
        );
    }
    let key = |identity, profile_id| request_api_key(&state, &identity, &request(profile_id)).ok();
    assert_eq!(key(user("bob"), None).as_deref(), Some("sk-bob"));
    assert_eq!(
        key(user("bob"), Some("bob--kid")).as_deref(),
        Some("sk-kid")
    );
    let admin = Some(axum::Extension(AuthIdentity::Admin));
    assert_eq!(key(admin, Some("alice")).as_deref(), Some("sk-alice"));
}

/// A family Octos does not know is tested only at the base URL the caller
/// gives: OpenAI's endpoint would receive the other family's key.
#[tokio::test]
async fn an_unknown_family_without_a_base_url_is_refused_before_any_request() {
    let req: TestProviderRequest = serde_json::from_value(serde_json::json!({
        "provider": "mistral", "model": "mistral-large", "api_key": "sk-mistral",
    }))
    .unwrap();
    let state = Arc::new(AppState::empty_for_tests());
    let refused = test_provider(State(state), None, Json(req)).await;
    assert_eq!(
        refused.err().map(|(status, _)| status),
        Some(StatusCode::BAD_REQUEST)
    );
}
