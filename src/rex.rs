//! `sysdash rex`: the dashboard as a Rex session of panes, laid out for a phone held upright.
//! An Overview tab stacks CPU, memory, storage and network; Agents and Processes get their own.

use std::path::Path;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    agents::{SessionList, call, on_path},
    tui::panel::Panel,
};

/// The session's label, which is also how an existing one is found.
const SESSION: &str = "sys";

#[derive(Deserialize)]
struct Created {
    session_id: String,
    initial_windows: Vec<Window>,
}
#[derive(Deserialize)]
struct Window {
    window_id: String,
}

/// Creates the session unless it exists. With `fresh`, replaces an existing one: after a Rex
/// server restart its panes are plain shells. Returns what to tell the user.
pub async fn open(fresh: bool) -> Result<String, String> {
    let rex = on_path("rex").ok_or("Rex isn't installed: no `rex` on PATH")?;
    let sessions: SessionList = call(&rex, "session.list", json!({})).await?;
    let old: Vec<String> = sessions.sessions.into_iter().filter(|s| s.label == SESSION).map(|s| s.session_id).collect();
    if !old.is_empty() && !fresh {
        return Ok(format!("Rex already has a {SESSION} session. `sysdash rex --fresh` closes it and builds a new one."));
    }

    // The panes run this same binary, whatever it's called and wherever it is.
    let sysdash = std::env::current_exe().map_err(|e| format!("can't find this program's own path: {e}"))?;
    let created: Created = call(&rex, "session.create", session(&sysdash)).await?;
    // Rex activates the last tab it creates; start on the first.
    if let Some(overview) = created.initial_windows.first() {
        let focus = json!({ "session_id": created.session_id, "window_id": overview.window_id });
        call::<Value>(&rex, "session.focus_window", focus).await?;
    }
    // Last, so a failure above keeps the old session, and so this works from one of its panes.
    for session_id in &old {
        call::<Value>(&rex, "session.destroy", json!({ "session_id": session_id })).await?;
    }
    let done = if old.is_empty() { "Opened" } else { "Rebuilt" };
    Ok(format!("{done} the {SESSION} session. Pick it in Rex's session list."))
}

/// The arguments for Rex's `session.create`.
fn session(sysdash: &Path) -> Value {
    let pane = |panel: Panel, label: &str| {
        json!({ "block": {
            "flavor": "com.superlogical.terminal.shell",
            "label": label,
            "options": { "shell": "none", "command": [sysdash, "tui", panel.name(), "--truecolor"] },
        }})
    };
    // `ratio` is the upper pane's share.
    let stack = |ratio: f32, before: Value, after: Value| {
        json!({ "split": { "direction": "vertical", "ratio": ratio, "before": before, "after": after } })
    };
    let overview = stack(
        0.35,
        pane(Panel::Cpu, "CPU"),
        stack(
            0.42,
            pane(Panel::Memory, "Memory"),
            stack(0.6, pane(Panel::Storage, "Storage"), pane(Panel::Network, "Network")),
        ),
    );
    json!({
        "label": SESSION,
        "initial_windows": [
            { "window_label": "Overview", "layout": overview },
            { "window_label": "Agents", "layout": pane(Panel::Agents, "Agents") },
            { "window_label": "Processes", "layout": pane(Panel::Processes, "Processes") },
        ],
    })
}
