//! Restore a shell's scrollback without restarting its neighbours.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::create;
use crate::error::{Error, Result};
use crate::label;
use crate::process;
use crate::rex::Rex;
use crate::rex::api::{CreateLayout, SHELL_FLAVOR, ServerStatus};
use crate::scrollback::Replay;
use crate::snapshot::{SavedBlock, SavedSession};

const SHELL_START_GRACE: Duration = Duration::from_secs(1);

/// The new blocks and their source scrollback, plus any replay errors.
type ReplayedShells = (Vec<(String, SavedBlock)>, Vec<String>);

pub(super) fn replay_shells(
    rex: &Rex,
    server: &ServerStatus,
    session_id: &str,
    saved: &SavedSession,
    replay: &Replay,
) -> ReplayedShells {
    let mut replayed = Vec::new();
    let mut notes = Vec::new();
    let view = match rex.view_session(session_id) {
        Ok(view) => view,
        Err(error) => {
            return (
                replayed,
                vec![format!("could not inspect live panes: {error}")],
            );
        }
    };
    let deadline = Instant::now() + SHELL_START_GRACE;
    for window in &view.windows {
        for live in window.layers.iter().flat_map(|layer| &layer.blocks) {
            if live.flavor != SHELL_FLAVOR
                || live
                    .host_id
                    .as_deref()
                    .is_some_and(|id| id != server.host_id)
            {
                continue;
            }
            let Some(mut source) = saved
                .blocks()
                .find(|block| {
                    block.block_id.as_deref() == Some(&live.block_id)
                        && block.resume.is_none()
                        && replay.prints(block)
                })
                .cloned()
            else {
                continue;
            };
            let shell = loop {
                match inspect_shell(rex, session_id, &live.block_id) {
                    ShellState::Starting if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    ShellState::Plain(shell) => break Some(shell),
                    _ => break None,
                }
            };
            let Some(shell) = shell else { continue };
            source.label = label::user_set_block_label(live).map(str::to_owned);
            source.working_directory = shell.cwd.clone();
            source.last_command = None;
            let was_focused = view.active_window_id.as_deref() == Some(&window.window_id)
                && window.focused_block_id.as_deref() == Some(&live.block_id);
            match replay_shell(
                rex,
                session_id,
                &live.block_id,
                &shell,
                &source,
                replay,
                &mut notes,
            ) {
                Ok(Some(new_block)) => {
                    if was_focused && let Err(error) = rex.focus_block(session_id, &new_block) {
                        notes.push(format!("could not refocus the restored shell: {error}"));
                    }
                    source.block_id = Some(new_block.clone());
                    replayed.push((new_block, source));
                }
                Ok(None) => (),
                Err(error) => notes.push(format!("shell pane {}: {error}", live.block_id)),
            }
        }
    }
    (replayed, notes)
}

#[derive(PartialEq, Eq)]
struct PlainShell {
    pid: u32,
    cwd: PathBuf,
}

enum ShellState {
    Plain(PlainShell),
    Starting,
    Keep,
}

// During native resume, login and the shell that runs the resume launcher
// can appear before the program or its first OSC report. Only an ordinary
// interactive shell, with no launcher arguments, is eligible to replace.
fn inspect_shell(rex: &Rex, session_id: &str, block: &str) -> ShellState {
    let Ok(state) = rex.terminal_process(session_id, block) else {
        return ShellState::Keep;
    };
    let Some(foreground) = state.foreground.as_ref() else {
        return ShellState::Keep;
    };
    if foreground.name == "login" {
        return ShellState::Starting;
    }
    if !foreground.is_shell() || state.foreground_program().is_some() {
        return ShellState::Keep;
    }
    let Some(cwd) = foreground.cwd.as_ref().filter(|cwd| cwd.is_absolute()) else {
        return ShellState::Keep;
    };
    if !process::arguments(foreground.pid)
        .ok()
        .flatten()
        .is_some_and(
            |args| matches!(args.as_slice(), [arg] if foreground.argv0.as_ref() == Some(arg)),
        )
        || !matches!(rex.terminal_has_resume_record(session_id, block), Ok(false))
    {
        return ShellState::Keep;
    }
    ShellState::Plain(PlainShell {
        pid: foreground.pid,
        cwd: cwd.clone(),
    })
}

fn replay_shell(
    rex: &Rex,
    session_id: &str,
    old_block: &str,
    shell: &PlainShell,
    source: &SavedBlock,
    replay: &Replay,
    notes: &mut Vec<String>,
) -> Result<Option<String>> {
    let layout = CreateLayout::Block(create::create_block(source, None, replay));
    let scratch = rex.new_unfocused_window(session_id, &layout)?;
    let [new_block] = scratch.block_ids.as_slice() else {
        return Err(Error::new("Rex did not identify the replay pane"));
    };
    let still_plain = || matches!(inspect_shell(rex, session_id, old_block), ShellState::Plain(now) if &now == shell);
    if !still_plain() {
        rex.close_block(session_id, new_block)?;
        return Ok(None);
    }

    if let Err(error) = rex.swap_blocks(session_id, old_block, new_block) {
        // A timeout may mean the swap happened. Never close either pane
        // based on an assumed placement.
        if in_window(rex, session_id, new_block, &scratch.window_id) {
            rex.close_block(session_id, new_block)?;
        }
        return Err(error.into());
    }
    if !in_window(rex, session_id, old_block, &scratch.window_id) {
        return Err(Error::new(
            "the old shell could not be located after the swap",
        ));
    }
    if !still_plain() {
        rex.swap_blocks(session_id, new_block, old_block)?;
        rex.close_block(session_id, new_block)?;
        return Ok(None);
    }
    if let Err(error) = rex.close_block(session_id, old_block) {
        notes.push(format!(
            "could not close original shell {old_block} in the temporary window: {error}"
        ));
    }
    Ok(Some(new_block.clone()))
}

fn in_window(rex: &Rex, session: &str, block: &str, window: &str) -> bool {
    rex.view_session(session).is_ok_and(|view| {
        view.windows.iter().any(|candidate| {
            candidate.window_id == window
                && candidate
                    .layers
                    .iter()
                    .any(|layer| layer.block(block).is_some())
        })
    })
}
