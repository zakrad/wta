use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Metadata sidecar for an agent — the `dash` reads these for the (optional)
/// hook-driven `needs_input`/`waiting` states. Liveness/preview come from tmux.
/// Stored per-repo at `~/.wta/state/<repo>/<task>.json` so agents with the same
/// task name in different repos never collide.
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct AgentState {
    pub task: String,
    #[serde(default)]
    pub repo: String, // repo id (hash of the repo root) this agent belongs to
    pub status: String, // running | needs_input | waiting | exited | ...
    pub cwd: String,
    pub updated_unix: u64, // last write time — persisted for inspection / external tooling
    #[serde(default)]
    pub index: u32, // stable isolation slot (WTA_INDEX / WTA_PORT_BASE), assigned at creation
    #[serde(default)]
    pub context: Vec<String>, // files injected at `new`, unstaged again by `push`
    #[serde(default)]
    pub base: Option<String>, // branch this agent is based on / targets — for diffs + PR base
    #[serde(default)]
    pub engine: Option<String>, // agent CLI basename (claude/codex/gemini…) for screen-manifest status detection
    #[serde(default)]
    pub last_prompt_unix: u64, // when a prompt was last delivered — makes `wait --until idle` turn-bound (ignore a stale prior-turn idle)
    #[serde(default)]
    pub adopted: bool, // registered from an EXISTING dir via `wta adopt` (not a wta-created worktree) — `rm` won't delete it
    #[serde(default)]
    pub pinned: bool, // `P` / `wta pin` — sorts to the top of its repo group
    #[serde(default)]
    pub tags: Vec<String>, // free-form labels (`wta tag`) — shown as #tag, matched by the `/` filter
    #[serde(default)]
    pub parent: Option<String>, // the agent that spawned this one (fanout/review/handoff) — nests under it
    #[serde(default)]
    pub sleeping: bool, // stopped on purpose (`s`) — dimmed `z` until resumed
    #[serde(default)]
    pub account: Option<String>, // Claude account (`wta account`) — its CLAUDE_CONFIG_DIR is set in the pane
    #[serde(default)]
    pub agent_cmd: Option<Vec<String>>, // tokenized agent command at spawn (role engine + --model/--effort) — reused on resume
    #[serde(default)]
    pub skip_permissions: Option<bool>, // permission bypass at spawn (false = `--safe`) — reused on resume; None = read env
}

#[cfg(test)]
thread_local! {
    /// Tests point `~/.wta` at a temp dir (per thread), so they never touch real state.
    pub static TEST_WTA_DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

pub fn wta_dir() -> Result<PathBuf> {
    #[cfg(test)]
    if let Some(d) = TEST_WTA_DIR.with(|d| d.borrow().clone()) {
        return Ok(d);
    }
    let home = dirs::home_dir().context("cannot locate home directory")?;
    Ok(home.join(".wta"))
}

fn state_root() -> Result<PathBuf> {
    Ok(wta_dir()?.join("state"))
}

/// Per-repo state directory `~/.wta/state/<repo>/`. Only a path: it is not created
/// here, so a lookup (e.g. from outside a repo) never leaves an empty phantom repo
/// dir. Each write makes its parent dir first.
pub fn repo_dir(repo: &str) -> Result<PathBuf> {
    Ok(state_root()?.join(repo))
}

pub fn state_path(repo: &str, task: &str) -> Result<PathBuf> {
    // Same sanitizer as the tmux session name, so the state filename can't diverge
    // from it or escape the repo's state dir (a guard on top of validate_task).
    let safe = crate::tmux::sanitize_task(task);
    Ok(repo_dir(repo)?.join(format!("{safe}.json")))
}

pub fn remove_state(repo: &str, task: &str) {
    if let Ok(p) = state_path(repo, task) {
        let _ = std::fs::remove_file(p);
    }
    if let Ok(p) = comments_path(repo, task) {
        let _ = std::fs::remove_file(p);
    }
    if let Ok(p) = unsent_comments_path(repo, task) {
        let _ = std::fs::remove_file(p);
    }
}

// ---- queued diff comments (dash `C`), a sidecar so hooks that rewrite the state file
// never clobber them; under `comments/` so `read_states` doesn't try to parse them ----

/// `~/.wta/state/<repo>/comments/<task>.json` — the agent's queued review notes.
/// The dir is made on the first write, not here.
fn comments_path(repo: &str, task: &str) -> Result<PathBuf> {
    let d = repo_dir(repo)?.join("comments");
    Ok(d.join(format!("{}.json", crate::tmux::sanitize_task(task))))
}

/// `~/.wta/state/<repo>/comments/unsent/<task>.json` — notes whose send failed.
/// Kept apart so they are never sent again on their own (the text may already sit
/// in the agent's input box).
fn unsent_comments_path(repo: &str, task: &str) -> Result<PathBuf> {
    let d = repo_dir(repo)?.join("comments").join("unsent");
    Ok(d.join(format!("{}.json", crate::tmux::sanitize_task(task))))
}

fn read_comments_at(path: &std::path::Path) -> Vec<String> {
    std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Write the queue; an empty queue removes the file.
fn write_comments_at(path: &std::path::Path, notes: &[String]) -> Result<()> {
    if notes.is_empty() {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => return Ok(()),
        }
    }
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    atomic_write(path, &serde_json::to_vec_pretty(notes)?)?;
    Ok(())
}

/// The agent's queued diff comments (empty if none).
pub fn read_comments(repo: &str, task: &str) -> Vec<String> {
    comments_path(repo, task).map(|p| read_comments_at(&p)).unwrap_or_default()
}

/// Replace the agent's queued diff comments (empty clears them).
pub fn write_comments(repo: &str, task: &str, notes: &[String]) -> Result<()> {
    write_comments_at(&comments_path(repo, task)?, notes)
}

/// Keep notes whose send failed (added to any kept before); returns the file path.
pub fn save_unsent_comments(repo: &str, task: &str, notes: &[String]) -> Result<PathBuf> {
    let p = unsent_comments_path(repo, task)?;
    let mut all = read_comments_at(&p);
    all.extend(notes.iter().cloned());
    write_comments_at(&p, &all)?;
    Ok(p)
}

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Atomically replace `path` with `bytes` via a **per-process** temp file — so two
/// wta processes writing the same file (e.g. concurrent hooks, or `install-hooks`
/// racing another) never share a temp path and clobber each other's half-write.
pub fn atomic_write(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn save(st: &AgentState) -> Result<()> {
    let final_path = state_path(&st.repo, &st.task)?;
    if let Some(d) = final_path.parent() {
        std::fs::create_dir_all(d)?;
    }
    atomic_write(&final_path, &serde_json::to_vec_pretty(st)?)?;
    Ok(())
}

/// Load an agent's persisted state, if any.
pub fn read_state(repo: &str, task: &str) -> Option<AgentState> {
    let p = state_path(repo, task).ok()?;
    let bytes = std::fs::read(p).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Record status/cwd (used by `wta new`/`resume` and by hooks). Merges over any
/// existing file so the isolation slot + injected-file list set at creation
/// aren't clobbered by later hook writes.
pub fn record(repo: &str, task: &str, status: &str, cwd: &str) -> Result<()> {
    let mut st = read_state(repo, task).unwrap_or_default();
    st.task = task.to_string();
    st.repo = repo.to_string();
    st.status = status.to_string();
    st.cwd = cwd.to_string();
    st.updated_unix = now_unix();
    if status == "running" {
        st.sleeping = false; // a resumed / re-prompted agent is awake again
    }
    save(&st)
}

/// Record the creation-time metadata (isolation slot + injected files), merging
/// over any existing status/cwd.
pub fn record_meta(repo: &str, task: &str, index: u32, context: &[String]) -> Result<()> {
    let mut st = read_state(repo, task).unwrap_or_default();
    st.task = task.to_string();
    st.repo = repo.to_string();
    st.index = index;
    st.context = context.to_vec();
    save(&st)
}

/// Merge-write one agent's state through `f` (read → modify → atomic save), for the
/// organizing fields (pin/tags/parent/sleep/account) that hooks never touch.
pub fn update(repo: &str, task: &str, f: impl FnOnce(&mut AgentState)) -> Result<()> {
    let mut st = read_state(repo, task).unwrap_or_default();
    st.task = task.to_string();
    st.repo = repo.to_string();
    f(&mut st);
    save(&st)
}

/// Normalize a tag: lowercase, a leading `#` dropped, only `[a-z0-9-_./]` kept.
pub fn clean_tag(t: &str) -> String {
    t.trim()
        .trim_start_matches('#')
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
        .collect()
}

/// Apply tag edits: `+x` / `x` adds, `-x` removes. Returns the new sorted, deduped list.
pub fn edit_tags(cur: &[String], edits: &[String]) -> Vec<String> {
    let mut out: Vec<String> = cur.to_vec();
    for e in edits.iter().flat_map(|e| e.split([',', ' '])) {
        if let Some(t) = e.strip_prefix('-') {
            let t = clean_tag(t);
            out.retain(|x| *x != t);
        } else {
            let t = clean_tag(e.strip_prefix('+').unwrap_or(e));
            if !t.is_empty() && !out.contains(&t) {
                out.push(t);
            }
        }
    }
    out.sort();
    out
}

/// Record the base branch this agent is based on / targets (merge-write, so it
/// preserves status/slot/context). Read back by the dashboard and `wta push --pr`.
pub fn record_base(repo: &str, task: &str, base: &str) -> Result<()> {
    let mut st = read_state(repo, task).unwrap_or_default();
    st.task = task.to_string();
    st.repo = repo.to_string();
    st.base = Some(base.to_string());
    save(&st)
}

/// The persisted base branch for an agent, if one was recorded and non-empty.
pub fn base_of(repo: &str, task: &str) -> Option<String> {
    read_state(repo, task).and_then(|s| s.base).filter(|b| !b.is_empty())
}

/// Record the agent CLI basename (claude/codex/gemini…), merge-write so it preserves
/// status/slot/context/base. Read back by the dashboard for screen-manifest status
/// detection of non-Claude agents (which don't report state via hooks).
pub fn record_engine(repo: &str, task: &str, engine: &str) -> Result<()> {
    let mut st = read_state(repo, task).unwrap_or_default();
    st.task = task.to_string();
    st.repo = repo.to_string();
    st.engine = Some(engine.to_string());
    save(&st)
}

/// Register an EXISTING directory (an outside Claude session's worktree/checkout) as an
/// agent under `repo`, without a live wta session — it shows in the dashboard as a
/// resumable (exited) agent so `wta resume` / Enter can continue its conversation.
pub fn adopt(repo: &str, task: &str, cwd: &str, base: &str, index: u32) -> Result<()> {
    let mut st = read_state(repo, task).unwrap_or_default();
    st.task = task.to_string();
    st.repo = repo.to_string();
    st.status = "exited".to_string();
    st.cwd = cwd.to_string();
    st.base = Some(base.to_string());
    st.index = index;
    st.adopted = true;
    st.updated_unix = now_unix();
    save(&st)
}

/// Stamp "a prompt was just delivered to this agent" (merge-write). `wta wait
/// --until idle` uses it to stay TURN-BOUND: a `waiting` state older than the last
/// prompt is a stale prior-turn idle and must not satisfy the wait. Called from
/// `new` (with a kickoff prompt), `send`, and dashboard quick-send.
pub fn mark_prompt_sent(repo: &str, task: &str) {
    let mut st = read_state(repo, task).unwrap_or_default();
    st.task = task.to_string();
    st.repo = repo.to_string();
    st.last_prompt_unix = now_unix();
    let _ = save(&st);
}

fn emit_uservar(name: &str, value: &str) -> std::io::Result<()> {
    let payload = STANDARD.encode(value);
    match std::fs::OpenOptions::new().write(true).open("/dev/tty") {
        Ok(mut tty) => write!(tty, "\x1b]1337;SetUserVar={name}={payload}\x07"),
        Err(_) => {
            let mut so = std::io::stdout();
            write!(so, "\x1b]1337;SetUserVar={name}={payload}\x07")?;
            so.flush()
        }
    }
}

/// `wta status <state>` — called by Claude Code hooks inside an agent session.
/// Reads WTA_TASK + WTA_REPO, both exported into the agent's tmux pane at spawn.
pub fn emit(state: &str) -> Result<()> {
    let task = std::env::var("WTA_TASK").unwrap_or_default();
    let repo = std::env::var("WTA_REPO").unwrap_or_default();
    emit_uservar("agent_status", state).ok();
    if !task.is_empty() {
        emit_uservar("agent_task", &task).ok();
    }
    if !task.is_empty() && !repo.is_empty() {
        // The status BEFORE this event, so we can notify only on the *transition*
        // into idle (not repeatedly while it sits idle).
        let prev = read_state(&repo, &task).map(|s| s.status).unwrap_or_default();
        let cwd = std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        record(&repo, &task, state, &cwd)?;
        // keep the attached status bar's chip live even with no dashboard open
        crate::tmux::set_status_chip(&crate::tmux::session_name(&repo, &task), state);
        // Edge-triggered: an agent going idle (Stop → "waiting" / Notification →
        // "needs_input") notifies exactly once. Claude fires both events — and re-fires
        // the idle Notification — for the same idle moment, so a level-triggered notify
        // would sound several times; here the second one sees an already-idle `prev` and
        // stays quiet. Notifies again only after the agent goes active (a new prompt →
        // "running") and finishes again. Gated on WTA_TASK/WTA_REPO so a plain `claude`
        // session that merely inherits the global hooks never notifies.
        let is_idle = |s: &str| matches!(s, "waiting" | "needs_input");
        if is_idle(state) && !is_idle(&prev) {
            notify_for_state(state, &task);
        }
    }
    Ok(())
}

/// The toast for the hook-driven states we alert on. Line 1 = the agent (task),
/// line 2 = `<repo> · <status>[· +A -B]`. Returns for states (like "running") that
/// shouldn't notify.
fn notify_for_state(state: &str, task: &str) {
    let status = match state {
        "waiting" => "done",
        "needs_input" => "needs input",
        _ => return,
    };
    let label = if task.is_empty() { "agent" } else { task };
    let repo = notify_repo_name().unwrap_or_else(|| "wta".to_string());
    let mut line2 = format!("{repo} · {status}");
    if let Some(stats) = diff_stats() {
        line2.push_str(" · ");
        line2.push_str(&stats);
    }
    crate::notify::alert(label, &line2);
}

/// Best-effort repo name for the notification, derived from the worktree cwd
/// (`<repo-root>/<worktree-dir>/<task>` → the repo-root basename).
fn notify_repo_name() -> Option<String> {
    let cwd = std::env::current_dir().ok()?;
    let root = cwd.parent()?.parent()?;
    root.file_name().map(|s| s.to_string_lossy().into_owned())
}

/// `+A -B` of the agent's uncommitted work vs HEAD, or `None` if nothing/unavailable.
fn diff_stats() -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["diff", "--numstat", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let (mut add, mut del) = (0u64, 0u64);
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut it = line.split('\t');
        if let (Some(a), Some(d)) = (it.next(), it.next()) {
            add += a.parse::<u64>().unwrap_or(0);
            del += d.parse::<u64>().unwrap_or(0);
        }
    }
    (add != 0 || del != 0).then(|| format!("+{add} -{del}"))
}

/// Read all agent states for one repo.
pub fn read_states(repo: &str) -> Result<Vec<AgentState>> {
    let dir = match state_root() {
        Ok(r) => r.join(repo),
        Err(_) => return Ok(Vec::new()),
    };
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => return Ok(out),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.file_name().and_then(|s| s.to_str()) == Some("order.json") {
            continue;
        }
        if path.extension().and_then(|s| s.to_str()) == Some("json") {
            if let Ok(bytes) = std::fs::read(&path) {
                if let Ok(mut st) = serde_json::from_slice::<AgentState>(&bytes) {
                    if st.repo.is_empty() {
                        st.repo = repo.to_string();
                    }
                    out.push(st);
                }
            }
        }
    }
    Ok(out)
}

/// Read every agent's state across all repos (drives the global dashboard, `supervise`,
/// and the Telegram bridge). Each `AgentState.repo` is filled so callers can compute
/// the tmux session name.
pub fn read_all_states() -> Result<Vec<AgentState>> {
    let root = state_root()?;
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(&root) {
        Ok(e) => e,
        Err(_) => return Ok(out),
    };
    for entry in entries.flatten() {
        if entry.path().is_dir() {
            if let Some(repo) = entry.file_name().to_str() {
                let states = read_states(repo)?;
                if states.is_empty() {
                    prune_phantom_repo_dir(&entry.path());
                }
                out.extend(states);
            }
        }
    }
    Ok(out)
}

/// Remove an empty per-repo state dir left by older versions (they made one on every
/// lookup, even from outside a repo). `remove_dir` fails on a non-empty dir, and a dir
/// changed in the last hour is kept, so a writer that just made it is not raced.
fn prune_phantom_repo_dir(dir: &Path) {
    let old = std::fs::metadata(dir)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age > std::time::Duration::from_secs(3600));
    if old {
        let _ = std::fs::remove_dir(dir);
    }
}

// ---- per-client "last agent" for Alt-o (the switch toggle) ----
// Keyed by the tmux client's tty (`#{client_name}`), so each attached client has its own
// last-agent history and one client's switching never disturbs another's — unlike tmux's
// server-global `switch-client -l`.

fn last_switch_path() -> Result<PathBuf> {
    Ok(wta_dir()?.join("last-switch.json"))
}

/// The session this client was on before its current one, if recorded and still valid.
pub fn get_last_switch(client: &str) -> Option<String> {
    let path = last_switch_path().ok()?;
    let map: HashMap<String, String> = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())?;
    map.get(client).cloned()
}

/// Remember `session` as this client's last agent (called with the FROM session on every
/// switch, so Alt-o returns to it).
pub fn set_last_switch(client: &str, session: &str) {
    let path = match last_switch_path() {
        Ok(p) => p,
        Err(_) => return,
    };
    let mut map: HashMap<String, String> =
        std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    map.insert(client.to_string(), session.to_string());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let _ = serde_json::to_vec(&map).map(|b| atomic_write(&path, &b));
}

// ---- manual list ordering (per-repo, separate from state so hooks don't clobber it) ----

fn order_path(repo: &str) -> Result<PathBuf> {
    Ok(repo_dir(repo)?.join("order.json"))
}

/// task -> position; smaller = higher in the list. Tasks absent here sort last.
pub fn read_order(repo: &str) -> HashMap<String, u32> {
    let path = match order_path(repo) {
        Ok(p) => p,
        Err(_) => return HashMap::new(),
    };
    match std::fs::read(&path) {
        Ok(b) => serde_json::from_slice(&b).unwrap_or_default(),
        Err(_) => HashMap::new(),
    }
}

pub fn write_order(repo: &str, map: &HashMap<String, u32>) -> Result<()> {
    let path = order_path(repo)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    atomic_write(&path, &serde_json::to_vec_pretty(map)?)?;
    Ok(())
}

/// `wta install-hooks [--global]`. Writes the PATH `wta` when it is this binary (see
/// `selfpath`), and rewrites wta hooks that name an old path. `--global` also refreshes
/// `~/.wta/accounts/*/settings.json` (copies of your settings, made by `account add`).
/// Inside a repo it also fixes stale guard hooks in the agent worktrees.
pub fn install_hooks(global: bool) -> Result<()> {
    let exe = crate::selfpath::stable_exe().context("cannot resolve own path")?;
    let exe = exe.to_string_lossy();
    let target = if global {
        dirs::home_dir().context("no home dir")?.join(".claude/settings.json")
    } else {
        crate::worktree::repo_root()?.join(".claude/settings.json")
    };
    write_status_hooks(&target, &exe)?;
    println!("wrote wta hooks into {}", target.display());
    if global {
        refresh_account_hooks(&crate::account::list(), &exe);
    }
    // the guard hook lives in each worktree's settings.local.json; fix stale paths there
    if let Ok(root) = crate::worktree::repo_root() {
        for f in crate::guard::refresh_worktrees(&root) {
            println!("rewrote stale guard hook in {}", f.display());
        }
    }
    Ok(())
}

/// Refresh wta hooks in each account's `settings.json`. A symlinked file (shared with
/// another settings file) is skipped: the atomic rename would replace the link with a copy.
fn refresh_account_hooks(accounts: &[(String, std::path::PathBuf)], exe: &str) -> Vec<std::path::PathBuf> {
    let mut done = Vec::new();
    for (name, dir) in accounts {
        let s = dir.join("settings.json");
        match std::fs::symlink_metadata(&s) {
            Err(_) => continue,
            Ok(m) if m.file_type().is_symlink() => {
                println!("skipped {} (account {name}): it is a symlink", s.display());
                continue;
            }
            Ok(_) => {}
        }
        match write_status_hooks(&s, exe) {
            Ok(()) => {
                println!("wrote wta hooks into {} (account {name})", s.display());
                done.push(s);
            }
            Err(e) => eprintln!("skipped account {name}: {e}"),
        }
    }
    done
}

/// Merge wta's status hooks (`<exe> status <state>`) into one Claude settings file.
fn write_status_hooks(target: &std::path::Path, exe: &str) -> Result<()> {
    // Fail CLOSED: never clobber an existing settings.json we can't parse — it may
    // hold permissions.deny / env / model / non-wta hooks we'd silently destroy.
    let mut root: serde_json::Value = if target.exists() {
        let bytes = std::fs::read(target)?;
        serde_json::from_slice(&bytes).with_context(|| {
            format!(
                "{} exists but is not valid JSON — refusing to overwrite it. Fix or move it, then re-run.",
                target.display()
            )
        })?
    } else {
        serde_json::json!({})
    };
    if !root.is_object() {
        bail!("{} is valid JSON but not an object — refusing to overwrite it.", target.display());
    }
    let hooks = root.as_object_mut().unwrap().entry("hooks").or_insert_with(|| serde_json::json!({}));
    if !hooks.is_object() {
        *hooks = serde_json::json!({});
    }
    let hooks = hooks.as_object_mut().unwrap();
    for (event, state) in [("UserPromptSubmit", "running"), ("Notification", "needs_input"), ("Stop", "waiting")] {
        let sub = format!("status {state}");
        let cmd = format!("{exe} {sub}");
        let arr = hooks.entry(event).or_insert_with(|| serde_json::json!([]));
        if !arr.is_array() {
            *arr = serde_json::json!([]);
        }
        // a wta entry naming an old path is rewritten in place, not left beside ours
        let group = serde_json::json!({ "hooks": [{ "type": "command", "command": cmd }] });
        crate::selfpath::upsert_hook(arr.as_array_mut().unwrap(), &cmd, &sub, group);
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    atomic_write(target, &serde_json::to_vec_pretty(&root)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsent_comments_kept_apart() {
        let dir = std::env::temp_dir().join(format!("wta-unsent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        TEST_WTA_DIR.with(|d| *d.borrow_mut() = Some(dir.clone()));
        save_unsent_comments("r", "t", &["a".to_string()]).unwrap();
        let p = save_unsent_comments("r", "t", &["b".to_string()]).unwrap();
        assert_eq!(read_comments_at(&p), vec!["a".to_string(), "b".to_string()]);
        assert!(read_comments("r", "t").is_empty()); // never re-sent on its own
        remove_state("r", "t");
        assert!(!p.exists());
        TEST_WTA_DIR.with(|d| *d.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn comments_save_load_clear() {
        let dir = std::env::temp_dir().join(format!("wta-comments-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("task.json");
        // no file yet → empty queue
        assert!(read_comments_at(&p).is_empty());
        let notes = vec!["src/a.rs:3: rename".to_string(), "src/b.rs:9 (`x`): why?".to_string()];
        write_comments_at(&p, &notes).unwrap();
        assert_eq!(read_comments_at(&p), notes);
        // overwrite with a longer queue
        let mut more = notes.clone();
        more.push("src/c.rs:1: typo".into());
        write_comments_at(&p, &more).unwrap();
        assert_eq!(read_comments_at(&p), more);
        // empty clears the file; clearing again is fine
        write_comments_at(&p, &[]).unwrap();
        assert!(!p.exists());
        write_comments_at(&p, &[]).unwrap();
        assert!(read_comments_at(&p).is_empty());
        // a corrupt file reads as empty instead of failing
        std::fs::write(&p, b"{not json").unwrap();
        assert!(read_comments_at(&p).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn account_hooks_refreshed_but_symlinks_skipped() {
        let d = std::env::temp_dir().join(format!("wta-acct-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (a, b, c) = (d.join("a"), d.join("b"), d.join("c"));
        for x in [&a, &b, &c] {
            std::fs::create_dir_all(x).unwrap();
        }
        std::fs::write(a.join("settings.json"), r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"/gone/wta status waiting"}]}]}}"#).unwrap();
        let shared = d.join("shared.json");
        std::fs::write(&shared, "{}").unwrap();
        std::os::unix::fs::symlink(&shared, b.join("settings.json")).unwrap();
        // c has no settings.json: skipped
        let accts = vec![("a".to_string(), a.clone()), ("b".to_string(), b.clone()), ("c".to_string(), c)];
        let done = refresh_account_hooks(&accts, "/new/wta");
        assert_eq!(done, vec![a.join("settings.json")]);
        let body = std::fs::read_to_string(a.join("settings.json")).unwrap();
        assert!(body.contains("/new/wta status waiting") && !body.contains("/gone/wta"));
        assert!(std::fs::symlink_metadata(b.join("settings.json")).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&shared).unwrap(), "{}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn write_status_hooks_rewrites_stale_path_and_keeps_others() {
        let d = std::env::temp_dir().join(format!("wta-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let s = d.join("settings.json");
        std::fs::write(
            &s,
            r#"{"model":"x","hooks":{"Stop":[{"hooks":[{"type":"command","command":"/gone/target/release/wta status waiting"},{"type":"command","command":"echo mine"}]}]}}"#,
        )
        .unwrap();
        write_status_hooks(&s, "/opt/homebrew/bin/wta").unwrap();
        write_status_hooks(&s, "/opt/homebrew/bin/wta").unwrap(); // idempotent
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&s).unwrap()).unwrap();
        assert_eq!(v["model"], "x");
        let stop = v["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 1);
        assert_eq!(stop[0]["hooks"][0]["command"], "/opt/homebrew/bin/wta status waiting");
        assert_eq!(stop[0]["hooks"][1]["command"], "echo mine");
        assert_eq!(v["hooks"]["Notification"].as_array().unwrap().len(), 1);
        assert_eq!(v["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"], "/opt/homebrew/bin/wta status running");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn write_status_hooks_drops_dead_hooks_with_other_states() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("wta-hooks-dead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let exe = d.join("wta");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let s = d.join("settings.json");
        std::fs::write(
            &s,
            r#"{"hooks":{"Notification":[{"hooks":[{"type":"command","command":"/old/wta status needs-input"},{"type":"command","command":"echo mine"}]}],
                "Stop":[{"hooks":[{"type":"command","command":"/old/wta status stop"}]}]}}"#,
        )
        .unwrap();
        assert_eq!(crate::selfpath::broken_hook_bins(&s), vec!["/old/wta".to_string()]);
        let exe = exe.to_string_lossy();
        write_status_hooks(&s, &exe).unwrap();
        assert!(crate::selfpath::broken_hook_bins(&s).is_empty(), "doctor is clean after install-hooks");
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&s).unwrap()).unwrap();
        let n = v["hooks"]["Notification"].as_array().unwrap();
        assert_eq!(n.len(), 2);
        assert_eq!(n[0]["hooks"].as_array().unwrap().len(), 1);
        assert_eq!(n[0]["hooks"][0]["command"], "echo mine");
        assert_eq!(n[1]["hooks"][0]["command"], format!("{exe} status needs_input"));
        let stop = v["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 1);
        assert_eq!(stop[0]["hooks"][0]["command"], format!("{exe} status waiting"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn lookups_do_not_create_repo_dir_but_writes_do() {
        let dir = std::env::temp_dir().join(format!("wta-phantom-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        TEST_WTA_DIR.with(|d| *d.borrow_mut() = Some(dir.clone()));
        let rd = repo_dir("ghost").unwrap();
        assert!(read_state("ghost", "t").is_none());
        assert!(read_states("ghost").unwrap().is_empty());
        assert!(read_comments("ghost", "t").is_empty());
        assert!(read_order("ghost").is_empty());
        assert!(base_of("ghost", "t").is_none());
        remove_state("ghost", "t");
        write_comments("ghost", "t", &[]).unwrap(); // clearing an empty queue writes nothing
        assert!(!rd.exists(), "a lookup must not leave a phantom repo dir");
        // every write path makes the dir itself
        record("r1", "t", "running", "/x").unwrap();
        assert_eq!(read_state("r1", "t").unwrap().status, "running");
        update("r2", "t", |s| s.pinned = true).unwrap();
        assert!(read_state("r2", "t").is_some());
        write_comments("r3", "t", &["n".to_string()]).unwrap();
        assert_eq!(read_comments("r3", "t"), vec!["n".to_string()]);
        write_order("r4", &HashMap::from([("t".to_string(), 1)])).unwrap();
        assert_eq!(read_order("r4").get("t"), Some(&1));
        TEST_WTA_DIR.with(|d| *d.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_all_states_prunes_old_empty_repo_dirs() {
        let dir = std::env::temp_dir().join(format!("wta-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        TEST_WTA_DIR.with(|d| *d.borrow_mut() = Some(dir.clone()));
        let root = state_root().unwrap();
        let age = |p: &Path| {
            let t = SystemTime::now() - std::time::Duration::from_secs(2 * 3600);
            std::fs::File::open(p).unwrap().set_modified(t).unwrap();
        };
        let old_empty = root.join("old-ghost");
        let new_empty = root.join("new-ghost");
        let old_other = root.join("old-other");
        std::fs::create_dir_all(&old_empty).unwrap();
        std::fs::create_dir_all(&new_empty).unwrap();
        std::fs::create_dir_all(old_other.join("comments")).unwrap(); // not empty: kept
        age(&old_empty);
        age(&old_other);
        record("live", "t", "running", "/x").unwrap();
        age(&repo_dir("live").unwrap());
        let all = read_all_states().unwrap();
        assert_eq!(all.len(), 1);
        assert!(!old_empty.exists(), "an old empty repo dir is pruned");
        assert!(new_empty.exists(), "a fresh dir may be a writer's: kept");
        assert!(old_other.exists(), "a non-empty dir is kept");
        assert!(repo_dir("live").unwrap().exists());
        TEST_WTA_DIR.with(|d| *d.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
