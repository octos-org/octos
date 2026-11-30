//! UPCR-2026-R1EFC56A3: one server-created workspace per chat.
use super::test_support::CHAT_PROFILE as PROFILE;
use super::*;
use crate::runtime::chat_workspace;
use octos_core::ui_protocol::{
    PermissionNetworkPolicy, PermissionProfileMode, PermissionProfileSetParams, methods,
    rpc_error_codes,
};

/// T-0700: the profile fixture's cleanup handle unregisters the chats root
/// it registered — a finished test must not leave a registered root whose
/// folder another test's backend would refuse to account for once the
/// tempdir is gone (the bwrap / AppContainer "cannot be accounted for"
/// failures under parallel suites).
#[tokio::test]
async fn fixture_cleanup_unregisters_the_profile_chats_root() {
    let temp = tempfile::tempdir().unwrap();
    // Registration stores the CANONICAL root — on Windows that is the
    // verbatim `\\?\C:\…` form, so compare against the canonical temp
    // path, not the lexical one.
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let reserved = chat_workspace::reserved_folders();
    let registered_under = |root: &Path| {
        reserved
            .folders()
            .into_iter()
            .filter(|folder| folder.starts_with(root))
            .count()
    };
    {
        let (_state, _profile, cleanup) =
            state_with_profile_llm(temp.path(), "t0700", unused_llm()).await;
        assert!(registered_under(&root) > 0);
        drop(cleanup);
        assert_eq!(registered_under(&root), 0);
    }
}

#[tokio::test]
async fn chat_workspace_is_created_once_bound_to_its_chat_and_deleted_with_it() {
    let (temp, _hidden) = chat_workspace::tempdir_with_hidden_guard();
    let (state, profile, _cleanup) =
        state_with_profile_llm(temp.path(), PROFILE, unused_llm()).await;
    let on = ConnectionUiFeatures {
        session_chat_workspace_v1: true,
        session_workspace_cwd: true,
        ..Default::default()
    };
    let (a, b, code) = (chat_key("a"), chat_key("b"), chat_key("code"));
    let create = json!({ "session_id": a, "profile_id": PROFILE });
    let request = RpcRequest::new("create-1", methods::SESSION_CHAT_CREATE, create);
    let gated = route_rpc_command(request.clone(), ConnectionUiFeatures::default());
    assert_eq!(
        gated.unwrap_err().code,
        rpc_error_codes::METHOD_NOT_SUPPORTED
    );
    assert!(matches!(
        route_rpc_command(request, on),
        Ok(UiCommand::SessionChatCreate(_))
    ));

    let root_a = create_chat(&state, a.clone()).await.expect("chat a");
    assert_eq!(create_chat(&state, a.clone()).await, Ok(root_a.clone()));
    let root_b = create_chat(&state, b.clone()).await.expect("chat b");
    assert_ne!(root_a, root_b);
    let chats = std::fs::canonicalize(profile.data_dir.join("chats")).unwrap();
    for root in [&root_a, &root_b] {
        assert_eq!(root.parent(), Some(chats.as_path()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(root).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", root.display());
        }
    }
    record_session(&state, code.clone()).await;
    for (id, expected) in [
        (code.clone(), "session_exists"),
        (SessionKey(format!("{a}#topic")), "chat_session_id_invalid"),
        (
            SessionKey::with_profile("other", "api", "a"),
            "chat_session_id_invalid",
        ),
    ] {
        assert_eq!(create_chat(&state, id).await, Err(json!(expected)));
    }

    // A chat opens only in its own folder; no other session may open one.
    let open = |session_id: &SessionKey, cwd: Option<&Path>| {
        let params = SessionOpenParams {
            cwd: cwd.map(|cwd| cwd.display().to_string()),
            ..test_open_params(session_id.clone(), None)
        };
        requested_open_workspace(&state, on, Some(PROFILE), &params, false).map_err(error_kind)
    };
    assert_eq!(open(&a, None), Ok(Some(root_a.clone())));
    assert_eq!(open(&a, Some(&root_a)), Ok(Some(root_a.clone())));
    assert_eq!(
        open(&a, Some(&root_b)),
        Err(json!("chat_workspace_mismatch"))
    );
    // Its transcript's other spellings are refused; a case variant only where case folds.
    let folds = chats.with_file_name("CHATS").exists();
    let default = SessionKey(format!("{a}#default"));
    for (alias, refused) in [(default, true), (chat_key("A"), folds)] {
        let unavailable = refused.then(|| json!("chat_workspace_unavailable"));
        assert_eq!(open(&alias, None).err(), unavailable, "{alias}");
        let started = writable_runtime(&profile, &alias, temp.path()).await;
        assert_eq!(started.is_err(), refused, "{alias}");
    }
    // Nor in a chat's folder, or the data directory or `chats` folder that
    // holds them. A folder above the data directory stays open.
    let holders = [chats.clone(), profile.data_dir.clone()];
    assert!(open(&code, Some(temp.path())).is_ok());
    for cwd in [root_a.clone(), root_a.join("sub")]
        .into_iter()
        .chain(holders)
    {
        std::fs::create_dir_all(&cwd).unwrap();
        assert_eq!(
            open(&code, Some(&cwd)),
            Err(json!("chat_workspace_reserved"))
        );
    }

    // Read-only and offline by default; never the network or the host.
    let permission = effective_session_permission_state(&state, &a, None)
        .unwrap()
        .selection;
    assert_eq!(permission.mode, PermissionProfileMode::ReadOnly);
    assert_eq!(permission.network, PermissionNetworkPolicy::Deny);
    let set = |mode, network| {
        let state = state.clone();
        let b = b.clone();
        async move {
            permission_profile_set_result(
                &state,
                PermissionProfileSetParams {
                    session_id: b,
                    update: octos_core::ui_protocol::PermissionProfileUpdate {
                        mode,
                        network,
                        approval_policy: None,
                    },
                    runtime_mode: None,
                },
                None,
                None,
            )
            .await
            .map(|set| set.current.mode)
            .map_err(error_kind)
        }
    };
    let bound = Err(json!("chat_permission_bound"));
    let full = Some(PermissionProfileMode::DangerFullAccess);
    assert_eq!(set(None, Some(PermissionNetworkPolicy::Allow)).await, bound);
    assert_eq!(set(full, None).await, bound);
    let write = PermissionProfileMode::WorkspaceWrite;
    assert_eq!(set(Some(write), None).await, Ok(write));

    let list = |features| {
        let params = SessionListParams {
            work_mode: Some(WorkMode::Chat),
            profile_id: Some(PROFILE.into()),
            ..Default::default()
        };
        let state = Arc::clone(&state);
        async move { chat_session_list(&state, None, features, &params).await }
    };
    let listed = list(on).await.unwrap();
    let rows = listed["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for (id, root) in [(&a, &root_a), (&b, &root_b)] {
        let row = rows.iter().find(|row| row["id"] == json!(id)).unwrap();
        assert_eq!(
            (&row["workspace_root"], &row["work_mode"]),
            (&json!(root), &json!("chat"))
        );
    }
    assert_eq!(listed["work_mode"], "chat");
    let refused = list(ConnectionUiFeatures::default()).await.unwrap_err();
    assert_eq!(error_kind(refused), "feature_required");

    let delete = async |id| delete_session_as_admin(&state, id).await;
    let gone = |id: &SessionKey| matches!(chat_workspace::lookup(&profile.data_dir, id), Ok(None));
    // So is one there before the chat; storage that folds case refuses the chat.
    let report = record_session(&state, chat_key("Report")).await;
    let created = create_chat(&state, chat_key("report")).await.err();
    assert_eq!(created, folds.then(|| json!("session_exists")));
    assert_eq!(open(&report, None).err(), None);
    // Deleting another topic of the chat's id, its own session, keeps the chat.
    let notes = record_session(&state, SessionKey(format!("{a}#notes"))).await;
    assert!(delete(&notes).await.is_success() && root_a.is_dir() && !gone(&a));
    // A folder that cannot be removed fails the delete and leaves the whole
    // chat, transcript included, so deleting it again retries.
    chat_workspace::FAIL_FOLDER_REMOVAL.with(|fail| fail.set(true));
    assert!(delete(&a).await.is_server_error());
    chat_workspace::FAIL_FOLDER_REMOVAL.with(|fail| fail.set(false));
    let transcript = octos_bus::SessionHandle::session_exists(&profile.data_dir, &a);
    assert!(root_a.is_dir() && !gone(&a) && transcript);
    // T-0793 (N12 P1): the chat's snapshot store must not survive the delete.
    let snap = profile
        .data_dir
        .join("snapshots")
        .join(octos_agent::snapshot::workspace_hash(&root_a));
    std::fs::create_dir_all(snap.join("objects")).unwrap();
    std::fs::write(snap.join("objects/aa"), "FAKE_CHAT_MARKER_T0793").unwrap();
    let snap_b = profile
        .data_dir
        .join("snapshots")
        .join(octos_agent::snapshot::workspace_hash(&root_b));
    std::fs::create_dir_all(&snap_b).unwrap();
    assert!(delete(&a).await.is_success() && gone(&a));
    assert!(!root_a.exists());
    assert!(!snap.exists(), "the deleted chat's snapshot store survived");
    assert!(
        root_b.is_dir() && snap_b.is_dir(),
        "another chat lost its store"
    );

    // A recorded chat whose folder is gone, or is a symlink, stays a chat: it
    // is refused, never run elsewhere, keeps its limits, and still deletes.
    let elsewhere = temp.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::remove_dir_all(&root_b).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&elsewhere, &root_b).unwrap();
    let unavailable = json!("chat_workspace_unavailable");
    assert_eq!(open(&b, Some(&elsewhere)), Err(unavailable.clone()));
    assert_eq!(
        create_chat(&state, b.clone()).await,
        Err(unavailable.clone())
    );
    assert_eq!(set(full, None).await, Err(json!("runtime_unavailable")));
    assert!(writable_runtime(&profile, &b, &elsewhere).await.is_err());
    // BH3GEI r4: the broken folder's legacy store still goes (record-derived, never the symlink).
    let snap_broken = profile
        .data_dir
        .join("snapshots")
        .join(octos_agent::snapshot::workspace_hash(&root_b));
    std::fs::create_dir_all(&snap_broken).unwrap();
    assert!(delete(&b).await.is_success() && gone(&b));
    assert!(elsewhere.is_dir() && !root_b.exists());
    assert!(!snap_broken.exists(), "broken-folder store survived");
}

/// T-0718: a skill installed by an EXTERNAL process (`octos skills` CLI)
/// after the runtime was assembled must be visible to the next
/// session-runtime lookup without a Core restart — and gone after removal.
#[tokio::test]
async fn hot_installed_skill_reaches_the_next_session_lookup_without_restart() {
    let (temp, _hidden) = chat_workspace::tempdir_with_hidden_guard();
    let (mut state, profile, _cleanup) =
        state_with_profile_llm(temp.path(), PROFILE, unused_llm()).await;
    with_profile_store(&mut state, &temp.path().join("store"), &profile);
    let has_skill =
        |rt: &Arc<crate::runtime::ProfileRuntime>| rt.system_prompt.contains("hot-skill-iris");
    let before = ensure_session_profile_runtime(&state, Some(PROFILE))
        .await
        .unwrap()
        .unwrap();
    assert!(!has_skill(&before));

    // The "external install": plain filesystem writes, no in-process event.
    let skill = profile.data_dir.join("skills").join("hot-skill-iris");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: hot-skill-iris\ndescription: hot iris\n---\nUse LOCAL-SKILL-IRIS-713.",
    )
    .unwrap();
    let after_install = ensure_session_profile_runtime(&state, Some(PROFILE))
        .await
        .unwrap()
        .unwrap();
    assert!(
        has_skill(&after_install),
        "the next lookup must see the externally installed skill"
    );

    std::fs::remove_dir_all(&skill).unwrap();
    let after_remove = ensure_session_profile_runtime(&state, Some(PROFILE))
        .await
        .unwrap()
        .unwrap();
    assert!(!has_skill(&after_remove), "a removed skill stops injecting");
}

/// TEST-DIET category 3: a chat's tools refuse `../`, absolute paths and
/// symlinks that lead out of the chat's folder.
#[tokio::test]
async fn chat_tools_cannot_leave_the_chat_folder() {
    let (temp, _hidden) = chat_workspace::tempdir_with_hidden_guard();
    chat_workspace::install_missing_root_healer();
    let (mut state, profile, _cleanup) =
        state_with_profile_llm(temp.path(), PROFILE, unused_llm()).await;
    with_profile_store(&mut state, &temp.path().join("store"), &profile);
    let (a, b) = (chat_key("a"), chat_key("b"));
    let root_a = create_chat(&state, a.clone()).await.expect("chat a");
    let root_b = create_chat(&state, b.clone()).await.expect("chat b");
    std::fs::write(root_a.join("note.txt"), "mine").unwrap();
    std::fs::write(root_b.join("secret.txt"), "theirs").unwrap();
    std::fs::write(profile.data_dir.join("profile.txt"), "profile").unwrap();
    let research = profile.data_dir.join("research");
    std::fs::create_dir_all(&research).unwrap();
    std::fs::write(research.join("shared.txt"), "shared").unwrap();
    let b_name = root_b.file_name().unwrap().to_string_lossy().into_owned();
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut escapes = vec![
        format!("../{b_name}/secret.txt"),
        "../../profile.txt".to_owned(),
        "../../research/shared.txt".to_owned(),
        research.join("shared.txt").display().to_string(),
        root_b.join("secret.txt").display().to_string(),
        profile.data_dir.join("profile.txt").display().to_string(),
    ];
    // The symlinks into the other chat exist only on unix.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root_b.join("secret.txt"), root_a.join("leak.txt")).unwrap();
        std::os::unix::fs::symlink(&root_b, root_a.join("other")).unwrap();
        escapes.extend(["leak.txt".to_owned(), "other/secret.txt".to_owned()]);
    }

    // Even a write-enabled chat runs in its folder with the chat tools only,
    // and its transcript stays out of the folder.
    let runtime = writable_runtime(&profile, &a, &root_b)
        .await
        .expect("chat runtime");
    assert_eq!(
        std::fs::canonicalize(&runtime.workspace_root).unwrap(),
        root_a
    );
    assert_eq!(runtime.sessions_root, profile.data_dir);
    let names = runtime.tools.tool_names();
    assert!(names.contains(&"read_file".to_owned()), "{names:?}");
    for name in &names {
        assert!(
            chat_workspace::CHAT_TOOLS.contains(&name.as_str()),
            "{name}"
        );
    }
    let run = |name: &'static str, args: Value| run_tool(&runtime, name, args);
    let read = run("read_file", json!({ "path": "note.txt" })).await;
    assert!(read.is_ok_and(|output| output.contains("mine")));
    let write = run(
        "write_file",
        json!({ "path": "draft.txt", "content": "ok" }),
    )
    .await;
    assert!(
        write.is_ok() && root_a.join("draft.txt").is_file(),
        "{write:?}"
    );
    // Neither read_file nor write_file gets through `path`.
    let refused = async |path: &str| {
        let read = run("read_file", json!({ "path": path })).await;
        let write = run("write_file", json!({ "path": path, "content": "planted" })).await;
        read.is_err() && write.is_err()
    };
    for path in &escapes {
        assert!(refused(path).await, "{path}");
    }
    assert_eq!(
        std::fs::read_to_string(root_b.join("secret.txt")).unwrap(),
        "theirs"
    );
    assert_eq!(
        std::fs::read_to_string(profile.data_dir.join("profile.txt")).unwrap(),
        "profile"
    );

    // A session rooted above the profiles' data directories reads its own
    // files but no profile's chat files, even those of one started later.
    std::fs::write(temp.path().join("project.txt"), "project").unwrap();
    let code = writable_runtime(&profile, &chat_key("code"), temp.path()).await;
    let code = code.expect("code runtime");
    let theirs = other_profile_chat_file(temp.path(), "t0596b").await;
    let project = run_tool(&code, "read_file", json!({ "path": "project.txt" })).await;
    assert!(project.is_ok_and(|output| output.contains("project")));
    let secret = root_b.join("secret.txt");
    let top = std::fs::canonicalize(temp.path()).unwrap();
    let below = secret.strip_prefix(&top).unwrap().to_path_buf();
    let other_below = theirs.strip_prefix(&top).unwrap().to_path_buf();
    // Neither `read_file` nor `diff_edit`, which resolves paths itself,
    // reaches them.
    let diff = "@@ -1,1 +1,1 @@\n-theirs\n+planted\n";
    for path in [&secret, &below, &theirs, &other_below] {
        let read = run_tool(&code, "read_file", json!({ "path": path })).await;
        let edit = run_tool(&code, "diff_edit", json!({ "path": path, "diff": diff })).await;
        assert!(read.is_err() && edit.is_err(), "{read:?} {edit:?}");
    }
    let found = run_tool(&code, "grep", json!({ "pattern": "theirs|project" })).await;
    let found = found.unwrap();
    assert!(
        found.contains("project.txt") && !found.contains("secret"),
        "{found}"
    );
    // Nor does its shell, in the profile's sandbox or in none: the sandbox
    // hides the chats folders, or the command refuses to run. No chat's record
    // is rewritten, and renaming a folder on the way to one does not uncover
    // it for the next command.
    let record = root_b.with_extension("json");
    let first = below.iter().next().unwrap().to_string_lossy();
    let renamed = Path::new("moved").join(below.iter().skip(1).collect::<PathBuf>());
    let commands = [
        format!(
            "cat project.txt {} {}; echo planted > {}",
            below.display(),
            other_below.display(),
            record.strip_prefix(&top).unwrap().display()
        ),
        format!("mv {first} moved"),
        format!("cat {}", renamed.display()),
    ];
    let unconfined = unconfined_runtime(&profile, &chat_key("code"), temp.path()).await;
    for shell in [code.clone(), unconfined.expect("unconfined runtime")] {
        let said = shell_says(&shell, &commands).await;
        let hidden = said.contains("project") || said.contains("cannot hide");
        assert!(hidden && !said.contains("theirs"), "{said}");
    }
    let record = std::fs::read_to_string(&record).unwrap();
    assert!(!record.contains("planted"), "{record}");
    // From a folder beside them only the sandbox stands between the shell and
    // the chats: with none, every command refuses.
    let beside = temp.path().join("beside");
    std::fs::create_dir(&beside).unwrap();
    let reach = [format!("cat {} {}", secret.display(), theirs.display())];
    let none = unconfined_runtime(&profile, &chat_key("code"), &beside).await;
    let said = shell_says(&none.expect("unconfined runtime"), &reach).await;
    assert!(
        said.contains("cannot hide") && !said.contains("theirs"),
        "{said}"
    );
    let sandboxed = writable_runtime(&profile, &chat_key("code"), &beside).await;
    let said = shell_says(&sandboxed.expect("code runtime"), &reach).await;
    assert!(!said.contains("theirs"), "{said}");
    // A command that starts before a host's first chat never reads it while
    // it runs: a sandbox hides the still-empty chats folder for the command's
    // lifetime, and with no sandbox the command never starts.
    let chats = top.join("fresh/chats");
    std::fs::create_dir_all(&chats).unwrap();
    let reserved = octos_core::HiddenFolders::default();
    reserved.add(chats.clone()).unwrap();
    let reach = format!("sleep 1; cat {}/*/secret.txt", chats.display());
    let running = [false, true].map(|enabled| {
        let hidden_folders = Some(reserved.clone());
        let config = octos_agent::SandboxConfig {
            enabled,
            hidden_folders,
            ..Default::default()
        };
        let mut command = octos_agent::create_sandbox(&config).wrap_command(&reach, &top);
        let piped = std::process::Stdio::piped;
        command.stdout(piped()).stderr(piped()).spawn().unwrap()
    });
    std::fs::create_dir(chats.join("first")).unwrap();
    std::fs::write(chats.join("first/secret.txt"), "theirs").unwrap();
    for (enabled, child) in [false, true].into_iter().zip(running) {
        let ran = child.wait_with_output().await.unwrap();
        let said = String::from_utf8_lossy(&[ran.stdout, ran.stderr].concat()).into_owned();
        assert!(
            (enabled || said.contains("cannot hide")) && !said.contains("theirs"),
            "{said}"
        );
    }
    std::fs::remove_dir_all(top.join("fresh")).unwrap();
    // Workspace snapshots leave them out whatever the workspace's ignore rules
    // say, and a restore never writes them back, even from a snapshot taken
    // before they were hidden.
    std::fs::write(top.join(".gitignore"), "!**/chats/\n!**/chats/**\n").unwrap();
    let draft = root_b.join("draft.txt");
    std::fs::write(&draft, "draft one").unwrap();
    let hiding =
        snapshot_manager(&profile, &top).with_hidden_folders(chat_workspace::reserved_folders());
    let hidden = hiding.take_snapshot("hidden").unwrap();
    let old = snapshot_manager(&profile, &top)
        .take_snapshot("unhidden")
        .unwrap();
    assert!(snapshot_files(&hiding, &old).contains("draft.txt"));
    std::fs::write(&draft, "draft two").unwrap();
    hiding.restore(&old).unwrap();
    assert_eq!(std::fs::read_to_string(&draft).unwrap(), "draft two");
    for id in [hidden, hiding.take_snapshot("after").unwrap()] {
        let files = snapshot_files(&hiding, &id);
        assert!(
            files.contains("project.txt") && !files.contains("chats/"),
            "{files}"
        );
    }
    std::fs::remove_file(top.join(".gitignore")).unwrap();
    // So do the session file RPCs, on the root `session/open` bound.
    let code_id = chat_key("code");
    session_workspaces().set_resolved(PROFILE, code_id.clone(), top, None);
    let owner = memory_user(PROFILE);
    let own = read_session_file(&state, &owner, &code_id, Path::new("project.txt")).await;
    assert!(own.is_ok(), "{own:?}");
    let denied = read_session_file(&state, &owner, &code_id, &other_below).await;
    assert_eq!(
        denied.map(|read| read.content_base64).map_err(error_kind),
        Err(json!("chat_workspace_reserved"))
    );
    let listed = list_session_files(&state, &owner, &code_id).await;
    assert!(
        listed.contains("project.txt") && !listed.contains("secret"),
        "{listed}"
    );

    // Downloads and the file list reach a chat's files, this profile's or one
    // nested in it, only for that chat: by handle, path or workspace path.
    let nested = other_profile_chat_file(&profile.data_dir, "t0596c").await;
    let [handle, nested] = [&secret, &nested].map(|file| profile_handle(&profile, file));
    let (absolute, below) = (secret.display().to_string(), below.display().to_string());
    let download = async |session, path| download_file(&state, &owner, session, path).await;
    for path in [&handle, &absolute, &nested] {
        for session in [None, Some(&code_id), Some(&a)] {
            assert!(download(session, path).await.is_err(), "{session:?} {path}");
        }
    }
    assert!(download(Some(&code_id), &below).await.is_err());
    for path in [&handle, &absolute, "secret.txt"] {
        let got = download(Some(&b), path).await;
        assert_eq!(got.as_deref(), Ok(&b"theirs"[..]), "{path}");
    }
    let listed = list_profile_files(&state, &owner, &format!("chats,.,chats/{b_name}")).await;
    assert!(
        listed.contains("profile.txt") && !listed.contains("secret"),
        "{listed}"
    );

    // `send_file` as a chat turn builds it, pinned to the folder the runtime
    // was admitted with: the chat's folder, not even the shared uploads root.
    let uploads = octos_core::file_handle::temp_upload_root();
    std::fs::create_dir_all(&uploads).unwrap();
    let upload = tempfile::tempdir_in(&uploads).unwrap();
    std::fs::write(upload.path().join("up.txt"), "upload").unwrap();
    let sent_escapes = [upload.path().join("up.txt").display().to_string()];
    let (tx, mut queued) = mpsc::channel(8);
    let chat_send_file = || {
        let admitted = runtime.chat_root.clone().expect("a chat runtime");
        let (root, records) = (&runtime.workspace_root, &runtime.chat_records_dir);
        turn_send_file_tool(tx.clone(), root, &[], Some(admitted), records, &a.0)
    };
    let sends = async |tool: &octos_agent::SendFileTool, path: &str| {
        let args = json!({ "file_path": path });
        let sent = octos_agent::tools::Tool::execute(tool, &args).await;
        sent.unwrap().success
    };
    let send_file = chat_send_file();
    assert!(sends(&send_file, "note.txt").await, "send_file note.txt");
    for path in escapes.iter().chain(&sent_escapes) {
        assert!(!sends(&send_file, path).await, "send_file {path}");
    }
    // A Code turn's delivers from the profile folder, but not from its chats.
    let (extras, records) = ([profile.data_dir.clone()], &code.chat_records_dir);
    let (code_root, id) = (&code.workspace_root, &code_id.0);
    let code_send_file = turn_send_file_tool(tx.clone(), code_root, &extras, None, records, id);
    let profile_txt = profile.data_dir.join("profile.txt").display().to_string();
    assert!(sends(&code_send_file, &profile_txt).await, "{profile_txt}");
    for path in [&absolute, &handle, &below, &theirs.display().to_string()] {
        assert!(!sends(&code_send_file, path).await, "Code send_file {path}");
    }

    // An open chat whose folder is swapped for a symlink out of the profile:
    // the cached runtime is refused, the tools it built, or a turn on it
    // builds after the swap, stay pinned to the real folder, and a delivery
    // queued before the swap copies nothing from the replacement.
    #[cfg(unix)]
    {
        let outside = tempfile::tempdir().unwrap();
        for name in ["secret.txt", "note.txt"] {
            std::fs::write(outside.path().join(name), "outside").unwrap();
        }
        let (permissions, cache) = (runtime.permissions, &state.session_cache);
        let epoch = cache.session_generation(&a);
        let open = async || {
            let hint = Some(root_a.clone());
            cache
                .get_or_init_with_permissions(&profile, a.clone(), hint, permissions, epoch)
                .await
        };
        open().await.expect("cached chat runtime");
        std::fs::rename(&root_a, temp.path().join("moved")).unwrap();
        std::os::unix::fs::symlink(outside.path(), &root_a).unwrap();
        assert!(
            open().await.is_err(),
            "a cached chat with a replaced folder"
        );
        assert!(refused("secret.txt").await && refused("x.txt").await);
        assert!(!outside.path().join("x.txt").exists());
        for tool in [send_file, chat_send_file()] {
            let sent = sends(&tool, "secret.txt").await;
            assert!(!sent, "send_file after the swap");
        }
        let delivery = queued.try_recv().expect("the queued note.txt delivery");
        let reference = delivery.media[0].clone();
        let (sessions, retention) = (&runtime.sessions, profile.artifact_retention);
        persist_send_file_delivery(sessions, &profile.data_dir, &a, "t", retention, delivery).await;
        let copy =
            octos_bus::session_artifacts::delivered_copy_path(&profile.data_dir, &a, &reference);
        assert!(!copy.exists(), "a download copy of {reference}");
    }
}

// T-0793 (N12 P1): a chat session never mounts the snapshot manager, even
// with profile snapshots enabled — no snapshot of a 0700 chat folder can
// land outside the hidden root. A code session keeps the feature.
#[tokio::test]
async fn a_chat_never_mounts_the_snapshot_manager() {
    let (temp, _hidden) = chat_workspace::tempdir_with_hidden_guard();
    let data_dir = temp.path().join("profiles").join(PROFILE).join("data");
    let mut profile = make_m11e_profile_with_llm_and_sandbox(
        PROFILE,
        &data_dir,
        unused_llm(),
        octos_agent::SandboxConfig::default(),
    )
    .await;
    Arc::get_mut(&mut profile).unwrap().snapshots = Some(octos_agent::SnapshotConfig {
        enabled: true,
        keep_last: 10,
    });
    let sessions = Arc::new(tokio::sync::Mutex::new(
        octos_bus::SessionManager::open(temp.path()).expect("session manager"),
    ));
    let mut profiles = std::collections::HashMap::new();
    profiles.insert(PROFILE.to_string(), profile.clone());
    let state = Arc::new(AppState {
        profiles,
        sessions: Some(sessions),
        ..AppState::empty_for_tests()
    });
    let chat = chat_key("no-snap");
    let root = create_chat(&state, chat.clone()).await.expect("chat");
    let runtime = writable_runtime(&profile, &chat, &root).await.unwrap();
    assert!(
        runtime.agent.snapshot_manager().is_none(),
        "a chat mounted the snapshot manager"
    );
    let code = chat_key("code-snap");
    let top = temp.path().join("code-ws");
    std::fs::create_dir_all(&top).unwrap();
    let runtime = writable_runtime(&profile, &code, &top).await.unwrap();
    assert!(
        runtime.agent.snapshot_manager().is_some(),
        "a code session lost snapshots"
    );
}

// T-0754 (T-0746 F-04): a fork child downloads attachments its inherited
// history references from the parent's chat folder; an unrelated chat and a
// plain session are still refused. RED pre-fix: the child got 403.
#[tokio::test]
async fn fork_child_downloads_the_parents_chat_attachments() {
    let (temp, _hidden) = chat_workspace::tempdir_with_hidden_guard();
    let (mut state, profile, _cleanup) =
        state_with_profile_llm(temp.path(), PROFILE, unused_llm()).await;
    with_profile_store(&mut state, &temp.path().join("store"), &profile);
    let parent = chat_key("parent");
    let root = create_chat(&state, parent.clone())
        .await
        .expect("parent chat");
    let attachment = root.join("alpha-output.md");
    std::fs::write(&attachment, "ALPHA").unwrap();
    // A forked child lives in the profile's per-user store with its
    // parent_key in the meta line, mirroring what session/fork persists.
    let child = SessionKey::with_profile(PROFILE, "api", "parent-fork");
    super::test_support::write_fork_child_session(
        &profile.data_dir,
        &child,
        &parent,
        &["alpha-output.md", "sub/att.png", "dup.txt"],
        &["alpha-output.md", "sub/att.png"],
        Some("late.txt"),
    )
    .unwrap();
    // An unrelated parent file created after the fork: the child must NOT
    // read it (alan0x P1 — the grant is reference-level, not folder-level).
    let unrelated = root.join("parent-only.txt");
    std::fs::write(&unrelated, "not inherited").unwrap();
    // alan0x r3: the reference names sub/att.png; the same-named file at
    // the ancestor ROOT is a different file and stays closed.
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("sub/att.png"), "referenced").unwrap();
    std::fs::write(root.join("att.png"), "unrelated").unwrap();
    let direct = octos_bus::SessionManager::session_parent_key(&profile.data_dir, &child);
    assert_eq!(direct.as_ref(), Some(&parent), "direct lineage");
    let owner = memory_user(PROFILE);
    let path = "alpha-output.md".to_string();
    // Parent and fork child read the attachment; an unrelated chat and a
    // plain (non-fork) session do not.
    for (session, expected) in [
        (Some(&parent), Ok(b"ALPHA".as_ref())),
        (Some(&child), Ok(b"ALPHA".as_ref())),
        (
            Some(&chat_key("other")),
            Err(axum::http::StatusCode::FORBIDDEN),
        ),
        (
            Some(&chat_key("plain")),
            Err(axum::http::StatusCode::FORBIDDEN),
        ),
    ] {
        let got = download_file(&state, &owner, session, &path).await;
        assert_eq!(got.as_deref().map_err(|err| *err), expected, "{session:?}");
    }
    // The child's own (empty) workspace files stay readable as before.
    record_session(&state, child.clone()).await;
    let download = download_file(&state, &owner, Some(&child), &path).await;
    assert_eq!(download.as_deref(), Ok(b"ALPHA".as_ref()));
    // Unreferenced parent files stay closed to the child; the parent still
    // reads its own.
    let unrelated_path = "parent-only.txt".to_string();
    assert_eq!(
        download_file(&state, &owner, Some(&child), &unrelated_path).await,
        Err(axum::http::StatusCode::FORBIDDEN)
    );
    assert_eq!(
        download_file(&state, &owner, Some(&parent), &unrelated_path)
            .await
            .as_deref(),
        Ok(b"not inherited".as_ref())
    );
    // alan0x r3: identity, not basename — sub/att.png serves, root att.png
    // does not.
    let sub = "sub/att.png".to_string();
    assert_eq!(
        download_file(&state, &owner, Some(&child), &sub)
            .await
            .as_deref(),
        Ok(b"referenced".as_ref())
    );
    let root_att = "att.png".to_string();
    assert_eq!(
        download_file(&state, &owner, Some(&child), &root_att).await,
        Err(axum::http::StatusCode::FORBIDDEN)
    );
    // alan0x r6: grants are bound to their source chat — the grandparent's
    // same-named file must not be served through the child's parent-bound
    // grant, and deleting the bound file must not fall back to it.
    let grandparent = chat_key("grandparent");
    let g_root = create_chat(&state, grandparent.clone()).await.unwrap();
    std::fs::write(g_root.join("dup.txt"), "grandparent's").unwrap();
    // P's own record names G as its parent, making the child nested.
    super::test_support::write_session_meta(&profile.data_dir, &parent, &grandparent).unwrap();
    std::fs::write(root.join("dup.txt"), "parent's").unwrap();
    let dup = "dup.txt".to_string();
    assert_eq!(
        download_file(&state, &owner, Some(&child), &dup)
            .await
            .as_deref(),
        Ok(b"parent's".as_ref()),
        "the grant must serve the BOUND source's file"
    );
    std::fs::remove_file(root.join("dup.txt")).unwrap();
    assert_eq!(
        download_file(&state, &owner, Some(&child), &dup).await,
        Err(axum::http::StatusCode::FORBIDDEN),
        "the grandparent's same-named file must not be substituted"
    );
    // alan0x r5: the grant is the server-owned fork_inherited_media list —
    // rows appended after the fork never expand it.
    std::fs::write(root.join("late.txt"), "post-fork only").unwrap();
    let late = "late.txt".to_string();
    assert_eq!(
        download_file(&state, &owner, Some(&child), &late).await,
        Err(axum::http::StatusCode::FORBIDDEN),
        "a post-fork reference widened the grant"
    );
}
