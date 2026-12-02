//! T-0988 (UPCR-2026-R9F618644): cleanup safety invariants.
#[test]
fn delete_snapshots_removes_only_the_planned_refs() {
    if std::process::Command::new("git")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let manager =
        octos_agent::SnapshotManager::new(temp.path().join("snapshots"), workspace.clone(), 10)
            .unwrap();
    std::fs::write(workspace.join("a.txt"), "v1").unwrap();
    let first = manager.take_snapshot("first").unwrap();
    std::fs::write(workspace.join("a.txt"), "v2").unwrap();
    let second = manager.take_snapshot("second").unwrap();
    let removed = manager
        .delete_snapshots(&[first.clone(), octos_agent::SnapshotId::new("0".repeat(40))])
        .unwrap();
    assert_eq!(removed, vec![first.clone()], "unknown ids are skipped");
    let remaining: Vec<String> = manager
        .list_snapshots()
        .unwrap()
        .iter()
        .map(|s| s.id.as_str().to_string())
        .collect();
    assert_eq!(remaining, vec![second.as_str().to_string()]);
}
