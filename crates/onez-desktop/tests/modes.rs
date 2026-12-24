//! Work modes in the desktop UI: mode locking once a conversation starts, checkpoint rollback,
//! and offscreen renders of the mode controls, dialogs and inspector views.

#![allow(clippy::field_reassign_with_default)]

use std::fs;
use std::path::PathBuf;

use cpui::{Context, Offscreen};
use onez_core::checkpoint::{CheckpointChange, CheckpointFile};
use onez_core::config::AppConfig;
use onez_core::session::Session;
use onez_core::types::{AgentMessage, UserContent, UserMessage};
use onez_core::{AppPaths, ModeState, SessionStore, WorkMode};
use onez_desktop::app::{OnezApp, Page, PendingRollback, RightTab, SettingsSection};
use onez_desktop::theme;

fn setup(tag: &str) -> (PathBuf, AppPaths, PathBuf, String) {
    let root = std::env::temp_dir().join(format!(
        "onez-desktop-modes-{tag}-{}",
        onez_core::util::new_id("t")
    ));
    let home = root.join("home");
    let workspace = root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(workspace.join("notes.txt"), "one\ntwo\n").unwrap();
    let paths = AppPaths::at(&home);

    let mut config = AppConfig::default();
    config.user_name = "tester".into();
    config.add_workspace(&workspace);
    config.save(&paths).unwrap();

    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Modes".into();
    session.messages = vec![AgentMessage::User(UserMessage::new(
        UserContent::Text(onez_core::prompt::wrap_user_query("整理笔记", false)),
        1,
    ))];
    store.save(&mut session).unwrap();
    config.last_session = Some(session.id.clone());
    config.save(&paths).unwrap();
    (root, paths, workspace, session.id)
}

#[test]
fn mode_locks_once_the_conversation_has_messages() {
    let (root, paths, _workspace, session_id) = setup("choice");
    let mut app = OnezApp::new(paths.clone());
    app.open_session(&session_id);
    assert_eq!(app.current_mode(), WorkMode::Collab);
    assert!(app.mode_locked());

    // A started conversation cannot switch modes; the choice is rejected with a toast.
    for target in [WorkMode::Ptc, WorkMode::Blank] {
        app.pending_toast = None;
        app.select_mode(target);
        assert_eq!(app.current_mode(), WorkMode::Collab);
        assert_eq!(
            app.session.as_ref().map(|s| s.id.clone()),
            Some(session_id.clone())
        );
        assert!(app
            .pending_toast
            .as_deref()
            .is_some_and(|toast| toast.contains("新建任务")));
    }

    // Starting a new task unlocks the mode picker and remembers the selected default.
    app.new_task();
    assert!(!app.mode_locked());
    app.select_mode(WorkMode::Ptc);
    assert_eq!(app.current_mode(), WorkMode::Ptc);
    assert_eq!(AppConfig::load_or_default(&paths).last_mode, WorkMode::Ptc);

    // An empty session moves freely between all modes.
    let new_id = app.ensure_session().expect("new session");
    assert_ne!(new_id, session_id);
    assert!(!app.mode_locked());
    assert_eq!(app.session.as_ref().unwrap().mode, WorkMode::Ptc);
    app.select_mode(WorkMode::Blank);
    assert_eq!(app.session.as_ref().unwrap().mode, WorkMode::Blank);
    assert_eq!(app.config.last_mode, WorkMode::Blank);
    app.select_mode(WorkMode::Collab);
    assert_eq!(app.session.as_ref().unwrap().mode, WorkMode::Collab);

    let _ = fs::remove_dir_all(root);
}

#[test]
fn rollback_entry_needs_a_snapshot_that_was_not_rolled_back() {
    let (root, paths, workspace, session_id) = setup("rollback");
    let mut app = OnezApp::new(paths.clone());
    app.open_session(&session_id);
    assert!(!app.can_rollback_run());
    app.begin_rollback_run();
    assert!(app.pending_rollback.is_none());

    let checkpoint = onez_core::checkpoint::create(&paths, &workspace, &session_id).unwrap();
    fs::write(workspace.join("notes.txt"), "one\n2\n").unwrap();
    fs::write(workspace.join("tool.py"), "print(1)\n").unwrap();
    {
        let session = app.session.as_mut().unwrap();
        session.mode = WorkMode::Ptc;
        session.mode_state.checkpoint = Some(checkpoint.commit.clone());
    }
    assert!(app.can_rollback_run());
    app.begin_rollback_run();
    let pending = app.pending_rollback.clone().expect("pending rollback");
    assert_eq!(pending.session_id, session_id);
    assert_eq!(
        pending.files,
        Ok(vec![
            CheckpointFile {
                path: "notes.txt".into(),
                change: CheckpointChange::Modified,
            },
            CheckpointFile {
                path: "tool.py".into(),
                change: CheckpointChange::Added,
            },
        ])
    );
    app.cancel_rollback_run();
    assert!(app.pending_rollback.is_none());

    app.session.as_mut().unwrap().mode_state.rolled_back = true;
    assert!(!app.can_rollback_run());

    let _ = fs::remove_dir_all(root);
}

#[test]
fn mode_controls_dialogs_and_inspector_render() {
    let (root, paths, workspace, session_id) = setup("render");
    let mut app = OnezApp::new(paths.clone());
    let mut t = theme::light_theme();
    t.motion = 0.0;
    let mut target = Offscreen::with_fonts(1280.0, 800.0, 1.0, &theme::fonts("", "")).unwrap();
    let mut ctx = Context::new(t);
    let mut frame = |app: &mut OnezApp| {
        ctx.frame(&mut target, app);
        ctx.frame(&mut target, app);
    };

    // Settings: the work mode section.
    app.navigate(Page::Settings);
    app.settings_section = SettingsSection::Modes;
    app.config.role = "游戏客户端开发".into();
    frame(&mut app);
    fs::create_dir_all(workspace.join(".1z")).unwrap();
    fs::write(workspace.join(".1z/role.md"), "负责战斗模块客户端").unwrap();
    frame(&mut app);

    // Conversation in each mode, with the Config inspector showing that mode's prompt.
    app.navigate(Page::Task);
    app.open_session(&session_id);
    app.right_tab = RightTab::Config;
    for mode in WorkMode::MENU_ORDER {
        app.session.as_mut().unwrap().mode = mode;
        frame(&mut app);
    }

    // PTC conversation with a snapshot: rollback banner, Changes from the snapshot, dialog.
    let checkpoint = onez_core::checkpoint::create(&paths, &workspace, &session_id).unwrap();
    fs::write(workspace.join("notes.txt"), "one\n2\nthree\n").unwrap();
    fs::write(workspace.join("tool.py"), "print(1)\n").unwrap();
    {
        let session = app.session.as_mut().unwrap();
        session.mode = WorkMode::Ptc;
        session.mode_state = ModeState {
            checkpoint: Some(checkpoint.commit.clone()),
            rolled_back: false,
        };
    }
    app.right_tab = RightTab::Changes;
    frame(&mut app);
    app.begin_rollback_run();
    assert!(app.pending_rollback.is_some());
    frame(&mut app);
    app.pending_rollback = Some(PendingRollback {
        session_id: session_id.clone(),
        files: Ok((0..20)
            .map(|index| CheckpointFile {
                path: format!("src/generated/module_{index}.rs"),
                change: match index % 3 {
                    0 => CheckpointChange::Added,
                    1 => CheckpointChange::Modified,
                    _ => CheckpointChange::Deleted,
                },
            })
            .collect()),
    });
    frame(&mut app);
    app.pending_rollback = Some(PendingRollback {
        session_id: session_id.clone(),
        files: Ok(Vec::new()),
    });
    frame(&mut app);
    app.pending_rollback = Some(PendingRollback {
        session_id: session_id.clone(),
        files: Err("检查点不存在".into()),
    });
    frame(&mut app);
    app.cancel_rollback_run();

    // Welcome page in a non-default mode.
    app.config.last_mode = WorkMode::Ptc;
    app.new_task();
    frame(&mut app);

    let snapshot = target.snapshot();
    let first = snapshot.pixels[0];
    assert!(snapshot.pixels.iter().any(|pixel| *pixel != first));

    let _ = fs::remove_dir_all(root);
}
