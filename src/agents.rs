//! AI coding agents: what Rex knows about each one (the status it reports, its terminal's title,
//! its session) joined with the sampler's process stats (CPU and memory of the agent and
//! everything it spawned). Agent processes outside Rex, or that report no status there (a
//! `claude` in a plain SSH shell, say), are listed too, with status "running".

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use futures_util::future::join_all;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::json;
use tokio::process::Command;

use crate::metrics::Snapshot;

/// Rex's agent list is reused for this long between requests.
const FRESH: Duration = Duration::from_secs(2);
/// Limit for asking Rex about every terminal, all calls together.
const REX_TIMEOUT: Duration = Duration::from_secs(3);
/// The creator of Rex's terminal blocks; other blocks (tunnels, …) can't hold an agent.
const TERMINAL: &str = "com.superlogical.terminal";

/// One agent as shown.
#[derive(Debug, Clone)]
pub struct Agent {
    /// `claude`, `codex`, …
    pub kind: String,
    /// The state the agent reports to Rex (`working`, `blocked`, `done`, `idle`, `error`), or
    /// `running` when it reports none.
    pub status: String,
    /// What it is doing: its terminal's title, else its folder's name.
    pub title: String,
    /// The Rex session, or `None` outside Rex.
    pub workspace: Option<String>,
    pub cwd: String,
    pub pid: u32,
    pub cpu: f32,
    pub memory: u64,
    pub run_secs: u64,
}

impl Agent {
    /// Sorting rank: waiting for the owner first, then failed, then working, then the rest.
    pub fn rank(&self) -> u8 {
        match self.status.as_str() {
            "blocked" => 0,
            "error" => 1,
            "working" => 2,
            "running" => 3,
            "done" => 4,
            "idle" => 5,
            _ => 6,
        }
    }
}

/// The agents plus why Rex's half may be missing.
pub struct AgentList {
    pub agents: Vec<Agent>,
    /// Set when Rex is installed but couldn't be asked; process-only agents are still listed.
    /// Without Rex installed this stays `None`: it's optional.
    pub rex_error: Option<String>,
}

/// An agent's status as one Rex terminal reports it.
#[derive(Clone)]
struct RexAgent {
    /// The terminal's foreground process when the status arrived.
    pid: u32,
    status: String,
    title: String,
    session: String,
}

#[derive(Deserialize)]
pub struct SessionList {
    pub sessions: Vec<Session>,
}
#[derive(Deserialize)]
pub struct Session {
    pub session_id: String,
    #[serde(default)]
    pub label: String,
}
#[derive(Deserialize)]
struct BlockList {
    blocks: Option<Vec<Block>>,
}
#[derive(Deserialize)]
struct Block {
    block_id: Option<String>,
    #[serde(default)]
    creator_name: String,
}
#[derive(Deserialize)]
struct ProgramStatus {
    records: Vec<StatusRecord>,
}
#[derive(Deserialize)]
struct StatusRecord {
    state: String,
    owner: Option<StatusOwner>,
}
#[derive(Deserialize)]
struct StatusOwner {
    pid: u32,
}
#[derive(Deserialize)]
struct Title {
    title: String,
}

/// Rex's last answer and when it came.
type Cached = Option<(Instant, Result<Vec<RexAgent>, String>)>;

/// Shared handle; cheap to clone.
#[derive(Clone)]
pub struct Agents {
    /// The `rex` binary, or `None` when it isn't installed.
    rex: Option<PathBuf>,
    /// The last answer from Rex; the lock also serialises refreshes from concurrent requests.
    cache: Arc<tokio::sync::Mutex<Cached>>,
}

impl Agents {
    pub fn new() -> Self {
        Self { rex: on_path("rex"), cache: Default::default() }
    }

    /// Every agent, waiting-for-you first, joined with the stats from `s`.
    pub async fn list(&self, s: &Snapshot) -> AgentList {
        let (in_rex, rex_error) = self.in_rex().await;
        let by_pid: HashMap<u32, &crate::metrics::AgentProcess> = s.agents.iter().map(|a| (a.pid, a)).collect();

        let mut agents = Vec::new();
        let mut claimed = Vec::new();
        for a in in_rex {
            // A pid that isn't a live agent means a stale status, or one from another program
            // (cargo, terraform, …).
            let Some(p) = by_pid.get(&a.pid).filter(|_| !claimed.contains(&a.pid)) else { continue };
            claimed.push(p.pid);
            agents.push(Agent {
                kind: p.kind.clone(),
                status: a.status,
                title: title_or_folder(&a.title, &p.cwd),
                workspace: Some(a.session),
                cwd: p.cwd.clone(),
                pid: p.pid,
                cpu: p.cpu,
                memory: p.memory,
                run_secs: p.run_secs,
            });
        }
        // Agent processes Rex doesn't know about.
        for p in s.agents.iter().filter(|p| !claimed.contains(&p.pid)) {
            agents.push(Agent {
                kind: p.kind.clone(),
                status: "running".to_owned(),
                title: title_or_folder("", &p.cwd),
                workspace: None,
                cwd: p.cwd.clone(),
                pid: p.pid,
                cpu: p.cpu,
                memory: p.memory,
                run_secs: p.run_secs,
            });
        }
        agents.sort_by(|a, b| a.rank().cmp(&b.rank()).then_with(|| b.cpu.total_cmp(&a.cpu)));
        AgentList { agents, rex_error }
    }

    /// Rex's agents, fetched at most every `FRESH`, plus why they're missing if Rex couldn't be
    /// asked.
    async fn in_rex(&self) -> (Vec<RexAgent>, Option<String>) {
        // Not installed: show process-found agents without a warning.
        let Some(rex) = &self.rex else { return (Vec::new(), None) };
        let mut cache = self.cache.lock().await;
        let entry = match cache.take() {
            Some((at, answer)) if at.elapsed() <= FRESH => (at, answer),
            _ => {
                let answer = tokio::time::timeout(REX_TIMEOUT, fetch(rex))
                    .await
                    .unwrap_or_else(|_| Err("Rex didn't answer in time".to_owned()));
                (Instant::now(), answer)
            }
        };
        let shown = match &entry.1 {
            Ok(agents) => (agents.clone(), None),
            Err(e) => (Vec::new(), Some(e.clone())),
        };
        *cache = Some(entry);
        shown
    }
}

/// Every Rex terminal whose program reported a status, across all sessions. Sessions and
/// terminals are asked concurrently; one that closes mid-way is skipped.
async fn fetch(rex: &Path) -> Result<Vec<RexAgent>, String> {
    let list: SessionList = call(rex, "session.list", json!({})).await?;
    let per_session = join_all(list.sessions.iter().map(|s| session_agents(rex, s))).await;
    Ok(per_session.into_iter().flatten().collect())
}

async fn session_agents(rex: &Path, session: &Session) -> Vec<RexAgent> {
    let Ok(list) = call::<BlockList>(rex, "session.list_blocks", json!({ "session_id": session.session_id })).await else {
        return Vec::new();
    };
    let terminals = list.blocks.into_iter().flatten().filter(|b| b.creator_name == TERMINAL).filter_map(|b| b.block_id);
    join_all(terminals.map(|block| terminal_agent(rex, session, block))).await.into_iter().flatten().collect()
}

/// The program in one terminal that reported a status, with the terminal's title.
async fn terminal_agent(rex: &Path, session: &Session, block: String) -> Option<RexAgent> {
    let method = |name: &str| json!({ "session_id": session.session_id, "block_id": block, "method": name });
    let status: ProgramStatus = call(rex, "block.method", method("program_status")).await.ok()?;
    // Records come root first, so this is the terminal's main status.
    let (pid, state) = status.records.into_iter().find_map(|r| Some((r.owner?.pid, r.state)))?;
    let title = call::<Title>(rex, "block.method", method("title")).await.map(|t| t.title).unwrap_or_default();
    // Rex says to read a state it doesn't document as idle.
    let status = match state.as_str() {
        "working" | "blocked" | "done" | "idle" | "error" => state,
        _ => "idle".to_owned(),
    };
    Some(RexAgent { pid, status, title, session: session.label.clone() })
}

/// Calls a Rex API method; never starts a Rex server that isn't running.
pub async fn call<T: DeserializeOwned>(rex: &Path, method: &str, params: serde_json::Value) -> Result<T, String> {
    let out = Command::new(rex)
        .args(["--autostart=false", "api", "call", method, &params.to_string()])
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| format!("Rex isn't available: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("Rex isn't running: {}", stderr.lines().next().unwrap_or_default().trim().trim_start_matches("Error: ")));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("Rex answered oddly: {e}"))
}

/// The first `name` on PATH.
pub fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|dir| dir.join(name)).find(|p| p.is_file())
}

/// The agent's own title for its task, else the folder it works in.
fn title_or_folder(title: &str, cwd: &str) -> String {
    let title = title.trim();
    if !title.is_empty() {
        return title.to_owned();
    }
    cwd.rsplit('/').find(|s| !s.is_empty()).unwrap_or("agent").to_owned()
}

#[cfg(test)]
mod tests {
    use super::title_or_folder;

    #[test]
    fn titles_fall_back_to_the_folder() {
        assert_eq!(title_or_folder("Fix the login bug", "/home/u/p"), "Fix the login bug");
        assert_eq!(title_or_folder("  ", "/home/u/projects/ting/"), "ting");
        assert_eq!(title_or_folder("", ""), "agent");
    }
}
