use super::*;

#[tokio::test]
async fn delete_retires_only_the_browser_for_the_selected_store() {
    use octos_agent::tools::browser::managed::{BrowserBinding, SessionBrowsers};
    let pool = SessionBrowsers::new(Default::default()).unwrap();
    let binding = |root: &str| BrowserBinding {
        profile: "owner".into(),
        session: "owner:api:one".into(),
        workspace: root.into(),
        store: root.into(),
    };
    let first = binding("one");
    let a = pool.for_store(first.clone());
    let b = pool.for_store(binding("two"));
    let (_, mut updates) = a.watch().unwrap();
    pool.session_deleted(&first.profile, &first.session, &first.store)
        .await;
    updates.changed().await.unwrap();
    assert_eq!(updates.borrow().reason, Some("session_deleted"));
    assert!(a.watch().is_none());
    assert!(b.state().reason.is_none());
    assert!(Arc::ptr_eq(&b, &pool.for_store(binding("two"))));
}
