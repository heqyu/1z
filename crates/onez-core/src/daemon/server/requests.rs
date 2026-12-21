//! RPC dispatch, validation and updates to session and runtime state.

use super::ServerState;
use crate::agent::{CompactionRequest, RunRequest};
use crate::config::AppConfig;
use crate::daemon::protocol::{ForkKind, Request, Response, RunSnapshot};
use crate::mode::WorkMode;
use crate::session::{Session, SessionStore};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// All socket commands enter here so lifecycle checks precede any mutation.
pub(super) fn dispatch(state: &ServerState, request: Request) -> Result<Response, String> {
    state
        .sessions
        .request(request, |request| execute_request(state, request))
}

fn lock_store(state: &ServerState) -> Result<std::sync::MutexGuard<'_, SessionStore>, String> {
    state
        .store
        .lock()
        .map_err(|_| "会话存储锁已损坏".to_string())
}

/// Moves `session` to `mode`. Once a session has messages, its work mode is locked.
fn apply_session_mode(session: &mut Session, mode: WorkMode) -> Result<(), String> {
    if session.mode == mode {
        return Ok(());
    }
    if !session.messages.is_empty() && !session.mode.can_switch_to(mode) {
        return Err(format!(
            "对话已开始，不能从「{}」模式切换到「{}」模式；请新建会话",
            session.mode.label(),
            mode.label()
        ));
    }
    session.mode = mode;
    Ok(())
}

fn execute_request(state: &ServerState, request: Request) -> Result<Response, String> {
    match request {
        Request::Ping => Ok(Response::Ok),
        Request::StartRun {
            session_id,
            workspace,
            text,
            images,
            disabled_mcps,
            disabled_skills,
            rewind_to,
            model_config,
            mode,
        } => {
            let mut text = text;
            let mut config = AppConfig::load_or_default(&state.paths);
            let session = {
                let store = lock_store(state)?;
                let mut session = store.try_load(&session_id)?.unwrap_or_else(|| {
                    let mut created = Session::new(&workspace);
                    created.id = session_id.clone();
                    created
                });
                if session.workspace.is_empty() {
                    session.workspace = workspace.to_string_lossy().to_string();
                }
                session.disabled_mcps = disabled_mcps.clone();
                session.disabled_skills = disabled_skills.clone();
                // Keep the session's remembered model choices when the run carries none
                // (legacy clients), otherwise store the client's per-session snapshot.
                if !model_config.is_empty() {
                    session.model_config = model_config;
                } else if session.model_config.is_empty() {
                    session.model_config = config.model_config_snapshot();
                }
                config.apply_session_model_config(&session.model_config);
                session.model = config.selected_model_key();
                // Validate the mode before committing a rewind. A full rewind makes the
                // conversation empty, so all modes are valid in that case.
                if rewind_to == Some(0) {
                    session.messages.clear();
                }
                if let Some(mode) = mode {
                    apply_session_mode(&mut session, mode)?;
                }
                if std::mem::take(&mut session.mode_state.rolled_back) {
                    // Tell the model that the files it remembers changing are back to the
                    // snapshot, with the message that follows the rollback.
                    text = format!("{}\n\n{text}", crate::mode::ROLLBACK_NOTICE);
                }
                if let Some(keep) = rewind_to {
                    store.rewind_session(&mut session, keep)?;
                } else {
                    store.save_meta(&mut session)?;
                }
                session
            };
            let run = RunRequest {
                session_id: session_id.clone(),
                workspace,
                history: session.messages.clone(),
                text,
                images,
                config,
                model_config: session.model_config.clone(),
                disabled_mcps,
                disabled_skills,
                mode: session.mode,
                mode_state: session.mode_state.clone(),
            };
            state
                .service
                .start_run_with_goal(run, session.goal.clone())?;
            // The session slot keeps even a very fast worker's first event behind this
            // publication. Failed starts never replace another run's live snapshot.
            state.hub.mutate(|hub_state| {
                let snapshot = RunSnapshot {
                    session_id: session_id.clone(),
                    ..RunSnapshot::default()
                };
                hub_state.runs.insert(session_id.clone(), snapshot);
                hub_state
                    .active_sessions
                    .insert(session_id, Arc::new(Mutex::new(session)));
            });
            Ok(Response::Ok)
        }
        Request::QueueMessage { session_id, text } => {
            state.service.queue_message(&session_id, text)?;
            Ok(Response::Ok)
        }
        Request::CancelQueued { session_id, index } => {
            state.service.cancel_queued(&session_id, index)?;
            Ok(Response::Ok)
        }
        Request::SteerQueued { session_id, index } => {
            state.service.steer_queued(&session_id, index)?;
            Ok(Response::Ok)
        }
        Request::InterruptQueued { session_id, index } => {
            state.service.interrupt_queued(&session_id, index)?;
            Ok(Response::Ok)
        }
        Request::BeginEditQueued {
            session_id,
            index,
            expected,
        } => {
            state
                .service
                .begin_edit_queued(&session_id, index, &expected)?;
            Ok(Response::Ok)
        }
        Request::CommitEditQueued {
            session_id,
            index,
            text,
        } => {
            state.service.commit_edit_queued(&session_id, index, text)?;
            Ok(Response::Ok)
        }
        Request::CancelEditQueued { session_id } => {
            state.service.cancel_edit_queued(&session_id)?;
            Ok(Response::Ok)
        }
        Request::InterruptAndSend { session_id, text } => {
            state.service.interrupt_and_send(&session_id, text)?;
            Ok(Response::Ok)
        }
        Request::Abort { session_id } => {
            state.service.abort(&session_id)?;
            Ok(Response::Ok)
        }
        Request::UpdateConfig { config } => {
            state.service.update_config(config);
            Ok(Response::Ok)
        }
        Request::SetSessionMcp {
            session_id,
            disabled_mcps,
        } => {
            let updated = {
                let store = lock_store(state)?;
                let mut session = store
                    .try_load(&session_id)?
                    .ok_or_else(|| "会话不存在".to_string())?;
                session.disabled_mcps = disabled_mcps.clone();
                store.save_meta(&mut session)?;
                session
            };
            let _ = state.service.set_disabled_mcps(&session_id, disabled_mcps);
            let sid = session_id.clone();
            let disabled = updated.disabled_mcps.clone();
            state.hub.mutate(|hub_state| {
                if let Some(active) = hub_state.active_sessions.get(&sid) {
                    if let Ok(mut session) = active.lock() {
                        session.disabled_mcps = disabled;
                    }
                }
            });
            Ok(Response::SessionUpdated { session: updated })
        }
        Request::SetSessionSkills {
            session_id,
            disabled_skills,
        } => {
            let updated = {
                let store = lock_store(state)?;
                let mut session = store
                    .try_load(&session_id)?
                    .ok_or_else(|| "会话不存在".to_string())?;
                session.disabled_skills = disabled_skills.clone();
                store.save_meta(&mut session)?;
                session
            };
            let _ = state
                .service
                .set_disabled_skills(&session_id, disabled_skills);
            let sid = session_id.clone();
            let disabled = updated.disabled_skills.clone();
            state.hub.mutate(|hub_state| {
                if let Some(active) = hub_state.active_sessions.get(&sid) {
                    if let Ok(mut session) = active.lock() {
                        session.disabled_skills = disabled;
                    }
                }
            });
            Ok(Response::SessionUpdated { session: updated })
        }
        Request::SetSessionModelConfig {
            session_id,
            workspace,
            model_config,
        } => {
            let updated = {
                let store = lock_store(state)?;
                let mut session = store.try_load(&session_id)?.unwrap_or_else(|| {
                    let mut created = Session::new(&workspace);
                    created.id = session_id.clone();
                    created
                });
                if session.workspace.is_empty() {
                    session.workspace = workspace.to_string_lossy().to_string();
                }
                let mut effective_config = AppConfig::load_or_default(&state.paths);
                effective_config.apply_session_model_config(&model_config);
                session.model = effective_config.selected_model_key();
                session.model_config = model_config.clone();
                store.save_meta(&mut session)?;
                session
            };
            let _ = state
                .service
                .set_session_model_config(&session_id, model_config.clone());
            let sid = session_id.clone();
            state.hub.mutate(|hub_state| {
                if let Some(active) = hub_state.active_sessions.get(&sid) {
                    if let Ok(mut session) = active.lock() {
                        session.model_config = model_config.clone();
                        session.model = updated.model.clone();
                    }
                }
            });
            Ok(Response::SessionUpdated { session: updated })
        }
        Request::DeleteSession { session_id } => {
            let _ = state.service.abort(&session_id);
            {
                let store = lock_store(state)?;
                store.delete_with_tmp(&session_id)?;
            }
            let sid = session_id;
            state.hub.mutate(|hub_state| {
                hub_state.runs.remove(&sid);
                hub_state.active_sessions.remove(&sid);
            });
            Ok(Response::Ok)
        }
        Request::RenameSession { session_id, title } => {
            let title = title.trim().to_string();
            if title.is_empty() {
                return Err("会话名称不能为空".into());
            }
            {
                let store = lock_store(state)?;
                store.rename_session(&session_id, &title)?;
            }
            let sid = session_id;
            state.hub.mutate(|hub_state| {
                if let Some(active) = hub_state.active_sessions.get(&sid) {
                    if let Ok(mut session) = active.lock() {
                        session.title = title;
                    }
                }
            });
            Ok(Response::Ok)
        }
        Request::SetSessionTags { session_id, tags } => {
            {
                let store = lock_store(state)?;
                store.set_session_tags(&session_id, &tags)?;
            }
            let sid = session_id;
            state.hub.mutate(|hub_state| {
                if let Some(active) = hub_state.active_sessions.get(&sid) {
                    if let Ok(mut session) = active.lock() {
                        session.tags = tags.clone();
                    }
                }
            });
            Ok(Response::Ok)
        }
        Request::ForkSession {
            session_id,
            message_index,
            kind,
        } => {
            let store = lock_store(state)?;
            let (forked, prompt) = match kind {
                ForkKind::BeforeUser => {
                    let (forked, prompt) = store.fork_before_user(&session_id, message_index)?;
                    (forked, Some(prompt))
                }
                ForkKind::AtAssistant => {
                    (store.fork_at_assistant(&session_id, message_index)?, None)
                }
                ForkKind::EditedUser { prompt } => (
                    store.fork_edited_user(&session_id, message_index, prompt)?,
                    None,
                ),
            };
            Ok(Response::Forked {
                session: forked,
                prompt,
            })
        }
        Request::ListSessions => {
            let store = lock_store(state)?;
            Ok(Response::Sessions {
                sessions: store.list(),
            })
        }
        Request::LoadSession { session_id } => {
            let store = lock_store(state)?;
            Ok(Response::Session {
                session: store.try_load(&session_id)?,
            })
        }
        Request::SetSessionGoal {
            session_id,
            workspace,
            goal,
            mode,
        } => {
            let goal = goal
                .map(|goal| goal.trim().to_string())
                .filter(|goal| !goal.is_empty());
            let updated = {
                let store = lock_store(state)?;
                let mut session = store.try_load(&session_id)?.unwrap_or_else(|| {
                    let mut created = Session::new(&workspace);
                    created.id = session_id.clone();
                    created.mode = mode.unwrap_or_default();
                    created
                });
                if session.workspace.is_empty() {
                    session.workspace = workspace.to_string_lossy().to_string();
                }
                session.goal = goal;
                store.save_meta(&mut session)?;
                session
            };
            let _ = state.service.set_goal(&session_id, updated.goal.clone());
            let sid = session_id.clone();
            state.hub.mutate(|hub_state| {
                if let Some(active) = hub_state.active_sessions.get(&sid) {
                    if let Ok(mut session) = active.lock() {
                        session.goal = updated.goal.clone();
                    }
                }
            });
            Ok(Response::SessionUpdated { session: updated })
        }
        Request::SetSessionMode {
            session_id,
            workspace,
            mode,
        } => {
            let store = lock_store(state)?;
            let mut session = store.try_load(&session_id)?.unwrap_or_else(|| {
                let mut created = Session::new(&workspace);
                created.id = session_id.clone();
                created
            });
            if session.workspace.is_empty() {
                session.workspace = workspace.to_string_lossy().to_string();
            }
            apply_session_mode(&mut session, mode)?;
            store.save_meta(&mut session)?;
            Ok(Response::SessionUpdated { session })
        }
        Request::RollbackCheckpoint { session_id } => {
            let session = {
                let store = lock_store(state)?;
                store
                    .try_load(&session_id)?
                    .ok_or_else(|| "会话不存在".to_string())?
            };
            let commit = session
                .mode_state
                .checkpoint
                .clone()
                .ok_or_else(|| "该会话没有可回退的工作区快照".to_string())?;
            // The rollback runs git over the whole workspace; keep the store unlocked meanwhile.
            crate::checkpoint::rollback(&state.paths, Path::new(&session.workspace), &commit)?;
            let store = lock_store(state)?;
            let mut session = store.try_load(&session_id)?.unwrap_or(session);
            session.mode_state.rolled_back = true;
            store.save_meta(&mut session)?;
            Ok(Response::SessionUpdated { session })
        }
        Request::CompactSession {
            session_id,
            instructions,
            auto,
        } => {
            let session = {
                let store = lock_store(state)?;
                store
                    .try_load(&session_id)?
                    .ok_or_else(|| "会话不存在".to_string())?
            };
            if !crate::compact::has_compactable_content(&session.messages) {
                return Err("当前会话没有可压缩的对话内容".into());
            }
            let config = AppConfig::load_or_default(&state.paths);
            // Compaction uses the session's own model choices when it has any.
            let config = {
                let mut effective = config;
                effective.apply_session_model_config(&session.model_config);
                effective
            };
            let workspace = PathBuf::from(&session.workspace);
            let disabled_mcps = session.disabled_mcps.clone();
            let goal = session.goal.clone();
            state.service.compact_session(CompactionRequest {
                session_id,
                workspace,
                messages: session.messages,
                config,
                disabled_mcps,
                goal,
                instructions: instructions
                    .map(|text| text.trim().to_string())
                    .filter(|text| !text.is_empty()),
                auto,
            })?;
            Ok(Response::Ok)
        }
        Request::Shutdown => Ok(Response::Ok),
    }
}
