use anyhow::{bail, Context, Result};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{status, tmux};

/// Stable short id for a repo (hash of its canonical root path). Namespaces tmux
/// session names + on-disk state so two repos with the same task name never
/// collide (`wta-<repo>-<task>`, `~/.wta/state/<repo>/<task>.json`).
pub fn repo_id_of(root: &Path) -> String {
    let canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut h = DefaultHasher::new();
    h.write(canon.to_string_lossy().as_bytes());
    format!("{:08x}", h.finish() as u32)
}

pub fn repo_id() -> Result<String> {
    Ok(repo_id_of(&repo_root()?))
}

/// Keep wta's ephemeral files (`board.md`, `run-log.md`, logs) out of `git status`
/// and out of a stray `git add -A`, without ignoring the tracked `.wta/*.sh` stubs.
fn ensure_wta_gitignore(dir: &Path) {
    let gi = dir.join(".gitignore");
    if !gi.exists() {
        let _ = std::fs::write(&gi, "board.md\nrun-log.md\n*.log\n");
    }
}

/// Add wta-injected files to this worktree's git exclude, so the AGENT's own
/// `git add -A` (or push) can never stage/commit them — closing the "injected
/// context / fleet digest could be committed & pushed" leak. Uses `--git-path` so
/// git itself tells us which exclude file it honors for this worktree.
fn exclude_in_worktree(wt: &Path, files: &[String]) {
    if files.is_empty() {
        return;
    }
    let p = match run_git(&["rev-parse", "--git-path", "info/exclude"], Some(wt)) {
        Ok(s) => s.trim().to_string(),
        Err(_) => return,
    };
    let exclude = if Path::new(&p).is_absolute() { PathBuf::from(&p) } else { wt.join(&p) };
    if let Some(parent) = exclude.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let existing = std::fs::read_to_string(&exclude).unwrap_or_default();
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&exclude) {
        for name in files {
            let pat = format!("/{name}"); // anchored to the worktree root
            if !existing.lines().any(|l| l.trim() == pat || l.trim() == name.as_str()) {
                let _ = writeln!(f, "{pat}");
            }
        }
    }
}

/// Append an audit line to `<repo>/.wta/run-log.md` — but only if the repo has
/// opted into wta conventions (a `.wta/` dir already exists), so we never create
/// files in a repo that isn't using them.
fn append_run_log(root: &Path, task: &str, action: &str) {
    let dir = root.join(".wta");
    if !dir.is_dir() {
        return;
    }
    ensure_wta_gitignore(&dir);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let line = format!("- `{now}`  **{action}**  {task}\n");
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("run-log.md")) {
        let _ = f.write_all(line.as_bytes());
    }
}

pub struct Worktree {
    pub task: String,
    pub path: PathBuf,
    pub branch: String,
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}
fn worktree_subdir() -> String {
    env_or("WTA_WORKTREE_DIR", ".agents")
}
fn agent_cmd() -> String {
    env_or("WTA_AGENT_CMD", "claude")
}
/// Args appended to the agent command when *resuming* a stopped agent, so it
/// continues the previous conversation in its dir instead of starting fresh. Per
/// engine: claude → `--continue`, codex → `resume --last`. `override_args`
/// (`WTA_AGENT_RESUME_ARGS`, may be empty) wins. `None` = no known resume flag for
/// this engine: relaunch it fresh.
fn resume_args_for(prog: &str, override_args: Option<&str>) -> Option<Vec<String>> {
    if let Some(a) = override_args {
        return Some(a.split_whitespace().map(String::from).collect());
    }
    let base = prog.rsplit('/').next().unwrap_or(prog);
    if crate::roles::is_claude(prog) {
        Some(vec!["--continue".into()])
    } else if base == "codex" {
        Some(vec!["resume".into(), "--last".into()])
    } else {
        None
    }
}

/// Permission bypass from the env: ON unless `WTA_SKIP_PERMISSIONS=0` (`--safe`).
fn env_skip_permissions() -> bool {
    std::env::var("WTA_SKIP_PERMISSIONS").map(|v| v != "0").unwrap_or(true)
}

/// How an agent is launched: its tokenized command (engine + role model/effort)
/// and whether permission prompts are skipped.
#[derive(Clone, Debug, PartialEq)]
struct Launch {
    cmd: Vec<String>,
    skip_perms: bool,
}

impl Launch {
    /// From the current env (`WTA_AGENT_CMD`, `WTA_SKIP_PERMISSIONS`) — used at spawn.
    fn from_env() -> Launch {
        Launch { cmd: agent_cmd().split_whitespace().map(String::from).collect(), skip_perms: env_skip_permissions() }
    }
    /// What the agent was spawned with (saved in its state), so a resume keeps its
    /// engine/model/`--safe`. Old state files without it fall back to the env. The env
    /// can only make it safer: `WTA_SKIP_PERMISSIONS=0` turns the bypass off for every
    /// resume, even for agents spawned with it on.
    fn for_agent(st: Option<&status::AgentState>) -> Launch {
        let env = Launch::from_env();
        Launch {
            cmd: st.and_then(|s| s.agent_cmd.clone()).filter(|c| !c.is_empty()).unwrap_or(env.cmd),
            skip_perms: st.and_then(|s| s.skip_permissions).unwrap_or(env.skip_perms) && env.skip_perms,
        }
    }
    fn prog(&self) -> &str {
        self.cmd.first().map(String::as_str).unwrap_or("")
    }
    fn is_claude(&self) -> bool {
        crate::roles::is_claude(self.prog())
    }
    /// The agent's argv: command, then the permission bypass (claude only), then `tail`.
    fn argv(&self, tail: &[String]) -> Vec<String> {
        let mut v = self.cmd.clone();
        // Permission bypass is ON BY DEFAULT for the claude CLI (Claude's flag is
        // `--dangerously-skip-permissions`) — agents run in isolated worktrees. Opt out
        // per-agent with `wta new --safe`, or globally with WTA_SKIP_PERMISSIONS=0.
        if self.is_claude() && self.skip_perms {
            v.push("--dangerously-skip-permissions".to_string());
        }
        v.extend_from_slice(tail);
        v
    }
}
fn context_files() -> Vec<String> {
    let mut v: Vec<String> = env_or("WTA_CONTEXT_FILES", "CLAUDE.local.md .env .env.local .mcp.json")
        .split_whitespace()
        .map(|s| s.to_string())
        .collect();
    // Opt-in: carry the repo's accumulated tool-permission grants
    // (`.claude/settings.local.json` → permissions.allow) into each worktree so
    // agents don't re-approve every Bash/Edit. OFF by default — it lets agents run
    // those tools UNPROMPTED, which is a real grant you should make deliberately.
    if std::env::var("WTA_COPY_PERMISSIONS").map(|x| x != "0" && !x.is_empty()).unwrap_or(false) {
        v.push(".claude/settings.local.json".to_string());
    }
    v
}

/// Extra files to seed into each new worktree, from `.wta/worktree-include` — one
/// gitignore-style pathspec per line (`#` comments). A fresh worktree only gets
/// TRACKED files, so agents miss `.env.local`, certs, `.venv`, build artifacts they
/// need. We resolve the patterns to actual IGNORED files via git's own matcher
/// (`git ls-files --others --ignored --exclude-standard`), so there's no new glob
/// dependency and the semantics match `.gitignore`. Returns repo-relative paths.
fn worktree_include_matches(root: &Path) -> Vec<String> {
    let text = match std::fs::read_to_string(root.join(".wta/worktree-include")) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    let patterns: Vec<String> = text
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.to_string())
        .collect();
    if patterns.is_empty() {
        return Vec::new();
    }
    let mut c = Command::new("git");
    let flags = [
        "ls-files",
        "--others",
        "--ignored",
        "--exclude-standard",
        "-z",
        "--",
    ];
    c.args(flags).args(&patterns).current_dir(root);
    let out = match c.output() {
        Ok(o) if o.status.success() => o.stdout,
        _ => return Vec::new(),
    };
    String::from_utf8_lossy(&out)
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

/// Copy one repo-relative path (file or dir) from `root` into `wt`, creating parent
/// dirs. Returns true on a successful copy. Shared by the context-file and
/// worktree-include seeding.
fn copy_into_worktree(root: &Path, wt: &Path, rel: &str) -> bool {
    let src = root.join(rel);
    if !src.exists() {
        return false;
    }
    let dst = wt.join(rel);
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    if src.is_dir() {
        Command::new("cp").args(["-R"]).arg(&src).arg(&dst).status().map(|s| s.success()).unwrap_or(false)
    } else {
        std::fs::copy(&src, &dst).is_ok()
    }
}

fn run_git(args: &[&str], cwd: Option<&Path>) -> Result<String> {
    let mut c = Command::new("git");
    c.args(args);
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    let out = c.output().context("failed to spawn git")?;
    if !out.status.success() {
        bail!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn repo_root() -> Result<PathBuf> {
    // The MAIN repo root, even when invoked from a linked worktree — so the repo id
    // (and thus tmux session names + the state dir) is identical no matter where wta is
    // run. `--show-toplevel` returns the WORKTREE's own root inside a worktree, which
    // hashed to a DIFFERENT ("phantom") repo id: the global dashboard then listed that
    // root's agents under two groups and they flickered as the tied sort reordered them.
    let cwd = std::env::current_dir().context("no current dir")?;
    if let Some(root) = main_root_of(&cwd) {
        return Ok(root);
    }
    let out = run_git(&["rev-parse", "--show-toplevel"], None).context("not inside a git repo")?;
    Ok(PathBuf::from(out.trim()))
}

/// The checked-out branch at `root`, or `None` if detached (returns "HEAD").
fn current_branch(root: &Path) -> Option<String> {
    run_git(&["rev-parse", "--abbrev-ref", "HEAD"], Some(root))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|b| !b.is_empty() && b != "HEAD")
}

pub fn base_branch(root: &Path) -> String {
    for b in ["main", "master"] {
        if run_git(
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{b}"),
            ],
            Some(root),
        )
        .is_ok()
        {
            return b.to_string();
        }
    }
    "HEAD".to_string()
}

pub fn worktrees_dir(root: &Path) -> PathBuf {
    root.join(worktree_subdir())
}
/// Prefix for the branch a NEW agent creates. Empty by default, so the branch is just
/// the task name (like Superset). Set `WTA_BRANCH_PREFIX=agent/` (or your own) to
/// prefix them.
fn branch_prefix() -> String {
    std::env::var("WTA_BRANCH_PREFIX").unwrap_or_default()
}
/// The branch name a NEW agent's worktree is created on.
fn branch_name(task: &str) -> String {
    format!("{}{task}", branch_prefix())
}
/// The branch an EXISTING agent's worktree is *actually* on — robust to any
/// `WTA_BRANCH_PREFIX`, to legacy `agent/<task>` agents, and to the agent switching
/// branches itself. Falls back to the name we'd have created if the worktree is gone.
fn agent_branch(root: &Path, task: &str) -> String {
    current_branch(&worktrees_dir(root).join(task)).unwrap_or_else(|| branch_name(task))
}

/// Reject task names that aren't safe as a tmux session name, a filesystem path,
/// and a git branch all at once — keeping those three representations identical
/// (no `/`, `.`, `..`, spaces, etc. that would diverge or escape `.agents`).
fn validate_task(task: &str) -> Result<()> {
    if task.is_empty() || task.len() > 64 {
        bail!("task name must be 1–64 characters");
    }
    if task.starts_with('-') {
        bail!("task name can't start with '-'");
    }
    if !task.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        bail!("invalid task name '{task}' — use letters, digits, '-' and '_' only");
    }
    // "order" would share <repo>/order.json with the dashboard's reorder map, so the
    // agent's state file and the ordering sidecar would clobber each other.
    if task == "order" {
        bail!("'order' is reserved (it collides with the dashboard's ordering file) — pick another name");
    }
    Ok(())
}

/// Create the worktree + copy context + optional setup, returning the worktree
/// path. If `base` is given, the new `agent/<task>` branch starts from it;
/// otherwise from HEAD.
fn make_worktree(task: &str, base: Option<&str>, idx: u32) -> Result<(PathBuf, PathBuf, Vec<String>)> {
    validate_task(task)?;
    let root = repo_root()?;
    let branch = branch_name(task);
    let wt = worktrees_dir(&root).join(task);
    if wt.exists() {
        bail!("worktree already exists: {}", wt.display());
    }
    let wt_str = wt.to_string_lossy().into_owned();

    // Self-heal stale admin entries (a worktree dir deleted out from under git still
    // "claims" its branch) so the add below doesn't fail with "already used by
    // worktree at <missing-path>".
    let _ = run_git(&["worktree", "prune"], Some(&root));

    let branch_exists = run_git(
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
        Some(&root),
    )
    .is_ok();
    if branch_exists {
        // Reusing a leftover branch (e.g. after a non-force `rm` that couldn't
        // delete an unmerged branch) would silently ignore an explicit --base and
        // resurrect the old agent's commits. Refuse rather than mislead.
        if base.is_some() {
            bail!("branch {branch} already exists — `wta rm --force {task}` to recreate it from --base, or omit --base to reuse the existing branch");
        }
        run_git(&["worktree", "add", &wt_str, &branch], Some(&root))?;
    } else if let Some(base) = base {
        run_git(
            &["worktree", "add", "-b", &branch, &wt_str, base],
            Some(&root),
        )?;
    } else {
        run_git(&["worktree", "add", "-b", &branch, &wt_str], Some(&root))?;
    }

    // Seed the worktree with files git won't carry over: the named context files
    // (CLAUDE.local.md/.env/…) plus anything matched by `.wta/worktree-include`.
    let mut injected = Vec::new();
    let mut to_seed = context_files();
    for m in worktree_include_matches(&root) {
        if !to_seed.contains(&m) {
            to_seed.push(m);
        }
    }
    for rel in to_seed {
        if copy_into_worktree(&root, &wt, &rel) {
            injected.push(rel);
        }
    }

    let setup = root.join(".wta/setup.sh");
    if setup.exists() {
        let port = port_base(idx);
        let _ = Command::new("bash")
            .arg(&setup)
            .current_dir(&wt)
            .env("WTA_TASK", task)
            .env("WTA_ROOT", &root)
            .env("WTA_INDEX", idx.to_string())
            .env("WTA_PORT_BASE", port.to_string())
            .status();
    }
    Ok((root, wt, injected))
}

/// Lowest free isolation slot (0..100) among the repo's current agents, so
/// parallel agents get DISTINCT `WTA_INDEX`/`WTA_PORT_BASE` (no birthday
/// collisions). The chosen slot is persisted per agent (`AgentState.index`) so it
/// stays stable across resume. Exposed to the pane AND `.wta/setup.sh` — use e.g.
/// `PORT=$WTA_PORT_BASE npm run dev`, DB `myapp_$WTA_INDEX`.
fn assign_slot(repo: &str) -> u32 {
    let used: std::collections::HashSet<u32> = status::read_states(repo)
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.index)
        .collect();
    (0u32..100).find(|i| !used.contains(i)).unwrap_or(0)
}
fn port_base(idx: u32) -> u32 {
    13000 + idx * 10
}

/// Build the tmux pane command: `env WTA_TASK=… WTA_REPO=… WTA_INDEX=… WTA_PORT_BASE=… <agent_cmd> <tail…>`.
/// The `env` wrapper lets the agent's Claude Code hooks (`wta status`) record
/// state under the right repo + task, and gives the agent its isolation slot.
fn agent_argv(repo: &str, task: &str, idx: u32, launch: &Launch, tail: &[String]) -> (String, Vec<String>) {
    let mut extra = vec![
        format!("WTA_TASK={task}"),
        format!("WTA_REPO={repo}"),
        format!("WTA_INDEX={idx}"),
        format!("WTA_PORT_BASE={}", port_base(idx)),
    ];
    // an agent on another Claude account (`wta account`) runs with that config dir
    if let Some(dir) = status::read_state(repo, task)
        .and_then(|s| s.account)
        .and_then(|a| crate::account::dir_for(&a))
    {
        extra.push(format!("CLAUDE_CONFIG_DIR={}", dir.display()));
    }
    // tmux execs program+args directly (no shell), so a multi-word agent command
    // (`claude --model haiku`, `npx foo`) is kept tokenized, not one argv element.
    extra.extend(launch.argv(tail));
    ("env".to_string(), extra)
}

/// Hint for `wta new` when the repo has no agent-instructions file — agents ground
/// much better with one. `None` if a file already exists. Prints only; never
/// creates or commits anything.
pub fn instructions_hint() -> Option<String> {
    let root = repo_root().ok()?;
    let has = ["AGENTS.md", "CLAUDE.md", "GEMINI.md", ".github/copilot-instructions.md", ".cursorrules"]
        .iter()
        .any(|f| root.join(f).exists());
    if has {
        None
    } else {
        Some("tip: no AGENTS.md/CLAUDE.md in this repo — a short instructions file makes agents noticeably more reliable.".into())
    }
}

/// Pre-accept Claude Code's folder-trust for a worktree path by setting
/// `projects[<abs path>].hasTrustDialogAccepted = true` in `~/.claude.json` (the
/// vendor-suggested workaround) BEFORE the agent starts — so agents spawned from
/// the CLI (`wta new`/`fanout`/`review`), where the dash isn't watching to dismiss
/// the dialog, don't get stuck on the trust prompt. Claude-only, gated by
/// `WTA_AUTO_TRUST`, best-effort, preserves every existing key.
fn preseed_claude_trust(wt: &Path, is_claude: bool) {
    if std::env::var("WTA_AUTO_TRUST").map(|v| v == "0").unwrap_or(false) {
        return;
    }
    if !is_claude {
        return; // only meaningful for the claude CLI
    }
    let base = std::env::var("CLAUDE_CONFIG_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir);
    let path = match base {
        Some(b) => b.join(".claude.json"),
        None => return,
    };
    let abs = std::fs::canonicalize(wt).unwrap_or_else(|_| wt.to_path_buf());
    let key = abs.to_string_lossy().into_owned();
    // Missing file → create; existing-but-unparseable → BAIL (never clobber the
    // real config, which holds the oauth token + all session state).
    let mut root: serde_json::Value = match std::fs::read(&path) {
        Ok(b) => match serde_json::from_slice(&b) {
            Ok(v) => v,
            Err(_) => return,
        },
        Err(_) => serde_json::json!({}),
    };
    if !root.is_object() {
        return;
    }
    let projects = root.as_object_mut().unwrap().entry("projects").or_insert_with(|| serde_json::json!({}));
    if !projects.is_object() {
        return;
    }
    let entry = projects.as_object_mut().unwrap().entry(key).or_insert_with(|| serde_json::json!({}));
    match entry.as_object_mut() {
        // already trusted → skip the rewrite (shrinks the last-writer-wins window)
        Some(o) if o.get("hasTrustDialogAccepted").and_then(|v| v.as_bool()) == Some(true) => return,
        Some(o) => {
            o.insert("hasTrustDialogAccepted".into(), serde_json::json!(true));
        }
        None => return,
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(&root) {
        // per-process tmp so two concurrent writers never share the same inode
        // (a shared tmp could be truncated by one while the other renames it)
        let tmp = path.with_extension(format!("json.wta-tmp.{}", std::process::id()));
        if std::fs::write(&tmp, &bytes).is_ok() {
            // the config holds the oauth token — keep it private
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
            }
            if std::fs::rename(&tmp, &path).is_err() {
                let _ = std::fs::remove_file(&tmp); // don't orphan a config copy
            }
        }
    }
}

pub fn new(task: &str, agent_args: &[String]) -> Result<()> {
    new_impl(task, agent_args, None, None, None)
}

/// Like `new`, but base the agent's branch on an existing branch.
pub fn new_with_base(task: &str, agent_args: &[String], base: &str) -> Result<()> {
    new_impl(task, agent_args, Some(base), None, None)
}

/// Like `new`, but for an agent that replaces `prev` (the dash's recreate): it keeps
/// prev's launch (engine/model/`--safe`), account, tags, pin and parent instead of
/// taking them from the env. Read `prev` BEFORE `rm`, which deletes the state file.
/// It changes no env, so the long-lived, multi-threaded dash can call it.
pub fn new_like(task: &str, base: Option<&str>, prev: Option<&status::AgentState>) -> Result<()> {
    new_impl(task, &[], base, None, prev)
}

/// The launch for a new agent: a recreate keeps the old agent's (old state without
/// one → env); a fresh agent takes the env's.
fn launch_for(prev: Option<&status::AgentState>) -> Launch {
    if prev.is_some() {
        Launch::for_agent(prev)
    } else {
        Launch::from_env()
    }
}

/// The settings a recreated agent takes over from the one it replaces.
fn carry_over(prev: &status::AgentState, s: &mut status::AgentState) {
    s.account = prev.account.clone().filter(|a| !a.is_empty() && a != "default");
    s.tags = prev.tags.clone();
    s.pinned = prev.pinned;
    s.parent = prev.parent.clone();
}

/// Resolve `role` (its engine `cmd` + `--model`/`--effort`) and set `WTA_AGENT_CMD` so
/// the spawned agent uses that role's engine/model/effort. Call before `new` / `fanout`.
/// `role` is any name in `~/.wta/roles.json` (or a built-in like backend/reviewer);
/// unknown names simply fall back to the default engine.
pub fn apply_role(role: &str, cli_model: Option<&str>, cli_effort: Option<&str>) {
    let root = repo_root().ok();
    let base = agent_cmd();
    let (cmd, _) = crate::roles::resolve(role, None, cli_model, cli_effort, &base, root.as_deref());
    std::env::set_var("WTA_AGENT_CMD", cmd);
}

/// Append `content` to the worktree's `CLAUDE.local.md` (create if absent).
/// Returns whether it was written (so the caller can mark it injected).
fn append_local_md(wt: &Path, content: &str) -> bool {
    use std::io::Write;
    match std::fs::OpenOptions::new().create(true).append(true).open(wt.join("CLAUDE.local.md")) {
        Ok(mut f) => f.write_all(content.as_bytes()).is_ok(),
        Err(_) => false,
    }
}

/// A short "other agents active now" snapshot for turn-zero awareness, derived
/// from the worktrees + branches wta already tracks. Empty if this is the only agent.
fn fleet_digest(root: &Path, exclude: &str) -> String {
    let base = base_branch(root);
    let mut rows = Vec::new();
    for w in list_managed().unwrap_or_default() {
        if w.task == exclude {
            continue;
        }
        let files = run_git(&["diff", "--name-only", &format!("{base}...{}", w.branch)], Some(root)).unwrap_or_default();
        let list: Vec<&str> = files.lines().filter(|l| !l.is_empty()).take(4).collect();
        let f = if list.is_empty() { "no changes yet".to_string() } else { list.join(", ") };
        rows.push(format!("- **{}** (branch `{}`): {}", w.task, w.branch, f));
    }
    if rows.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n## Other wta agents active now (snapshot at your creation)\n");
    out.push_str("You are one of several parallel agents, each isolated in its own git worktree:\n");
    for r in rows.iter().take(20) {
        out.push_str(r);
        out.push('\n');
    }
    out.push_str(
        "Avoid editing files another agent owns. Coordinate: `wta send <agent> \"msg\"` to \
         message a peer, `wta board` to see/append shared claims. Re-read this before big refactors/merges.\n",
    );
    out
}

/// Append the fleet digest to the worktree's CLAUDE.local.md (create if absent).
/// Returns "CLAUDE.local.md" if written, so the caller records it as injected
/// (keeping it out of pushes).
fn write_fleet_digest(root: &Path, wt: &Path, task: &str) -> Option<String> {
    let digest = fleet_digest(root, task);
    if digest.is_empty() {
        return None;
    }
    let file = wt.join("CLAUDE.local.md");
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&file).ok()?;
    f.write_all(digest.as_bytes()).ok()?;
    Some("CLAUDE.local.md".to_string())
}

fn new_impl(
    task: &str,
    agent_args: &[String],
    base: Option<&str>,
    seed: Option<&str>,
    prev: Option<&status::AgentState>,
) -> Result<()> {
    validate_task(task)?;
    let repo = repo_id()?;
    let idx = assign_slot(&repo); // pick the slot before creating, so setup.sh sees it
    let (root, wt, mut injected) = make_worktree(task, base, idx)?;
    // handoff / caller-supplied context, seeded into CLAUDE.local.md before the agent starts
    if let Some(note) = seed {
        if append_local_md(&wt, note) && !injected.iter().any(|f| f == "CLAUDE.local.md") {
            injected.push("CLAUDE.local.md".to_string());
        }
    }
    // turn-zero awareness: tell the new agent who else is active + how to coordinate
    if let Some(f) = write_fleet_digest(&root, &wt, task) {
        if !injected.contains(&f) {
            injected.push(f);
        }
    }
    // opt-in safety seatbelt: block force-push / rm -rf / reset --hard via a PreToolUse hook
    if let Some(f) = crate::guard::seed_worktree(&root, &wt) {
        if !injected.contains(&f) {
            injected.push(f);
        }
    }
    // git-exclude every injected file in the worktree so the agent's own commits
    // (or push) can never publish local context / the fleet digest
    exclude_in_worktree(&wt, &injected);
    // persist slot + injected list first, so the "running" record below merges over it
    let _ = status::record_meta(&repo, task, idx, &injected);
    // persist the base branch this agent targets: an explicit --base, else the branch
    // we branched off (HEAD's branch), else the repo default. Read back by the dash
    // (which branch is it on?) and `wta push --pr` (so the PR targets the right base).
    let resolved_base = base
        .map(|b| b.to_string())
        .unwrap_or_else(|| current_branch(&root).unwrap_or_else(|| base_branch(&root)));
    let _ = status::record_base(&repo, task, &resolved_base);
    // persist the agent CLI basename so the dashboard can screen-manifest-detect the
    // status of non-Claude agents (which don't report state via hooks)
    let launch = launch_for(prev);
    if !launch.prog().is_empty() {
        let _ = status::record_engine(&repo, task, launch.prog());
    }
    // persist the resolved command + `--safe`, so a resume relaunches the same
    // engine/model/effort/permissions, not the global default. `agent_args` (after
    // `--`) are NOT saved: they mix flags with the first prompt, so they apply to the
    // first launch only — use --role/--model/WTA_AGENT_CMD for a flag that persists.
    let _ = status::update(&repo, task, |s| {
        s.agent_cmd = Some(launch.cmd.clone());
        s.skip_permissions = Some(launch.skip_perms);
    });
    // `wta new --account <name>`: the pane gets that account's CLAUDE_CONFIG_DIR.
    // A recreate keeps the old agent's account (and tags/pin/parent) instead.
    if let Some(p) = prev {
        let _ = status::update(&repo, task, |s| carry_over(p, s));
    } else if let Ok(acct) = std::env::var("WTA_ACCOUNT") {
        if !acct.is_empty() && acct != "default" {
            let _ = status::update(&repo, task, |s| s.account = Some(acct.clone()));
        }
    }
    preseed_claude_trust(&wt, launch.is_claude()); // avoid the folder-trust dialog on this fresh worktree
    let wt_str = wt.to_string_lossy().into_owned();
    let session = tmux::session_name(&repo, task);
    let (prog, extra) = agent_argv(&repo, task, idx, &launch, agent_args);
    tmux::new_session(&session, &wt, &prog, &extra)?;
    tmux::set_label(&session, &repo_name(&root), task);
    let _ = status::record(&repo, task, "running", &wt_str);
    Ok(())
}

/// Spawn N agents on the same prompt off one base branch — the front half of a
/// "spawn → compare (`wta matrix`) → merge the winner (`wta push`) → drop the
/// rest (`wta rm`)" loop. Names them `<name>-1..N`.
pub fn fanout(name: &str, count: u32, base: Option<&str>, agent_args: &[String]) -> Result<()> {
    if count == 0 {
        bail!("--count must be >= 1");
    }
    eprintln!("fanout: starting {count} agents on the same prompt — each is a full agent run (token cost ×{count}).");
    let mut ok = 0u32;
    for i in 1..=count {
        let task = format!("{name}-{i}");
        let r = match base {
            Some(b) => new_with_base(&task, agent_args, b),
            None => new(&task, agent_args),
        };
        match r {
            Ok(_) => {
                ok += 1;
                // siblings share a parent, so the dash nests them under one `name` group
                // and `wta compare <name>` can rank them
                if let Ok(repo) = repo_id() {
                    let _ = status::update(&repo, &task, |s| s.parent = Some(name.to_string()));
                }
                println!("  started {task}");
            }
            Err(e) => println!("  skipped {task}: {e}"),
        }
    }
    println!("fanout: {ok}/{count} started. Compare them with `wta compare {name}` (or `=` in `wta dash`),");
    println!("        then keep the winner with `wta compare {name} --keep <task>` (removes the rest).");
    Ok(())
}

/// Spawn an INDEPENDENT reviewer agent on a builder's branch (maker/checker —
/// agents can't self-grade). Names it `review-<builder>`, based on the builder's
/// branch so it can see + test the changes. Optionally uses a different/cheaper
/// agent CLI (`--by` / `WTA_REVIEW_AGENT_CMD`).
/// The prompt for `wta review --decisions`: audit the builder's choices (what it
/// decided, dropped, added unasked, or misread) from its transcripts + the diff.
/// `transcripts` is newest first; empty → the reviewer works from the diff alone.
fn decisions_prompt(base: &str, transcripts: &[PathBuf]) -> String {
    let sources = if transcripts.is_empty() {
        "No transcript of the builder's conversation was found (a non-Claude agent, \
         or the history was cleaned up). Work from the diff, the commit messages and \
         `.wta/task.md` (if present) to infer what was asked."
            .to_string()
    } else {
        let list: Vec<String> = transcripts.iter().take(5).map(|p| format!("  - {}", p.display())).collect();
        format!(
            "The builder's conversation transcripts (JSONL, newest first):\n{}\n\
             They can be large — extract the user's requests instead of reading them \
             whole, e.g. `jq -r 'select(.type==\"user\") | .message.content | if type==\"string\" \
             then . else (.[]? | select(.type==\"text\") | .text) end' FILE`, and grep \
             the assistant turns for the reasoning behind specific edits.",
            list.join("\n")
        )
    };
    format!(
        "You are an INDEPENDENT reviewer auditing the DECISIONS another agent made on \
         this branch versus `{base}`. Do NOT trust the author's claims or summaries.\n\n\
         {sources}\n\n\
         Compare what the user asked for with the diff (`git diff {base}...HEAD`) and \
         `.wta/task.md` (if present). Report, citing file:line and the request it relates to:\n\
         1. DECISIONS — non-obvious choices the agent made, the reasonable alternative, \
         and why it matters.\n\
         2. DROPPED — anything asked for that was skipped, descoped or only partly done.\n\
         3. UNASKED — changes nobody requested (refactors, new deps, behavior changes).\n\
         4. MISREAD — places where the agent seems to have misunderstood the request.\n\
         Write \"none\" for an empty section. Then run the tests/build. End with a single \
         line exactly: `REVIEW: PASS` or `REVIEW: FAIL` (FAIL if anything in 2–4 needs \
         the user's attention)."
    )
}

/// Why an existing reviewer agent must not be silently replaced: its session is live, or
/// its worktree/branch holds work that would be lost. `None` = absent or safe to clear.
fn reviewer_busy(root: &Path, repo: &str, reviewer: &str) -> Option<String> {
    if tmux::has_session(&tmux::session_name(repo, reviewer)) {
        return Some("is still running".to_string());
    }
    let wt = worktrees_dir(root).join(reviewer);
    if wt.exists() {
        return unsaved_work(root, &wt, &agent_branch(root, reviewer)).map(|w| format!("has {w}"));
    }
    None
}

pub fn review(
    spec: &str,
    by: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
    decisions: bool,
    replace: bool,
) -> Result<()> {
    let Located { root, task: builder, wt: builder_wt, .. } = locate_or_branch(spec)?;
    let builder: &str = &builder;
    // The reviewer is a new worktree, created from the cwd's repo — use the builder's.
    enter_repo(&root)?;
    let builder_branch = agent_branch(&root, builder);
    let exists = run_git(
        &["show-ref", "--verify", "--quiet", &format!("refs/heads/{builder_branch}")],
        Some(&root),
    )
    .is_ok();
    if !exists {
        bail!("no agent '{builder}' (branch {builder_branch} not found)");
    }
    let base = base_branch(&root);
    let reviewer = format!("review-{builder}");
    if !replace {
        if let Some(why) = reviewer_busy(&root, &repo_id_of(&root), &reviewer) {
            bail!("'{reviewer}' already exists and {why} — finish or `wta rm` it, or rerun with `wta review {builder} --replace` to discard it");
        }
    }
    let _ = rm_in(&repo_id_of(&root), &root, &reviewer, true); // clear any prior review so re-review is clean

    let prompt = if decisions {
        // The builder's own dir (`locate` already took an adopted agent's cwd from its state).
        decisions_prompt(&base, &crate::cost::transcripts_for(&builder_wt))
    } else {
        format!(
            "You are an INDEPENDENT code reviewer. Another agent wrote the changes on \
             this branch versus `{base}`. Do NOT trust the author's claims. Inspect the \
             diff (`git diff {base}...HEAD`), run the tests/build, and confirm it does \
             what was intended. Report concrete issues, then end with a single line \
             exactly: `REVIEW: PASS` or `REVIEW: FAIL`."
        )
    };
    // reviewer runs an (optionally cheaper / different) agent CLI. This is a
    // one-shot CLI process, so overriding its own WTA_AGENT_CMD env is safe.
    // `--by` is an explicit command override (top precedence); otherwise the reviewer
    // base is WTA_REVIEW_AGENT_CMD, falling back to the worker command.
    let rev_base = std::env::var("WTA_REVIEW_AGENT_CMD").ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(agent_cmd);
    let (cmd, _) = crate::roles::resolve("reviewer", by, model, effort, &rev_base, Some(&root));
    std::env::set_var("WTA_AGENT_CMD", &cmd);
    new_with_base(&reviewer, &[prompt], &builder_branch)?;
    let _ = status::update(&repo_id_of(&root), &reviewer, |s| s.parent = Some(builder.to_string()));
    println!("started reviewer '{reviewer}' on {builder}'s branch — watch it in `wta dash`");
    Ok(())
}

/// `wta init` — scaffold `.wta/` convention stubs (verify/setup/teardown) if
/// absent. Explicit + idempotent; never overwrites, never touches tracked files.
pub fn init() -> Result<()> {
    let root = repo_root()?;
    let dir = root.join(".wta");
    std::fs::create_dir_all(&dir)?;
    ensure_wta_gitignore(&dir);
    let files = [
        ("verify.sh", "#!/usr/bin/env bash\n# wta runs this per agent to gate merges — exit non-zero on failure.\nset -eo pipefail\n# e.g.: cargo test   |   npm test   |   pytest -q   |   make check\n"),
        ("setup.sh", "#!/usr/bin/env bash\n# Runs in each fresh worktree on `wta new`.\n# Isolation slots are available as $WTA_INDEX (0-99) and $WTA_PORT_BASE.\n# e.g.: ln -s ../../node_modules node_modules\n"),
        ("teardown.sh", "#!/usr/bin/env bash\n# Runs on `wta rm`, before the worktree is removed.\n# e.g.: docker compose -p \"$WTA_TASK\" down\n"),
    ];
    let mut created = Vec::new();
    for (name, body) in files {
        let p = dir.join(name);
        if !p.exists() {
            std::fs::write(&p, body)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755));
            }
            created.push(name);
        }
    }
    // A non-executable text file: gitignore-style patterns for the ignored files each
    // fresh worktree should be seeded with (a fresh worktree only gets tracked files).
    let inc = dir.join("worktree-include");
    if !inc.exists() {
        std::fs::write(
            &inc,
            "# One gitignore-style pattern per line. Matching IGNORED files are copied\n# into each new worktree so agents have the env they need. Keep it small —\n# symlink big dirs (node_modules) from .wta/setup.sh instead of copying them.\n# .env.local\n# certs/\n",
        )?;
        created.push("worktree-include");
    }
    if created.is_empty() {
        println!(".wta/ is already set up (verify.sh, setup.sh, teardown.sh, worktree-include)");
    } else {
        println!("scaffolded .wta/{{{}}} — edit them for your stack", created.join(", "));
    }
    Ok(())
}

/// The MAIN repo root, resolved from anywhere (incl. a linked worktree) via
/// `--git-common-dir` — so `wta board` works whether you or an agent runs it.
/// The MAIN repo root for a directory anywhere inside a repo or one of its worktrees
/// (`git rev-parse --git-common-dir` → the shared `.git`'s parent). Works from a
/// worktree subdirectory, unlike a fixed parent-hop. `None` if `dir` isn't in a repo.
pub fn main_root_of(dir: &Path) -> Option<PathBuf> {
    let out = run_git(&["rev-parse", "--git-common-dir"], Some(dir)).ok()?;
    let raw = out.trim();
    let gc = if Path::new(raw).is_absolute() { PathBuf::from(raw) } else { dir.join(raw) };
    let gc = std::fs::canonicalize(&gc).unwrap_or(gc);
    gc.parent().map(|p| p.to_path_buf())
}

fn main_root() -> Result<PathBuf> {
    let cwd = std::env::current_dir().context("no current dir")?;
    main_root_of(&cwd).context("not inside a git repo")
}

/// Shared coordination board at `<main-root>/.wta/board.md`. `wta board` prints it;
/// `wta board "<text>"` appends a claim (O_APPEND, one line, no locks). Advisory —
/// agents read it at turn-zero / when told; the relay is the mid-session channel.
pub fn board(entry: Option<&str>) -> Result<()> {
    let dir = main_root()?.join(".wta");
    let file = dir.join("board.md");
    match entry {
        Some(text) if !text.trim().is_empty() => {
            std::fs::create_dir_all(&dir)?;
            ensure_wta_gitignore(&dir);
            let from = std::env::var("WTA_TASK").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "you".into());
            let line = format!("- [{from}] {}\n", text.trim().replace('\n', " "));
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&file)?;
            f.write_all(line.as_bytes())?;
            println!("board += {}", line.trim());
        }
        _ => match std::fs::read_to_string(&file) {
            Ok(s) if !s.trim().is_empty() => print!("{s}"),
            _ => println!("(board empty — claim work with: wta board \"owning src/auth/**\")"),
        },
    }
    Ok(())
}

/// Peer relay: type a note into another agent's pane — the only channel that
/// reaches a running agent mid-session. Agents can call `wta send` themselves
/// (their pane has the wta binary + WTA_* env). REFUSES if the target is at a
/// dialog (so the message can't silently answer a permission/trust prompt) or busy.
pub fn send(spec: &str, message: &str, json: bool) -> Result<()> {
    let msg = message.trim();
    if msg.is_empty() {
        bail!("nothing to send");
    }
    // An agent's own pane names its repo (WTA_REPO): a peer there wins. Else find the
    // agent from any directory.
    let peer = std::env::var("WTA_REPO").ok().filter(|r| {
        !r.is_empty()
            && (status::read_state(r, spec).is_some() || tmux::has_session(&tmux::session_name(r, spec)))
    });
    let (repo, task) = match peer {
        Some(r) => (r, spec.to_string()),
        None => {
            let l = locate(spec)?;
            (l.repo, l.task)
        }
    };
    let task: &str = &task;
    let session = tmux::session_name(&repo, task);
    if !tmux::has_session(&session) {
        bail!("'{task}' isn't running (resume it first)");
    }
    let pane = tmux::capture(&session).unwrap_or_default();
    if tmux::looks_interactive_dialog(&pane) {
        bail!("'{task}' is at a prompt/dialog — refusing to send (it could answer it). Try again once it's ready.");
    }
    if !tmux::pane_is_idle(&session) {
        bail!("'{task}' is busy — try again when it's idle");
    }
    let from = std::env::var("WTA_TASK").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "you".into());
    let framed = format!("[wta:{from}] {}", msg.replace('\n', " "));
    let submitted = tmux::send_text(&session, &framed)?;
    // Stamp the delivery so `wta wait --until idle` stays turn-bound: it must wait for
    // the NEW turn to finish, not return on this agent's stale prior-turn idle.
    status::mark_prompt_sent(&repo, task);
    if json {
        let out = serde_json::json!({ "task": task, "submitted": submitted });
        println!("{}", serde_json::to_string(&out)?);
    } else {
        println!("→ {task}: {}", msg.chars().take(70).collect::<String>());
    }
    // Fail loud: the text reached the pane but the agent never accepted the turn (it may
    // be sitting at a multiline prompt) — a scripted `wta send && next` must not proceed.
    if !submitted {
        bail!("'{task}': message typed but the agent didn't accept the turn — check `wta dash`");
    }
    Ok(())
}

/// Migrate one agent's context into a NEW agent: branch the new agent off `from`'s
/// branch (so its committed work is carried over) and seed the new agent's
/// `CLAUDE.local.md` with a factual handoff note (what `from` changed, its commits,
/// and any uncommitted work that did NOT come along), plus the caller's prompt.
pub fn handoff(spec: &str, new: &str, agent_args: &[String]) -> Result<()> {
    validate_task(new)?;
    let Located { root, task: from, .. } = locate_or_branch(spec)?;
    let from: &str = &from;
    // The new agent is created from the cwd's repo — use the one `from` lives in.
    enter_repo(&root)?;
    let from_branch = agent_branch(&root, from);
    if run_git(&["show-ref", "--verify", "--quiet", &format!("refs/heads/{from_branch}")], Some(&root)).is_err() {
        bail!("no agent '{from}' here to hand off from (branch '{from_branch}' not found)");
    }
    let prompt = agent_args.join(" ");
    let note = handoff_note(&root, from, &from_branch, prompt.trim());
    // Pass the prompt as the new agent's initial instruction too, so it starts working.
    new_impl(new, agent_args, Some(&from_branch), Some(&note), None)?;
    let _ = status::update(&repo_id_of(&root), new, |s| s.parent = Some(from.to_string()));
    // Carry the checkable spec forward — the durable context (goal + acceptance criteria
    // + plan) that a freeform note can't hold. Git-excluded in the new worktree too.
    let (from_wt, new_wt) = (worktrees_dir(&root).join(from), worktrees_dir(&root).join(new));
    if from_wt.join(TASK_FILE).exists() && !new_wt.join(TASK_FILE).exists() {
        if let Some(parent) = new_wt.join(TASK_FILE).parent() {
            std::fs::create_dir_all(parent).ok();
        }
        if std::fs::copy(from_wt.join(TASK_FILE), new_wt.join(TASK_FILE)).is_ok() {
            exclude_in_worktree(&new_wt, &[TASK_FILE.to_string()]);
        }
    }
    println!("handed off '{from}' → '{new}' (branched from {from_branch}; context in CLAUDE.local.md)");
    if let Some(hint) = instructions_hint() {
        eprintln!("{hint}");
    }
    Ok(())
}

/// The handoff note seeded into the new agent's CLAUDE.local.md.
fn handoff_note(root: &Path, from: &str, from_branch: &str, prompt: &str) -> String {
    let base = base_branch(root);
    let stat = run_git(&["diff", "--stat", &format!("{base}...{from_branch}")], Some(root)).unwrap_or_default();
    let commits = run_git(
        &["log", "--oneline", "--no-decorate", "-n", "20", &format!("{base}..{from_branch}")],
        Some(root),
    )
    .unwrap_or_default();
    let from_wt = worktrees_dir(root).join(from);
    let dirty = run_git(&["status", "--porcelain"], Some(&from_wt)).unwrap_or_default();
    let dirty_lines: Vec<&str> = dirty.lines().filter(|l| !l.trim().is_empty()).collect();

    let mut s = format!(
        "\n# Handoff from agent `{from}`\n\nYou are continuing the work of agent `{from}` (branch `{from_branch}`). \
Your worktree is branched from its latest commit, so its **committed** changes are already here.\n\n"
    );
    if !stat.trim().is_empty() {
        s.push_str(&format!("## Files it changed (vs `{base}`)\n```\n{}\n```\n\n", stat.trim()));
    }
    if !commits.trim().is_empty() {
        s.push_str(&format!("## Its commits\n```\n{}\n```\n\n", commits.trim()));
    }
    if !dirty_lines.is_empty() {
        s.push_str(&format!(
            "## ⚠ Uncommitted work in `{from}` was NOT carried over\n`{from}` has {} uncommitted path(s) below. \
Only its committed work is in your worktree. If you need those changes, commit them in `{from}` first, then re-run the handoff.\n```\n{}\n```\n\n",
            dirty_lines.len(),
            dirty_lines.join("\n"),
        ));
    }
    s.push_str("## Your task\n");
    s.push_str(if prompt.is_empty() { "Continue where the previous agent left off." } else { prompt });
    s.push('\n');
    s
}

/// Single-quote a string for safe embedding in a bash `-c` script.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The bash script that runs a repo's full verify suite (from the worktree cwd):
/// `.wta/verify.sh` (if present) then every `.wta/checks/*.sh` added by `wta lock`,
/// under `set -e` so the first failure fails the suite. Paths reference the MAIN repo
/// `root` (the locked checks live with the repo, but run against each agent's
/// worktree). `None` if there's nothing to run.
pub fn verify_suite_script(root: &Path) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    let verify = root.join(".wta/verify.sh");
    if verify.exists() {
        lines.push(format!("bash {}", sh_quote(&verify.to_string_lossy())));
    }
    let checks_dir = root.join(".wta/checks");
    if checks_dir.exists() {
        match std::fs::read_dir(&checks_dir) {
            Ok(rd) => {
                // Only regular files ending in `.sh`. `is_file()` follows symlinks (so a
                // symlink to a real script still runs) but excludes directories and
                // dangling symlinks named `*.sh` that would otherwise abort the whole
                // suite under `set -e`.
                let mut checks: Vec<PathBuf> = rd
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_file() && p.extension().and_then(|x| x.to_str()) == Some("sh"))
                    .collect();
                checks.sort();
                for c in checks {
                    lines.push(format!("bash {}", sh_quote(&c.to_string_lossy())));
                }
            }
            // The dir exists but can't be read — FAIL CLOSED. A locked regression check
            // silently vanishing is the one thing a merge gate must never allow.
            Err(_) => lines.push("echo 'wta: .wta/checks/ is unreadable — failing the gate' >&2; exit 1".to_string()),
        }
    }
    if lines.is_empty() {
        return None;
    }
    // `pipefail` so a failure anywhere in a pipeline (`cargo test | tee`) still fails.
    let mut sh = String::from("set -eo pipefail\n");
    for l in lines {
        sh.push_str(&l);
        sh.push('\n');
    }
    Some(sh)
}

/// True if a repo has anything for the verify gate to run (a `verify.sh` or ≥1 locked
/// check) — a cheap check for the dashboard's per-agent auto-run. Kept in sync with
/// `verify_suite_script` (an empty `.wta/checks/` dir is NOT a suite).
pub fn has_verify_suite(root: &Path) -> bool {
    if root.join(".wta/verify.sh").exists() {
        return true;
    }
    std::fs::read_dir(root.join(".wta/checks"))
        .map(|rd| {
            rd.flatten().any(|e| {
                let p = e.path();
                p.is_file() && p.extension().and_then(|x| x.to_str()) == Some("sh")
            })
        })
        .unwrap_or(false)
}

/// Valid name for a locked check / used by lock+unlock (also blocks path traversal).
fn valid_check_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Lock a command into a permanent regression check (`.wta/checks/<name>.sh`) that
/// every future agent's verify suite must pass — so a bug you just found can't
/// silently come back. `from`/`note` are recorded in the check's header.
pub fn lock(name: &str, from: Option<&str>, note: Option<&str>, command_args: &[String]) -> Result<()> {
    if !valid_check_name(name) {
        bail!("check name must be letters/digits/-/_ (≤64 chars)");
    }
    let command = command_args.join(" ");
    if command.trim().is_empty() {
        bail!("give the command that must pass after `--`, e.g. `wta lock no-empty-pw -- cargo test rejects_empty`");
    }
    // Act on the MAIN repo's .wta/checks (where the gate reads), even if run from an
    // agent worktree.
    let dir = main_root()?.join(".wta/checks");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{name}.sh"));
    // Strip newlines so a --from/--note can't break out of the `#` comment line and
    // inject shell into a check that runs, unattended, in every agent's worktree.
    let clean = |s: &str| s.replace(['\n', '\r'], " ");
    let mut body = format!("#!/usr/bin/env bash\n# wta locked check '{name}'");
    if let Some(f) = from {
        body.push_str(&format!(" — from agent {}", clean(f)));
    }
    if let Some(n) = note {
        body.push_str(&format!(" — {}", clean(n)));
    }
    body.push_str(&format!(
        "\n# Every agent in this repo must pass this. `wta unlock {name}` to remove it.\nset -eo pipefail\n{}\n",
        command.trim()
    ));
    let existed = path.exists();
    std::fs::write(&path, body)?;
    println!("{} locked check '{name}' → {}", if existed { "updated" } else { "added" }, path.display());
    println!("it now runs as part of every agent's verify gate (`wta loop`, `v` in the dashboard)");
    Ok(())
}

/// Remove a locked check.
pub fn unlock(name: &str) -> Result<()> {
    if !valid_check_name(name) {
        bail!("invalid check name (letters/digits/-/_ only)");
    }
    let path = main_root()?.join(".wta/checks").join(format!("{name}.sh"));
    if !path.exists() {
        bail!("no locked check '{name}'");
    }
    std::fs::remove_file(&path)?;
    println!("removed locked check '{name}'");
    Ok(())
}

/// List locked checks in the current repo.
pub fn list_locks() -> Result<()> {
    let dir = main_root()?.join(".wta/checks");
    let mut names: Vec<String> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_file() && p.extension().and_then(|x| x.to_str()) == Some("sh") {
                if let Some(stem) = p.file_stem() {
                    names.push(stem.to_string_lossy().into_owned());
                }
            }
        }
    }
    if names.is_empty() {
        println!("no locked checks — `wta lock <name> -- <command>` to add one");
        return Ok(());
    }
    names.sort();
    println!("locked checks (every agent must pass these):");
    for n in names {
        println!("  {n}");
    }
    Ok(())
}

/// `wta cost [<task>]` — token usage + estimated $ per agent, from Claude's
/// transcripts. Tokens are exact; the dollar figure is a list-price estimate.
pub fn show_cost(task: Option<&str>, chart: bool, json: bool, usd: bool, cumulative: bool) -> Result<()> {
    let all = list_managed()?;
    let agents: Vec<Worktree> = match task {
        Some(t) => all.into_iter().filter(|a| a.task == t).collect(),
        None => all,
    };
    if agents.is_empty() {
        match task {
            Some(t) => bail!("no agent '{t}' in this repo"),
            None => {
                println!("no agents in this repo");
                return Ok(());
            }
        }
    }

    if json {
        // Per-agent per-message time series, for external analysis / charting / diffing.
        let mut map = serde_json::Map::new();
        for a in &agents {
            map.insert(a.task.clone(), serde_json::to_value(crate::cost::timeline(&a.path))?);
        }
        println!("{}", serde_json::to_string_pretty(&serde_json::Value::Object(map))?);
        return Ok(());
    }

    if chart {
        let short_model = |m: &str| m.strip_prefix("claude-").unwrap_or(m).to_string();
        let short_ts = |t: &str| t.chars().take(16).collect::<String>().replace('T', " ");
        let model_line = |tl: &[crate::cost::Sample]| {
            crate::cost::model_runs(tl)
                .iter()
                .map(|(m, _, n)| format!("{} ×{n}", short_model(m)))
                .collect::<Vec<_>>()
                .join(" → ")
        };

        // Y-axis label formatter: dollars (adaptive precision) or human tokens.
        let fmt_y = |v: f64| {
            if usd {
                if v >= 100.0 {
                    format!("${v:.0}")
                } else if v >= 1.0 {
                    format!("${v:.1}")
                } else {
                    format!("${v:.2}")
                }
            } else {
                crate::cost::human_tokens(v as u64)
            }
        };

        // A single agent gets a tall chart you can actually read.
        if agents.len() == 1 {
            let a = &agents[0];
            let tl = crate::cost::timeline(&a.path);
            if tl.is_empty() {
                println!("▸ {} — no claude usage recorded", a.task);
                return Ok(());
            }
            let last = tl.last().unwrap();
            let (w, h) = (56usize, 12usize);
            // Y = $ or tokens; cumulative running-total level, or per-bucket rate.
            let values: Vec<f64> = tl
                .iter()
                .map(|s| match (usd, cumulative) {
                    (true, true) => s.cum_usd,
                    (true, false) => s.delta_usd,
                    (false, true) => s.cum_tokens as f64,
                    (false, false) => s.delta_tokens as f64,
                })
                .collect();
            let (rows, max) = crate::cost::barchart(&values, w, h, cumulative);
            let cols = rows.first().map(|r| r.chars().count()).unwrap_or(0);
            let unit = if usd { "$" } else { "tokens" };
            let shape = if cumulative { "cumulative" } else { "per time-bucket" };
            println!("{} — {unit} {shape} (oldest → newest)\n", a.task);
            for (i, row) in rows.iter().enumerate() {
                let ylab = if i == 0 {
                    fmt_y(max)
                } else if i + 1 == rows.len() {
                    if usd { "$0".to_string() } else { "0".to_string() }
                } else {
                    String::new()
                };
                println!("{ylab:>8} │{row}");
            }
            println!("{:>8} └{}", "", "─".repeat(cols));
            println!(
                "{:>8}  {} → {}",
                "",
                short_ts(&tl.first().unwrap().ts),
                short_ts(&last.ts)
            );
            println!(
                "\ntotal ~${:.2} · {} tok · {} msgs · model {}",
                last.cum_usd,
                crate::cost::human_tokens(last.cum_tokens),
                tl.len(),
                model_line(&tl)
            );
            println!("(~$ estimated; from Claude transcripts — no tracking overhead.)");
            return Ok(());
        }

        for a in &agents {
            let tl = crate::cost::timeline(&a.path);
            if tl.is_empty() {
                println!("▸ {:<24} (no claude usage recorded)", a.task);
                continue;
            }
            let last = tl.last().unwrap();
            let deltas: Vec<f64> = tl
                .iter()
                .map(|s| if usd { s.delta_usd } else { s.delta_tokens as f64 })
                .collect();
            let models = crate::cost::model_runs(&tl)
                .iter()
                .map(|(m, _, n)| format!("{} ×{n}", short_model(m)))
                .collect::<Vec<_>>()
                .join(" → ");
            println!(
                "▸ {}   ~${:.2} · {} tok · {} msgs",
                a.task,
                last.cum_usd,
                crate::cost::human_tokens(last.cum_tokens),
                tl.len()
            );
            println!("   burn  {}", crate::cost::sparkline(&deltas, 44));
            println!("   span  {} → {}", short_ts(&tl.first().unwrap().ts), short_ts(&last.ts));
            println!("   model {models}");
        }
        let unit = if usd { "spend" } else { "tokens" };
        println!("\n(burn = {unit} per time-bucket, oldest→newest; ~$ estimated. From Claude transcripts — no tracking overhead.)");
        return Ok(());
    }

    let mut total = crate::cost::Usage::default();
    println!("{:<26} {:>9}  {:>9}  in/out/cache-write · cache-reads", "AGENT", "~USD", "TOKENS");
    for a in &agents {
        let (u, _model) = crate::cost::for_worktree(&a.path);
        total.add(&u);
        let detail = if u.is_zero() {
            "—".to_string()
        } else {
            let mut d = format!(
                "{}/{}/{}",
                crate::cost::human_tokens(u.input),
                crate::cost::human_tokens(u.output),
                crate::cost::human_tokens(u.cache_write)
            );
            if u.cache_read > 0 {
                d.push_str(&format!(" · {} rd", crate::cost::human_tokens(u.cache_read)));
            }
            d
        };
        println!(
            "{:<26} {:>9}  {:>9}  {detail}",
            a.task,
            format!("${:.2}", u.est_usd),
            crate::cost::human_tokens(u.tokens())
        );
    }
    if agents.len() > 1 {
        println!(
            "{:<26} {:>9}  {:>9}",
            "TOTAL",
            format!("${:.2}", total.est_usd),
            crate::cost::human_tokens(total.tokens())
        );
    }
    println!("(TOKENS = in+out real content; cache-write/read are the caching machinery, shown separately (not summed in). $ = list-price API estimate — NOT your actual cost on a Max/Pro subscription.)");
    Ok(())
}

// ---- `.wta/task.md` — a durable, checkable per-agent spec (context that survives) ----

/// Parsed state of a worktree's `.wta/task.md`: how many acceptance criteria are
/// checked, which remain, and whether a Final Summary was written. This is the
/// machine-readable half of "done" — verify.sh proves the build/tests; the checked
/// acceptance criteria prove the agent met the *intent* it was given.
pub struct TaskSpec {
    pub total_ac: u32,
    pub checked_ac: u32,
    pub unchecked: Vec<String>,
    pub has_final_summary: bool,
}

/// Relative path of the per-agent spec inside a worktree.
const TASK_FILE: &str = ".wta/task.md";

/// Parse a `.wta/task.md` body. Acceptance criteria are Markdown task-list items
/// (`- [ ]` / `- [x]`) under an `## Acceptance Criteria` heading; the Final Summary is
/// any non-empty prose under `## Final Summary`. Returns None only if the text has no
/// acceptance-criteria section at all (so a spec-less agent is never gated).
fn parse_task_spec(text: &str) -> Option<TaskSpec> {
    #[derive(PartialEq)]
    enum Sec {
        Ac,
        Final,
        Other,
    }
    let mut sec = Sec::Other;
    let mut saw_ac_heading = false;
    let (mut total, mut checked) = (0u32, 0u32);
    let mut unchecked = Vec::new();
    let mut has_final_summary = false;
    for raw in text.lines() {
        let line = raw.trim();
        if let Some(h) = line.strip_prefix("##") {
            let h = h.trim().to_ascii_lowercase();
            sec = if h.starts_with("acceptance criteria") {
                saw_ac_heading = true;
                Sec::Ac
            } else if h.starts_with("final summary") {
                Sec::Final
            } else {
                Sec::Other
            };
            continue;
        }
        match sec {
            Sec::Ac => {
                let l = line.to_ascii_lowercase();
                if l.starts_with("- [x]") || l.starts_with("* [x]") {
                    total += 1;
                    checked += 1;
                } else if l.starts_with("- [ ]") || l.starts_with("* [ ]") {
                    total += 1;
                    let t = line.trim_start_matches(['-', '*', ' ', '[', ']']).trim();
                    unchecked.push(t.to_string());
                }
            }
            Sec::Final => {
                // any real prose (not an empty line or an HTML/template comment) counts
                if !line.is_empty() && !line.starts_with("<!--") {
                    has_final_summary = true;
                }
            }
            Sec::Other => {}
        }
    }
    if !saw_ac_heading {
        return None;
    }
    Some(TaskSpec {
        total_ac: total,
        checked_ac: checked,
        unchecked,
        has_final_summary,
    })
}

/// Read + parse a worktree's `.wta/task.md`, if present.
pub fn read_task_spec(wt: &Path) -> Option<TaskSpec> {
    parse_task_spec(&std::fs::read_to_string(wt.join(TASK_FILE)).ok()?)
}

const TASK_TEMPLATE: &str = "# <task title>\n\n## Acceptance Criteria\n- [ ] #1 <a testable outcome — what \"done\" means>\n\n## Plan\n- <step>\n\n## Notes\n<!-- append decisions / blockers as you go -->\n\n## Final Summary\n<!-- fill at the end: what changed, why, how it was verified -->\n";

/// Scaffold `.wta/task.md` in a worktree (idempotent) and keep it OUT of commits/PRs
/// (git-excluded, like the injected context files). Returns true if newly written.
fn scaffold_task(wt: &Path) -> bool {
    let path = wt.join(TASK_FILE);
    if path.exists() {
        return false;
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    if std::fs::write(&path, TASK_TEMPLATE).is_ok() {
        exclude_in_worktree(wt, &[TASK_FILE.to_string()]);
        true
    } else {
        false
    }
}

/// `wta task [<task>] [--new] [--json]` — show (or scaffold) an agent's checkable spec.
/// With no task name it uses the current worktree, so an agent can run it on itself.
pub fn task_cmd(task: Option<&str>, new: bool, json: bool) -> Result<()> {
    let wt = match task {
        Some(t) => worktrees_dir(&repo_root()?).join(t),
        None => std::env::current_dir()?,
    };
    if !wt.exists() {
        bail!("no worktree at {}", wt.display());
    }
    if new && scaffold_task(&wt) {
        println!("scaffolded {}", wt.join(TASK_FILE).display());
    }
    match read_task_spec(&wt) {
        None => {
            if json {
                println!("null");
            } else {
                println!(
                    "no {TASK_FILE} — create one with `wta task {} --new`",
                    task.unwrap_or("<task>")
                );
            }
        }
        Some(s) => {
            if json {
                let out = serde_json::json!({
                    "total_ac": s.total_ac,
                    "checked_ac": s.checked_ac,
                    "has_final_summary": s.has_final_summary,
                    "unchecked": s.unchecked,
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!("acceptance criteria: {}/{} checked", s.checked_ac, s.total_ac);
                for u in &s.unchecked {
                    println!("  ☐ {u}");
                }
                let fs = if s.has_final_summary { "written" } else { "empty" };
                println!("final summary: {fs}");
            }
        }
    }
    Ok(())
}

/// Re-prompt an agent with the output of `.wta/verify.sh` until it passes (exit 0)
/// **and** every `.wta/task.md` acceptance criterion is checked — or a **termination
/// guard** trips. An automated maker/checker fix loop safe to leave running. Three
/// guards stop a loop that would otherwise bill forever: `max` attempts, a wall-clock
/// `timeout_secs` budget (0 = off), and a no-progress detector (`no_progress` = stop if
/// the agent leaves its diff unchanged that many attempts running; 0 = off).
pub fn loop_verify(spec: &str, max: u32, no_progress: u32, timeout_secs: u64, agent_args: &[String]) -> Result<()> {
    if max == 0 {
        bail!("--max must be at least 1 (it's the attempt cap, not 'unlimited')");
    }
    let Located { repo, root, task, .. } = locate(spec)?;
    let task: &str = &task;
    let suite = match verify_suite_script(&root) {
        Some(s) => s,
        None => bail!("nothing to verify — add `.wta/verify.sh` (run `wta init`) or lock a check with `wta lock`"),
    };
    let session = tmux::session_name(&repo, task);
    if !tmux::has_session(&session) {
        bail!("'{task}' isn't running — resume it first (`wta resume {task}`)");
    }
    let wt = worktrees_dir(&root).join(task);
    if !wt.exists() {
        bail!("no worktree for '{task}' at {}", wt.display());
    }

    let start = std::time::Instant::now();
    let budget = (timeout_secs > 0).then(|| std::time::Duration::from_secs(timeout_secs));
    let remaining = |now: &std::time::Instant| budget.map(|b| b.saturating_sub(now.elapsed()));
    let over_budget = |now: &std::time::Instant| budget.map(|b| now.elapsed() >= b).unwrap_or(false);

    // Optional kickoff prompt before the first verify.
    let prompt = agent_args.join(" ");
    if !prompt.trim().is_empty() {
        println!("→ {task}: {}", prompt.chars().take(70).collect::<String>());
        drive(&session, &prompt)?;
        if over_budget(&start) {
            bail!("hit the {timeout_secs}s wall-clock budget during kickoff — verify not reached");
        }
    }

    // no-progress guard baseline: the agent's diff before the loop starts.
    let mut last_diff = worktree_diff_hash(&wt);
    let mut stalled = 0u32;

    for attempt in 1..=max {
        // Budget guard, before spending another expensive attempt.
        if over_budget(&start) {
            bail!("stopping: hit the {timeout_secs}s wall-clock budget after {} attempt(s); verify still failing", attempt - 1);
        }
        println!("[{attempt}/{max}] running the verify suite …");
        // Cap verify at the remaining budget so a hung check can't wedge the loop past
        // --timeout (unbounded only when no budget is set, to respect long suites).
        let (code, out) = run_verify_sh(&wt, &suite, remaining(&start));

        // What to re-prompt the agent with this round — None means we're done.
        let msg = if code != 0 {
            let tail = tail_lines(&out, 40);
            println!("✗ verify failed (exit {code}) — asking '{task}' to fix");
            Some(format!(
                "the verify suite failed (exit {code}) — that's `.wta/verify.sh` and/or a locked check in `.wta/checks/`. Fix the underlying cause and finish. Last output: {}",
                tail.replace('\n', " ⏎ "),
            ))
        } else {
            // verify is green — but if a `.wta/task.md` lists acceptance criteria, the
            // agent isn't done until it has met and CHECKED every one (intent, not just
            // build). No spec, or all AC checked, means done.
            match read_task_spec(&wt) {
                Some(s) if s.total_ac > 0 && s.checked_ac < s.total_ac => {
                    println!(
                        "✓ verify passed, but {}/{} acceptance criteria unchecked — asking '{task}' to finish",
                        s.total_ac - s.checked_ac,
                        s.total_ac
                    );
                    Some(format!(
                        "verify.sh passes, but these acceptance criteria in `.wta/task.md` are still unchecked — complete each, confirm it holds, then check it off (`- [x]`): {}",
                        s.unchecked.join("; "),
                    ))
                }
                _ => None,
            }
        };
        let msg = match msg {
            None => {
                println!(
                    "✓ verify passed + acceptance criteria met on attempt {attempt} — {}",
                    crate::cost::short(&crate::cost::for_worktree(&wt).0)
                );
                return Ok(());
            }
            Some(m) => m,
        };
        drive(&session, &msg)?;
        // Budget guard again — the drive above can take a while, so re-check before looping.
        if over_budget(&start) {
            bail!("stopping: hit the {timeout_secs}s wall-clock budget after {attempt} attempt(s); verify still failing");
        }

        // No-progress guard: a stuck agent that stops changing anything would
        // otherwise loop to `max`, billing every round for no reason. (Note: this
        // compares the whole worktree diff, so a verify.sh that writes
        // *non-deterministic* tracked files into the worktree each run can defeat it —
        // keep verify side-effect-free, or gitignore what it generates.)
        if no_progress > 0 {
            let now = worktree_diff_hash(&wt);
            if now == last_diff {
                stalled += 1;
                if stalled >= no_progress {
                    bail!("stopping: '{task}' left its diff unchanged for {stalled} attempt(s) — it looks stuck; verify still failing");
                }
            } else {
                stalled = 0;
                last_diff = now;
            }
        }
    }
    bail!("stopping: still failing after the {max}-attempt cap ({}) — inspect '{task}' in `wta dash`", crate::cost::short(&crate::cost::for_worktree(&wt).0));
}

/// Hash the agent's current changes (tracked diff vs HEAD + the untracked/staged
/// file list) so the loop can tell whether an attempt actually changed anything.
pub fn worktree_diff_hash(wt: &Path) -> u64 {
    let diff = run_git(&["diff", "HEAD"], Some(wt)).unwrap_or_default();
    let status = run_git(&["status", "--porcelain"], Some(wt)).unwrap_or_default();
    let mut h = DefaultHasher::new();
    diff.hash(&mut h);
    status.hash(&mut h);
    h.finish()
}

/// Send a message to an agent and block until it has (very likely) finished
/// responding — used by the verify loop. Waits for idle before AND after sending.
fn drive(session: &str, message: &str) -> Result<()> {
    let ready = std::time::Duration::from_secs(20 * 60);
    let done = std::time::Duration::from_secs(30 * 60);
    wait_idle(session, ready)?;
    let pane = tmux::capture(session).unwrap_or_default();
    if tmux::looks_interactive_dialog(&pane) {
        bail!("'{session}' is at a prompt/dialog — refusing to drive it");
    }
    let framed = format!("[wta:loop] {}", message.replace('\n', " "));
    tmux::send_text(session, &framed)?;
    // Give it a beat to echo the prompt and start working, so the idle-wait below
    // doesn't immediately return on the pre-work stable screen.
    std::thread::sleep(std::time::Duration::from_secs(3));
    wait_idle(session, done)?;
    Ok(())
}

/// Block until the agent's pane has been unchanged for a few consecutive samples
/// (a good-enough "it stopped working" signal), or `timeout` elapses.
fn wait_idle(session: &str, timeout: std::time::Duration) -> Result<()> {
    let start = std::time::Instant::now();
    let mut last = String::new();
    let mut stable = 0;
    loop {
        if start.elapsed() > timeout {
            bail!("timed out waiting for '{session}' to go idle");
        }
        let now = tmux::capture(session).unwrap_or_default();
        if !now.is_empty() && now == last {
            stable += 1;
            if stable >= 3 {
                return Ok(());
            }
        } else {
            stable = 0;
            last = now;
        }
        std::thread::sleep(std::time::Duration::from_millis(800));
    }
}

/// Run a bash `script` (the verify suite) in the agent's worktree; returns (exit
/// code, combined output). With `deadline = Some(d)`, the process is killed if it runs
/// longer than `d` (so a hung check can't wedge the loop past `--timeout`) and its
/// output is captured via a temp file to avoid pipe-buffer deadlock. `None` runs to
/// completion.
pub fn run_verify_sh(wt: &Path, script: &str, deadline: Option<std::time::Duration>) -> (i32, String) {
    let d = match deadline {
        None => {
            return match Command::new("bash").arg("-c").arg(script).current_dir(wt).output() {
                Ok(o) => {
                    let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
                    s.push_str(&String::from_utf8_lossy(&o.stderr));
                    (o.status.code().unwrap_or(-1), s)
                }
                Err(e) => (-1, format!("could not run verify suite: {e}")),
            };
        }
        Some(d) => d,
    };
    let log = std::env::temp_dir().join(format!("wta-verify-{}.log", std::process::id()));
    let file = match std::fs::File::create(&log) {
        Ok(f) => f,
        Err(e) => return (-1, format!("could not open verify log: {e}")),
    };
    let err = match file.try_clone() {
        Ok(f) => f,
        Err(e) => return (-1, format!("could not open verify log: {e}")),
    };
    let mut child = match Command::new("bash")
        .arg("-c")
        .arg(script)
        .current_dir(wt)
        .stdout(std::process::Stdio::from(file))
        .stderr(std::process::Stdio::from(err))
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return (-1, format!("could not run verify.sh: {e}")),
    };
    let start = std::time::Instant::now();
    let mut timed_out = false;
    let code = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.code().unwrap_or(-1),
            Ok(None) => {
                if start.elapsed() >= d {
                    let _ = child.kill();
                    let _ = child.wait();
                    timed_out = true;
                    break -1;
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            Err(_) => break -1,
        }
    };
    let mut s = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_file(&log);
    if timed_out {
        s.push_str("\n[wta: verify.sh killed — exceeded the loop's remaining wall-clock budget]");
    }
    (code, s)
}

fn tail_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// Branches currently checked out in wta's own agent worktrees (under `.agents/`), so
/// the branch picker can exclude them — `agent/*` is no longer a reliable marker now
/// that branches default to the bare task name.
fn managed_branches(root: &Path) -> std::collections::HashSet<String> {
    let subdir = worktrees_dir(root);
    let mut set = std::collections::HashSet::new();
    if let Ok(out) = run_git(&["worktree", "list", "--porcelain"], Some(root)) {
        let mut under = false;
        for line in out.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                under = Path::new(p).starts_with(&subdir);
            } else if let Some(b) = line.strip_prefix("branch refs/heads/") {
                if under {
                    set.insert(b.to_string());
                }
            }
        }
    }
    set
}

/// Local branches a new agent could be based on (excludes wta's own agent branches).
pub fn list_branches() -> Result<Vec<String>> {
    let root = repo_root()?;
    let managed = managed_branches(&root);
    let out = run_git(&["branch", "--format=%(refname:short)"], Some(&root))?;
    Ok(out
        .lines()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && !managed.contains(s))
        .collect())
}

/// Re-spawn an agent's session in its EXISTING worktree (its session was stopped
/// or died). Reuses the branch + all uncommitted work.
/// Re-spawn an agent's tmux session in its existing worktree under an EXPLICIT repo id
/// — no dependence on the current directory, so the session name + WTA_REPO + state
/// exactly match what the dashboard row already tracks (fixes resume across repos and
/// for duplicate task names).
///
/// `fresh` drops the continue flag: a brand-new conversation in the existing worktree
/// (branch + uncommitted work kept) — the dashboard's "start fresh" choice and
/// `wta resume --fresh`.
///
/// The agent is relaunched with the command it was spawned with (saved in its state),
/// so a `--role` codex / `--model opus` / `--safe` agent comes back the same.
pub fn resume_session(repo: &str, task: &str, wt: &Path, fresh: bool) -> Result<()> {
    let st = status::read_state(repo, task);
    let launch = Launch::for_agent(st.as_ref());
    let tail = if fresh { Vec::new() } else { resume_tail(st.as_ref(), &launch).unwrap_or_default() };
    resume_session_with(repo, task, wt, st, &launch, &tail)
}

fn resume_tail(st: Option<&status::AgentState>, launch: &Launch) -> Option<Vec<String>> {
    let saved = st.is_some_and(|s| s.agent_cmd.as_ref().is_some_and(|c| !c.is_empty()));
    resume_tail_for(&launch.cmd, saved, std::env::var("WTA_AGENT_RESUME_ARGS").ok().as_deref())
}

/// The resume flag for `cmd`. `saved` = the command came from the agent's state.
/// An old state (no saved command) keeps the old default: `--continue` for any
/// engine. A command that runs Claude through a wrapper (`npx
/// @anthropic-ai/claude-code`, `env X=1 claude`) also gets `--continue`.
fn resume_tail_for(cmd: &[String], saved: bool, override_args: Option<&str>) -> Option<Vec<String>> {
    let wraps_claude = cmd.iter().any(|t| crate::roles::is_claude(t) || t.ends_with("claude-code"));
    if override_args.is_none() && (!saved || wraps_claude) {
        return Some(vec!["--continue".into()]);
    }
    resume_args_for(cmd.first().map(String::as_str).unwrap_or(""), override_args)
}

/// A note when resuming `task` can't continue its conversation (an engine with no
/// known resume flag), so the caller can say it started fresh. `None` otherwise.
pub fn resume_note(repo: &str, task: &str, fresh: bool) -> Option<String> {
    if fresh {
        return None;
    }
    let st = status::read_state(repo, task);
    let launch = Launch::for_agent(st.as_ref());
    if resume_tail(st.as_ref(), &launch).is_some() {
        return None;
    }
    Some(format!(
        "'{task}': no known resume flag for '{}' — started a fresh conversation (set WTA_AGENT_RESUME_ARGS to override)",
        launch.prog()
    ))
}

/// CLI resume: resume, then print the fresh-start note (if any) once it worked.
/// Returns whether the conversation was continued (false = it started fresh).
fn resume_cli(repo: &str, task: &str, wt: &Path, fresh: bool) -> Result<bool> {
    let note = resume_note(repo, task, fresh);
    resume_session(repo, task, wt, fresh)?;
    let continued = !fresh && note.is_none();
    if let Some(n) = note {
        eprintln!("{n}");
    }
    Ok(continued)
}

/// A resumed session that died right after launch. Carries the pane's last output so
/// the CLI/dashboard can say WHY (typically Claude's "No conversation found to
/// continue") and offer a way out, instead of a row that just flips back to ✗.
#[derive(Debug)]
pub struct ResumeDied {
    pub task: String,
    pub output: String,
}

impl std::fmt::Display for ResumeDied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let why = if self.output.trim().is_empty() {
            "(no output)".to_string()
        } else {
            self.output.clone()
        };
        write!(
            f,
            "'{t}' exited right after launch:\n  {why}\n\
             start a fresh conversation in the same worktree: `wta resume {t} --fresh`\n\
             or recreate it from scratch: `wta rm {t} && wta new {t}`",
            t = self.task,
            why = why.replace('\n', "\n  "),
        )
    }
}
impl std::error::Error for ResumeDied {}

/// How long we watch a resumed session for an immediate death before calling it
/// running. `claude --continue` fails within ~1s; this only delays the SUCCESS path.
const RESUME_GRACE: std::time::Duration = std::time::Duration::from_millis(2000);

fn resume_session_with(
    repo: &str,
    task: &str,
    wt: &Path,
    st: Option<status::AgentState>,
    launch: &Launch,
    tail: &[String],
) -> Result<()> {
    let idx = st.as_ref().map(|s| s.index).unwrap_or_else(|| assign_slot(repo));
    let wants_continue = tail.iter().any(|a| a == "--continue" || a == "-c");
    // the transcript checks below are Claude-only (other engines keep history elsewhere)
    let is_claude = launch.is_claude();
    // Where does the conversation actually live? `claude --continue` keys on the cwd it
    // runs in. Prefer a dir that HAS a transcript: the passed worktree, else the agent's
    // recorded cwd. An adopted / main-checkout agent runs outside `.agents/`, and a
    // dashboard row can carry the worktree path while the conversation was recorded under
    // the repo root — resuming in the worktree would falsely report "no conversation".
    let wt: PathBuf = if !wants_continue || !is_claude {
        wt.to_path_buf()
    } else if crate::cost::has_transcript(wt) {
        wt.to_path_buf()
    } else if let Some(cwd) = st.as_ref().map(|s| PathBuf::from(&s.cwd)).filter(|c| {
        !c.as_os_str().is_empty() && c.as_path() != wt && crate::cost::has_transcript(c)
    }) {
        cwd
    } else {
        wt.to_path_buf()
    };
    if !wt.exists() {
        bail!("no worktree at {} to resume", wt.display());
    }
    // Cheap, deterministic pre-check: `claude --continue` looks for a transcript under
    // ~/.claude/projects/<encoded cwd>; with none it prints "No conversation found to
    // continue" and exits 1. Don't even spawn — report it as the same typed failure.
    if wants_continue && is_claude && !crate::cost::has_transcript(&wt) {
        return Err(ResumeDied {
            task: task.to_string(),
            output: format!(
                "No conversation found to continue (no Claude transcript for {})",
                wt.display()
            ),
        }
        .into());
    }
    let wt = wt.as_path();
    preseed_claude_trust(wt, is_claude);
    let session = tmux::session_name(repo, task);
    let (prog, extra) = agent_argv(repo, task, idx, launch, tail);
    tmux::new_session(&session, wt, &prog, &extra)?;
    if let Some(root) = main_root_of(wt) {
        tmux::set_label(&session, &repo_name(&root), task);
    }
    // Record BEFORE the grace watch: the agent's hooks may already write a newer state
    // (needs_input) inside the window, and a later "running" would clobber it.
    let _ = status::record(repo, task, "running", &wt.to_string_lossy());
    // Generic backstop for any engine/flag: if the pane dies inside the grace window,
    // surface what it printed rather than letting the row silently flip back to ✗.
    if let Some(out) = tmux::watch_early_exit(&session, RESUME_GRACE) {
        let _ = status::record(repo, task, "exited", &wt.to_string_lossy());
        return Err(ResumeDied { task: task.to_string(), output: out }.into());
    }
    Ok(())
}

/// Resume by name, from any directory (`locate`: the current repo's agent first, else
/// the one repo that has it; `repo/task` names the repo). An ADOPTED agent resumes in
/// its registered dir, a normal one in its `.agents/<task>` worktree.
/// `fresh` drops the continue flag (new conversation, same worktree).
/// Returns whether the conversation was continued (false = it started fresh).
pub fn resume(task: &str, fresh: bool) -> Result<bool> {
    let l = locate(task)?;
    let wt = resume_dir(&l, status::read_state(&l.repo, &l.task).as_ref());
    resume_cli(&l.repo, &l.task, &wt, fresh)
}

/// The dir to resume a located agent in: an adopted agent's registered dir, else its
/// `.agents/<task>` worktree when that exists, else what `locate` found.
fn resume_dir(l: &Located, st: Option<&status::AgentState>) -> PathBuf {
    if let Some(st) = st {
        if st.adopted && !st.cwd.is_empty() {
            return PathBuf::from(&st.cwd);
        }
    }
    let wt = worktrees_dir(&l.root).join(&l.task);
    if wt.exists() {
        wt
    } else {
        l.wt.clone()
    }
}

/// An agent found by name for a CLI command (see `locate`).
pub struct Located {
    pub repo: String,
    pub root: PathBuf,
    pub wt: PathBuf,
    pub task: String,
}

/// The agent `task` in this repo, if it has a state file, a worktree or a live session.
fn located_in(repo: &str, root: &Path, task: &str) -> Option<Located> {
    let mk = |wt: PathBuf| Located { repo: repo.to_string(), root: root.to_path_buf(), wt, task: task.to_string() };
    if let Some(st) = status::read_state(repo, task) {
        let wt = if !st.cwd.is_empty() { PathBuf::from(&st.cwd) } else { worktrees_dir(root).join(task) };
        return Some(mk(wt));
    }
    let wt = worktrees_dir(root).join(task);
    if wt.exists() || tmux::has_session(&tmux::session_name(repo, task)) {
        return Some(mk(wt));
    }
    None
}

/// The bare task name of a `repo/task` spec (the spec itself when it has no repo part).
pub fn task_of(spec: &str) -> &str {
    match spec.split_once('/') {
        Some((r, t)) if !r.is_empty() && !t.is_empty() => t,
        _ => spec,
    }
}

/// Find an agent by name for a CLI command, from any directory: the current repo's
/// agent if it has one, else the ONE repo that has an agent of that name. `repo/task`
/// picks the repo by its dir name (or repo id). Errors when the name is unknown (with
/// a "did you mean" hint) or ambiguous across repos (listing them).
pub fn locate(spec: &str) -> Result<Located> {
    let (want, task) = match spec.split_once('/') {
        Some((r, t)) if !r.is_empty() && !t.is_empty() => (Some(r), t),
        _ => (None, spec),
    };
    let here = repo_root().ok().map(|r| (repo_id_of(&r), r));
    if want.is_none() {
        if let Some(l) = here.as_ref().and_then(|(repo, root)| located_in(repo, root, task)) {
            return Ok(l);
        }
    }
    let mut repos: Vec<(String, PathBuf)> = discover_repos();
    if let Some((id, root)) = &here {
        if !repos.iter().any(|(i, _)| i == id) {
            repos.push((id.clone(), root.clone()));
        }
    }
    let root_of = |id: &str| repos.iter().find(|(i, _)| i == id).map(|(_, r)| r.clone());
    let states = status::read_all_states().unwrap_or_default();
    let mut found: Vec<Located> = Vec::new();
    for st in states.iter().filter(|s| s.task == task) {
        let Some(root) = root_of(&st.repo).or_else(|| main_root_of(Path::new(&st.cwd))) else { continue };
        let wt = if !st.cwd.is_empty() { PathBuf::from(&st.cwd) } else { worktrees_dir(&root).join(task) };
        found.push(Located { repo: st.repo.clone(), root, wt, task: task.to_string() });
    }
    if let Some(w) = want {
        // `repo/task` also reaches a known repo's agent that has no state file.
        for (id, root) in repos.iter().filter(|(i, r)| i == w || repo_name(r) == w) {
            if !found.iter().any(|l| &l.repo == id) {
                found.extend(located_in(id, root, task));
            }
        }
        found.retain(|l| l.repo == w || repo_name(&l.root) == w);
    }
    // One physical repo can carry two ids (an old "phantom" id): keep one entry per
    // root — the one with a live session, else the canonical id.
    found.sort_by_key(|l| {
        let live = tmux::has_session(&tmux::session_name(&l.repo, &l.task));
        (!live, l.repo != repo_id_of(&l.root))
    });
    let mut seen = std::collections::HashSet::new();
    found.retain(|l| seen.insert(std::fs::canonicalize(&l.root).unwrap_or_else(|_| l.root.clone())));
    match found.len() {
        0 => {
            let names: Vec<String> = states.into_iter().map(|s| s.task).collect();
            match did_you_mean(task, &names) {
                Some(s) => bail!("no such agent: {spec} — did you mean '{s}'?"),
                None => bail!("no such agent: {spec}"),
            }
        }
        1 => Ok(found.remove(0)),
        _ => {
            let pairs: Vec<(String, PathBuf)> = found.iter().map(|l| (l.repo.clone(), l.root.clone())).collect();
            let list = ambiguous_labels(&pairs, task);
            bail!("'{task}' exists in several repos: {} — name one as <repo>/{task}", list.join(", "))
        }
    }
}

/// `locate`, but inside a repo also accept a bare branch with no agent left (e.g. `wta rm`
/// kept an unmerged branch). `review` and `handoff` only need the branch.
/// A bare name the cwd repo has no agent for but DOES have a local branch for means that
/// branch — not a same-named agent in another repo.
fn locate_or_branch(spec: &str) -> Result<Located> {
    if !spec.contains('/') {
        if let Some(l) = repo_root().ok().and_then(|root| leftover_branch(&root, spec)) {
            return Ok(l);
        }
    }
    locate(spec)
}

/// The local branch of `task` in the repo at `root` when that repo has no agent of that
/// name (a leftover branch), as a `Located`. `None` if there is an agent or no branch.
fn leftover_branch(root: &Path, task: &str) -> Option<Located> {
    if located_in(&repo_id_of(root), root, task).is_some() {
        return None;
    }
    let branch = agent_branch(root, task);
    run_git(&["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")], Some(root)).ok()?;
    let wt = worktrees_dir(root).join(task);
    Some(Located { repo: repo_id_of(root), root: root.to_path_buf(), wt, task: task.to_string() })
}

/// `<repo>/<task>` labels for an ambiguous name. Two repos with the same dir name get
/// their repo id instead, so each label is a spec `locate` accepts.
fn ambiguous_labels(found: &[(String, PathBuf)], task: &str) -> Vec<String> {
    found
        .iter()
        .map(|(id, root)| {
            let name = repo_name(root);
            let dup = found.iter().filter(|(_, r)| repo_name(r) == name).count() > 1;
            if dup { format!("{id}/{task}") } else { format!("{name}/{task}") }
        })
        .collect()
}

/// The known name closest to a mistyped `input`: a prefix match, or an edit distance
/// of at most 2 (1 for short names). `None` when nothing is close.
fn did_you_mean(input: &str, names: &[String]) -> Option<String> {
    let max = if input.chars().count() <= 3 { 1 } else { 2 };
    names
        .iter()
        .filter(|n| n.as_str() != input)
        .filter_map(|n| {
            let d = edit_distance(input, n);
            let prefix = !input.is_empty() && (n.starts_with(input) || input.starts_with(n.as_str()));
            (d <= max || prefix).then_some((d, n))
        })
        .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)))
        .map(|(_, n)| n.clone())
}

/// Levenshtein distance (insert/delete/substitute, each cost 1).
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            let sub = prev[j] + usize::from(ca != *cb);
            cur[j + 1] = sub.min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Make `root` the current dir when it isn't the repo we're in, so code that resolves
/// the repo from the cwd (e.g. creating a worktree) acts on the located agent's repo.
fn enter_repo(root: &Path) -> Result<()> {
    if repo_root().ok().map(|r| repo_id_of(&r)) != Some(repo_id_of(root)) {
        std::env::set_current_dir(root).with_context(|| format!("cannot cd into {}", root.display()))?;
    }
    Ok(())
}

/// `wta adopt <task> [--dir <path>]` — register an EXISTING directory (where you're
/// already running Claude) as an agent under its repo, so it joins your dashboard
/// group. It does NOT spawn a session or touch your files; continue it inside wta with
/// Enter in `wta dash` (or `wta resume <task>`) when you're ready — that resumes the
/// conversation (`--continue`) in that dir under a wta-managed session.
pub fn adopt(task: &str, dir: Option<&str>) -> Result<()> {
    let wt = match dir {
        Some(d) => PathBuf::from(d),
        None => std::env::current_dir()?,
    };
    let root = adopt_core(task, &wt)?;
    let wt = std::fs::canonicalize(&wt).unwrap_or(wt);
    println!("adopted '{task}' → {}", wt.display());
    println!(
        "it's in `wta dash` under {} — press Enter (or `wta resume {task}`) to continue it inside wta.",
        repo_name(&root)
    );
    Ok(())
}

/// Register `wt` as an adopted agent under its repo; returns the repo root.
/// Shared by the CLI `adopt` and the dashboard's adopt picker (no printing).
pub fn adopt_core(task: &str, wt: &Path) -> Result<PathBuf> {
    validate_task(task)?;
    let wt = std::fs::canonicalize(wt).unwrap_or_else(|_| wt.to_path_buf());
    if !wt.exists() {
        bail!("no such directory: {}", wt.display());
    }
    let root = main_root_of(&wt)
        .context("not inside a git repo — cd into your session's dir, or pass --dir")?;
    let repo = repo_id_of(&root);
    if status::read_state(&repo, task).map(|s| !s.adopted).unwrap_or(false) {
        bail!("'{task}' already exists here as a wta-managed agent — pick another name");
    }
    let base = current_branch(&wt).unwrap_or_else(|| base_branch(&root));
    let idx = assign_slot(&repo);
    status::adopt(&repo, task, &wt.to_string_lossy(), &base, idx)?;
    Ok(root)
}

/// A directory under `root` with Claude Code history that isn't already a
/// wta-managed agent — an adopt candidate offered by the dashboard's `a` picker.
pub struct AdoptCandidate {
    pub dir: PathBuf,
    pub label: String, // repo-relative path, or "(repo root)"
    pub sessions: usize,
    pub last_unix: u64,
    pub suggested: String, // pre-filled task name
}

/// Scan a repo for adoptable Claude sessions: its root plus every git worktree
/// that has transcripts on disk and isn't already tracked by wta. Newest first.
pub fn adopt_candidates(root: &Path) -> Vec<AdoptCandidate> {
    let repo = repo_id_of(root);
    let mut dirs: Vec<PathBuf> = vec![root.to_path_buf()];
    if let Ok(out) = run_git(&["worktree", "list", "--porcelain"], Some(root)) {
        for line in out.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                let pb = PathBuf::from(p);
                if !dirs.contains(&pb) {
                    dirs.push(pb);
                }
            }
        }
    }
    // Directories already tracked as agents (managed or adopted) — don't re-offer.
    let taken: std::collections::HashSet<String> = status::read_states(&repo)
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.cwd)
        .collect();
    let mut out: Vec<AdoptCandidate> = Vec::new();
    for dir in dirs {
        if !dir.exists() {
            continue;
        }
        let canon = std::fs::canonicalize(&dir).unwrap_or(dir);
        let key = canon.to_string_lossy().to_string();
        if taken.contains(&key) || out.iter().any(|c| c.dir == canon) {
            continue;
        }
        let (sessions, last_unix) = crate::cost::sessions_for(&canon);
        if sessions == 0 {
            continue;
        }
        let (label, suggested) = match canon.strip_prefix(root) {
            Ok(rel) if rel.as_os_str().is_empty() => {
                ("(repo root)".to_string(), sanitize_task(&repo_name(root)))
            }
            Ok(rel) => (rel.display().to_string(), sanitize_task(&rel.display().to_string())),
            Err(_) => {
                let base = canon
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                (canon.display().to_string(), sanitize_task(&base))
            }
        };
        out.push(AdoptCandidate { dir: canon, label, sessions, last_unix, suggested });
    }
    out.sort_by(|a, b| b.last_unix.cmp(&a.last_unix));
    out
}

/// Coerce an arbitrary string into a valid task name (alphanumerics, `-`, `_`).
fn sanitize_task(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    while out.contains("--") {
        out = out.replace("--", "-");
    }
    let t = out.trim_matches('-').to_string();
    if t.is_empty() {
        "session".to_string()
    } else {
        t
    }
}

/// Stop an agent WITHOUT destroying anything: kills the tmux session but keeps
/// the worktree (and uncommitted work) so it can be resumed later. Contrast with
/// `rm`, which also removes the worktree and branch.
/// Returns the bare task name (a `repo/task` spec loses its repo part).
pub fn stop(task: &str) -> Result<String> {
    let l = locate(task)?;
    // `locate` also finds an agent that only has a worktree: that one isn't running.
    if status::read_state(&l.repo, &l.task).is_none() && !tmux::has_session(&tmux::session_name(&l.repo, &l.task)) {
        bail!("'{}' isn't running", l.task);
    }
    stop_session(&l.repo, &l.task)?;
    Ok(l.task)
}

/// Stop an agent identified by its EXACT repo id (what the dashboard row tracks), not
/// one recomputed from the current directory. This matters when the live session runs
/// under a non-canonical ("phantom") repo id: recomputing would target a different
/// session name and silently no-op, so the agent never actually stopped.
pub fn stop_session(repo: &str, task: &str) -> Result<()> {
    let session = tmux::session_name(repo, task);
    let state = status::read_state(repo, task);
    // Never invent state for a name we don't know (a typo would become a phantom row).
    if state.is_none() && !tmux::has_session(&session) {
        bail!("no such agent: {task}");
    }
    tmux::kill(&session)?;
    let Some(st) = state else { return Ok(()) };
    // mark exited so the dashboard AND the Telegram bridge stop reporting it as
    // running (the bridge reads state without checking tmux liveness). Preserve the
    // agent's real cwd rather than assuming the standard worktree path — an adopted or
    // main-checkout agent lives elsewhere, and clobbering its cwd would break resume.
    let _ = status::record(repo, task, "exited", &st.cwd);
    let _ = status::update(repo, task, |s| s.sleeping = true);
    let root = main_root_of(Path::new(&st.cwd)).filter(|r| repo_id_of(r) == repo).or_else(|| repo_root().ok());
    if let Some(root) = root {
        append_run_log(&root, task, "stop");
    }
    Ok(())
}

fn diffstat(path: &Path, base: &str) -> String {
    let mb = match run_git(&["merge-base", "HEAD", base], Some(path)) {
        Ok(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => return "—".to_string(),
    };
    match run_git(&["diff", "--shortstat", &mb], Some(path)) {
        Ok(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => "clean".to_string(),
    }
}

/// Exact (added, deleted) line counts vs `base` for `--json` output.
pub fn changes_vs_base(path: &Path, base: &str) -> (u64, u64) {
    let mb = match run_git(&["merge-base", "HEAD", base], Some(path)) {
        Ok(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => return (0, 0),
    };
    let out = run_git(&["diff", "--numstat", &mb], Some(path)).unwrap_or_default();
    let (mut add, mut del) = (0u64, 0u64);
    for line in out.lines() {
        let mut it = line.split('\t');
        if let (Some(a), Some(d)) = (it.next(), it.next()) {
            add += a.parse::<u64>().unwrap_or(0);
            del += d.parse::<u64>().unwrap_or(0);
        }
    }
    (add, del)
}

pub fn list_managed() -> Result<Vec<Worktree>> {
    list_managed_in(&repo_root()?)
}

/// Short display name for a repo (its root dir name).
pub fn repo_name(root: &Path) -> String {
    root.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| root.display().to_string())
}

/// All repos wta currently knows agents in — derived from the global state
/// (`~/.wta/state/<repo>/`), each agent's `cwd` giving `<root>/<subdir>/<task>`.
/// Returns `(repo_id, repo_root)`, sorted by path. Used by the global dashboard.
pub fn discover_repos() -> Vec<(String, PathBuf)> {
    use std::collections::HashMap;
    let states = status::read_all_states().unwrap_or_default();
    let live: std::collections::HashSet<String> = tmux::list_sessions().into_iter().collect();

    // repo id → its root, plus a score used to pick a winner when several ids resolve to
    // the SAME physical root (a "phantom" id from an older wta run that hashed a worktree's
    // own toplevel — see `repo_root`). Score = (# live sessions, freshest activity,
    // is-canonical): the group the user is actually running always wins, deterministically,
    // so the row can't double or flicker between two ids for one repo.
    let mut id_root: HashMap<String, PathBuf> = HashMap::new();
    let mut id_score: HashMap<String, (usize, u64)> = HashMap::new();
    for st in &states {
        if st.cwd.is_empty() {
            continue;
        }
        if !id_root.contains_key(&st.repo) {
            let cwd = PathBuf::from(&st.cwd);
            // Cheap path: `<root>/<subdir>/<task>` → two hops up, accepted only if it's a
            // MAIN repo (a real `.git` DIR — a linked worktree's `.git` is a file). Falls
            // back to git for a worktree-subdirectory cwd or a nested worktree layout.
            let root = cwd
                .parent()
                .and_then(|p| p.parent())
                .filter(|r| r.join(".git").is_dir())
                .map(|r| r.to_path_buf())
                .or_else(|| main_root_of(&cwd));
            if let Some(root) = root {
                if root.exists() {
                    id_root.insert(st.repo.clone(), root);
                }
            }
        }
        let e = id_score.entry(st.repo.clone()).or_insert((0, 0));
        if live.contains(&tmux::session_name(&st.repo, &st.task)) {
            e.0 += 1;
        }
        e.1 = e.1.max(st.updated_unix);
    }

    let items: Vec<(String, PathBuf, (usize, u64, bool))> = id_root
        .into_iter()
        .map(|(id, root)| {
            let canon = std::fs::canonicalize(&root).unwrap_or(root);
            let (lc, upd) = id_score.get(&id).copied().unwrap_or((0, 0));
            let score = (lc, upd, id == repo_id_of(&canon));
            (id, canon, score)
        })
        .collect();
    dedupe_repos_by_root(items)
}

/// Collapse candidate `(repo id, canonical root, score)` triples to one id per root, the
/// highest score winning (ties → smaller id), then sort by root path. Score is
/// `(live-session count, freshest activity, is-canonical-id)` so the group the user is
/// actually running wins deterministically — no doubled or flickering rows. Pure, for tests.
fn dedupe_repos_by_root(
    items: Vec<(String, PathBuf, (usize, u64, bool))>,
) -> Vec<(String, PathBuf)> {
    use std::collections::HashMap;
    let mut best: HashMap<PathBuf, (String, (usize, u64, bool))> = HashMap::new();
    for (id, canon, score) in items {
        let win = match best.get(&canon) {
            None => true,
            Some((cur_id, cur)) => score > *cur || (score == *cur && id < *cur_id),
        };
        if win {
            best.insert(canon, (id, score));
        }
    }
    let mut v: Vec<(String, PathBuf)> =
        best.into_iter().map(|(root, (id, _))| (id, root)).collect();
    v.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    v
}

/// Every LIVE agent session in the SAME order the (global) dashboard lists them: repos
/// sorted by root path, tasks within a repo by manual order rank then name. Returns tmux
/// session names. This is the cycle order for the `Alt-]` / `Alt-[` switch keys, so the
/// hotkeys and the visible list always agree.
pub fn fleet_sessions() -> Vec<String> {
    let live: std::collections::HashSet<String> = tmux::list_sessions().into_iter().collect();
    let mut out = Vec::new();
    for (repo, _root) in discover_repos() {
        let rank = status::read_order(&repo);
        let mut tasks: Vec<String> = status::read_states(&repo)
            .unwrap_or_default()
            .into_iter()
            .map(|s| s.task)
            .filter(|t| live.contains(&tmux::session_name(&repo, t)))
            .collect();
        // dashboard's within-repo sort is total on (rank, task name), so the initial
        // order doesn't matter — replicate just that.
        tasks.sort_by(|a, b| {
            let pa = rank.get(a).copied().unwrap_or(u32::MAX);
            let pb = rank.get(b).copied().unwrap_or(u32::MAX);
            pa.cmp(&pb).then_with(|| a.cmp(b))
        });
        for t in tasks {
            out.push(tmux::session_name(&repo, &t));
        }
    }
    out
}

/// `wta switch` (bound to `Alt-]`/`Alt-[`/`Alt-o` while attached): move the tmux client
/// `client` from session `from` to the next/previous/last live agent, then flash where it
/// landed. `dir` is "next" | "prev" | "last". No-op with a one-line note if there's
/// nowhere to go.
pub fn switch_session(client: &str, from: &str, dir: &str) -> Result<()> {
    let fleet = fleet_sessions();
    if fleet.len() < 2 {
        tmux::client_message(client, "wta: only one live agent");
        return Ok(());
    }
    let i = fleet.iter().position(|s| s == from).unwrap_or(0);
    let n = fleet.len();
    let target = match dir {
        // toggle back to the agent we were on before, tracked per client (see status);
        // if there's no valid record yet, behave like "next"
        "last" => status::get_last_switch(client)
            .filter(|s| s != from && fleet.iter().any(|f| f == s))
            .unwrap_or_else(|| fleet[(i + 1) % n].clone()),
        "prev" => fleet[(i + n - 1) % n].clone(),
        _ => fleet[(i + 1) % n].clone(),
    };
    // record where we came FROM before moving, so the next Alt-o returns here
    status::set_last_switch(client, from);
    tmux::switch_client(client, &target)?;
    // flash "‹2/5› repo › task" so you know where you landed
    let pos = fleet.iter().position(|s| s == &target).map(|i| i + 1).unwrap_or(0);
    let label = tmux::session_label(&target).unwrap_or_else(|| target.clone());
    tmux::client_message(client, &format!("wta ‹{pos}/{}› {label}", fleet.len()));
    Ok(())
}


/// `list_managed`, but for an explicit repo root (so the global dash can scan
/// repos other than the current directory).
pub fn list_managed_in(root: &Path) -> Result<Vec<Worktree>> {
    let base_dir = worktrees_dir(root);
    let out = run_git(&["worktree", "list", "--porcelain"], Some(root))?;
    let mut result = Vec::new();
    let mut cur_path: Option<PathBuf> = None;
    let mut cur_branch = String::new();
    for line in out.lines() {
        if let Some(rest) = line.strip_prefix("worktree ") {
            if let Some(p) = cur_path.take() {
                push_if_managed(&mut result, &base_dir, p, std::mem::take(&mut cur_branch));
            }
            cur_path = Some(PathBuf::from(rest));
            cur_branch.clear();
        } else if let Some(rest) = line.strip_prefix("branch ") {
            cur_branch = rest.trim_start_matches("refs/heads/").to_string();
        }
    }
    if let Some(p) = cur_path.take() {
        push_if_managed(&mut result, &base_dir, p, cur_branch);
    }
    // Adopted agents (`wta adopt`) aren't git worktrees under `.agents/` — add them from
    // state so `ls` + the dashboard show them alongside managed agents.
    for st in status::read_states(&repo_id_of(root)).unwrap_or_default() {
        if st.adopted && !st.cwd.is_empty() {
            let p = PathBuf::from(&st.cwd);
            if p.exists() && !result.iter().any(|w| w.task == st.task) {
                result.push(Worktree { task: st.task, path: p, branch: st.base.unwrap_or_default() });
            }
        }
    }
    result.sort_by(|a, b| a.task.cmp(&b.task));
    Ok(result)
}

fn push_if_managed(out: &mut Vec<Worktree>, base_dir: &Path, path: PathBuf, branch: String) {
    if path.starts_with(base_dir) {
        let task = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        out.push(Worktree { task, path, branch });
    }
}

pub fn ls(json: bool) -> Result<()> {
    let root = repo_root()?;
    let repo = repo_id_of(&root);
    let default_base = base_branch(&root);
    let managed = list_managed()?;

    if json {
        // Stable machine contract: a fleet snapshot for scripts / CI / an agent SKILL.
        let rows: Vec<serde_json::Value> = managed
            .iter()
            .map(|w| {
                let st = status::read_state(&repo, &w.task);
                let base = status::base_of(&repo, &w.task).unwrap_or_else(|| default_base.clone());
                let (added, deleted) = changes_vs_base(&w.path, &base);
                let ac = read_task_spec(&w.path).map(|s| {
                    serde_json::json!({ "checked": s.checked_ac, "total": s.total_ac })
                });
                serde_json::json!({
                    "task": w.task,
                    "alive": tmux::has_session(&tmux::session_name(&repo, &w.task)),
                    "status": st.as_ref().map(|s| s.status.clone()).unwrap_or_default(),
                    "base": base,
                    "engine": st.as_ref().and_then(|s| s.engine.clone()),
                    "index": st.as_ref().map(|s| s.index).unwrap_or(0),
                    "worktree": w.path.to_string_lossy(),
                    "session": tmux::session_name(&repo, &w.task),
                    "added": added,
                    "deleted": deleted,
                    "ac": ac,
                    "pinned": st.as_ref().map(|s| s.pinned).unwrap_or(false),
                    "tags": st.as_ref().map(|s| s.tags.clone()).unwrap_or_default(),
                    "parent": st.as_ref().and_then(|s| s.parent.clone()),
                    "account": st.as_ref().and_then(|s| s.account.clone()),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&serde_json::json!(rows))?);
        return Ok(());
    }

    if managed.is_empty() {
        println!("no agents (create one with: wta new <task>)");
        return Ok(());
    }
    // The working branch is always `agent/<task>`, so show the BASE branch each agent
    // targets instead — that's the branch info that actually varies.
    println!("{:<20} {:<9} {:<20} CHANGES vs base", "TASK", "STATE", "BASE");
    for w in managed {
        let alive = if tmux::has_session(&tmux::session_name(&repo, &w.task)) {
            "running"
        } else {
            "exited"
        };
        let base = status::base_of(&repo, &w.task).unwrap_or_else(|| default_base.clone());
        println!(
            "{:<20} {:<9} {:<20} {}",
            w.task,
            alive,
            base,
            diffstat(&w.path, &base)
        );
    }
    Ok(())
}

pub fn rm(task: &str, force: bool) -> Result<()> {
    let l = locate(task)?;
    rm_in(&l.repo, &l.root, &l.task, force)
}

/// `rm`, but for an EXPLICIT repo id + root (what the dashboard row tracks) rather than
/// values recomputed from the current directory — so the session kill and state removal
/// hit the agent you actually selected, even when it runs under a non-canonical repo id.
pub fn rm_in(repo: &str, root: &Path, task: &str, force: bool) -> Result<()> {
    rm_impl(repo, root, task, force, false)
}

/// Non-forced `rm` for a compare loser: refuses only on uncommitted files; an unmerged
/// branch is KEPT (not deleted) while the session and worktree go.
pub fn rm_keep_branch(repo: &str, root: &Path, task: &str) -> Result<()> {
    rm_impl(repo, root, task, false, true)
}

fn rm_impl(repo: &str, root: &Path, task: &str, force: bool, keep_branch: bool) -> Result<()> {
    let repo = repo.to_string();
    let root = root.to_path_buf();
    // Only touch a worktree/branch when the agent actually lives at the standard worktree
    // path. An adopted or main-checkout agent (cwd = your own dir / the repo root) is only
    // UNTRACKED — never delete files that aren't a wta worktree.
    let wt = worktrees_dir(&root).join(task);
    let state = status::read_state(&repo, task);
    if state.is_none() && !wt.exists() && !tmux::has_session(&tmux::session_name(&repo, task)) {
        bail!("no such agent: {task}");
    }
    let is_wta_worktree = state
        .map(|s| !s.adopted && !s.cwd.is_empty() && Path::new(&s.cwd) == wt)
        .unwrap_or(false);

    // An ADOPTED agent is YOUR directory, not a wta worktree — `rm` only stops tracking
    // it (kills any wta session + drops the state file), never touches your files/branch.
    if !is_wta_worktree {
        let _ = tmux::kill(&tmux::session_name(&repo, task));
        status::remove_state(&repo, task);
        println!("untracked '{task}' (your directory + branch are untouched)");
        return Ok(());
    }

    let branch = agent_branch(&root, task);
    let kept = remove_worktree(&repo, &root, task, &wt, &branch, force, keep_branch)?;

    // ALWAYS drop the state file so the agent leaves the dashboard even if it was
    // only a stale entry with no worktree.
    status::remove_state(&repo, task);
    append_run_log(&root, task, "rm");
    if kept {
        println!("removed '{task}' (session and worktree; unmerged branch '{branch}' kept)");
    } else {
        println!("removed '{task}' (session, worktree and branch)");
    }
    Ok(())
}

/// The side effects of `rm` for a wta worktree: check for unsaved work (unless `force`),
/// then kill the session, run teardown.sh, remove the worktree and delete the branch.
/// Returns whether the branch was kept (unmerged, not forced).
fn remove_worktree(
    repo: &str,
    root: &Path,
    task: &str,
    wt: &Path,
    branch: &str,
    force: bool,
    keep_branch: bool,
) -> Result<bool> {
    let wt_str = wt.to_string_lossy().into_owned();

    // Without --force, refuse BEFORE any side effect (session kill, teardown) when work
    // would be lost — so a "no" to the follow-up force prompt leaves the agent running.
    // `keep_branch` checks only the files: the unmerged branch survives the remove.
    if !force && wt.exists() {
        let lost = if keep_branch { dirty_files(wt) } else { unsaved_work(root, wt, branch) };
        if let Some(what) = lost {
            bail!("'{task}' not removed: {what} — commit/push/land it, or force to discard (`wta rm {task} --force`)");
        }
    }

    let _ = tmux::kill(&tmux::session_name(repo, task));

    // Optional teardown hook (mirror of setup.sh) — run WHILE the worktree still
    // exists so agents can stop docker/dev-servers/ports before it's removed.
    let teardown = root.join(".wta/teardown.sh");
    if wt.exists() && teardown.exists() {
        let _ = Command::new("bash")
            .arg(&teardown)
            .current_dir(wt)
            .env("WTA_TASK", task)
            .env("WTA_ROOT", root)
            .status();
    }

    // Remove the worktree only if it's actually there. A worktree with
    // uncommitted/untracked files needs --force — surface that precisely so the
    // caller can offer it. A missing worktree (already gone, or a stale/ghost
    // state entry) is not an error.
    if wt.exists() {
        let mut args = vec!["worktree", "remove"];
        if force {
            args.push("--force");
        }
        args.push(&wt_str);
        run_git(&args, Some(root))
            .with_context(|| format!("'{task}' has uncommitted changes — force to discard"))?;
    }
    let _ = run_git(&["worktree", "prune"], Some(root)); // clear dangling admin entries

    // best-effort branch delete (may not exist / may be unmerged)
    let flag = if force { "-D" } else { "-d" };
    let _ = run_git(&["branch", flag, branch], Some(root));
    let kept = !force
        && run_git(&["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")], Some(root)).is_ok();
    Ok(kept)
}

/// Uncommitted/untracked files in `wt`, in words. `None` = clean.
fn dirty_files(wt: &Path) -> Option<String> {
    match run_git(&["status", "--porcelain"], Some(wt)) {
        Ok(s) => {
            let n = s.lines().filter(|l| !l.trim().is_empty()).count();
            (n > 0).then(|| format!("{n} uncommitted/untracked file(s)"))
        }
        Err(_) => Some("a worktree whose git status could not be read".to_string()),
    }
}

/// What a non-forced `rm` would lose, in words: uncommitted/untracked files in `wt`, and
/// commits on `branch` that no other local branch or remote reaches (a merged branch,
/// even one whose recorded base was since deleted, is safe). `None` = nothing to lose.
fn unsaved_work(root: &Path, wt: &Path, branch: &str) -> Option<String> {
    let mut lost: Vec<String> = dirty_files(wt).into_iter().collect();
    let has_branch = !branch.is_empty()
        && run_git(&["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")], Some(root)).is_ok();
    if has_branch {
        let exclude = format!("--exclude={branch}"); // matched against names under refs/heads
        let ahead = run_git(
            &["rev-list", "--count", branch, "--not", &exclude, "--branches", "--remotes"],
            Some(root),
        )
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(0);
        if ahead > 0 {
            lost.push(format!("{ahead} commit(s) on branch '{branch}' not on any other branch or remote"));
        }
    }
    (!lost.is_empty()).then(|| lost.join(" and "))
}

/// Commit any uncommitted work in the agent's worktree, push its branch, and
/// (if `make_pr`) open a PR via `gh`. Returns a short human summary.
/// Commit the agent's uncommitted work (excluding wta-injected context files), the same
/// way `push` does. Returns whether a new commit was made. Shared by push + land.
fn commit_agent_work(wt: &Path, repo: &str, task: &str) -> Result<bool> {
    run_git(&["add", "-A"], Some(wt))?;
    let injected = status::read_state(repo, task)
        .map(|s| s.context)
        .filter(|c| !c.is_empty())
        .unwrap_or_else(context_files);
    for f in injected {
        let _ = run_git(&["reset", "-q", "--", &f], Some(wt));
    }
    let staged = !run_git(&["diff", "--cached", "--name-only"], Some(wt))?.trim().is_empty();
    if staged {
        run_git(&["commit", "-m", &format!("wta: {task}")], Some(wt))?;
    }
    Ok(staged)
}

/// Merge the agent's committed work into its target branch (the persisted `--into` /
/// `--base` branch) locally — the "several isolated agents converge on one branch"
/// action, without a PR. Conservative: it merges in a THROWAWAY worktree of the target
/// so your main checkout is never touched, and aborts cleanly on a conflict or if the
/// target is already checked out somewhere.
pub fn land(spec: &str) -> Result<String> {
    let Located { repo, root, task, .. } = locate(spec)?;
    let task: &str = &task;
    let wt = worktrees_dir(&root).join(task);
    if !wt.exists() {
        bail!("no worktree for '{task}'");
    }
    let branch = agent_branch(&root, task);
    let target = status::base_of(&repo, task).unwrap_or_else(|| base_branch(&root));
    if target.is_empty() || target == "HEAD" {
        bail!("'{task}' has no target branch to land into — create the agent with `--into <branch>`");
    }
    if target == branch {
        bail!("'{task}' targets its own branch — nothing to land");
    }

    commit_agent_work(&wt, &repo, task)?;

    // Nothing to land if the branch adds no commits over the target.
    if run_git(&["rev-list", "--count", &format!("{target}..{branch}")], Some(&root))
        .map(|s| s.trim() == "0")
        .unwrap_or(false)
    {
        return Ok(format!("'{task}' has no commits beyond {target} — nothing to land"));
    }

    // Merge in a throwaway worktree of the target (never disturbs the main checkout).
    // `git worktree add` refuses if the target is already checked out — surface that.
    run_git(&["worktree", "prune"], Some(&root)).ok();
    let land_wt = worktrees_dir(&root).join(format!(".land-{task}"));
    let land_str = land_wt.to_string_lossy().into_owned();
    let _ = std::fs::remove_dir_all(&land_wt);
    if run_git(&["worktree", "add", &land_str, &target], Some(&root)).is_err() {
        bail!("could not check out '{target}' to merge into — it may be checked out elsewhere; merge it there, or use `wta push {task} --pr`");
    }
    let merged = run_git(
        &["merge", "--no-ff", "-m", &format!("wta: land {branch} into {target}"), &branch],
        Some(&land_wt),
    );
    let result = match merged {
        Ok(_) => Ok(format!("landed '{task}' → {target} (merged {branch})")),
        Err(_) => {
            let _ = run_git(&["merge", "--abort"], Some(&land_wt));
            Err(anyhow::anyhow!(
                "merge conflict landing '{task}' into {target} — resolve it manually, or `wta push {task} --pr`"
            ))
        }
    };
    let _ = run_git(&["worktree", "remove", "--force", &land_str], Some(&root));
    let _ = std::fs::remove_dir_all(&land_wt);
    run_git(&["worktree", "prune"], Some(&root)).ok();
    append_run_log(&root, task, "land");
    result
}

pub fn push(spec: &str, make_pr: bool) -> Result<String> {
    let Located { repo, root, task, .. } = locate(spec)?;
    let task: &str = &task;
    let wt = worktrees_dir(&root).join(task);
    if !wt.exists() {
        bail!("no worktree for '{task}'");
    }
    let branch = agent_branch(&root, task);

    // Commit the agent's work, keeping wta-injected context files (CLAUDE.local.md,
    // .env, …) out of the commit so secrets never land in the PR.
    commit_agent_work(&wt, &repo, task)?;

    run_git(&["push", "-u", "origin", &branch], Some(&wt))
        .context("git push failed (is `origin` set?)")?;
    append_run_log(&root, task, "push");

    if make_pr {
        // Target the agent's recorded base branch, so a PR for `wta new x --base
        // release/2.0` opens against release/2.0 — not the repo default (which would
        // drag every base-branch commit into the diff and, on merge, into main).
        let base = status::base_of(&repo, task).unwrap_or_else(|| base_branch(&root));
        let mut args = vec!["pr", "create", "--fill", "--head", branch.as_str()];
        if !base.is_empty() && base != "HEAD" {
            args.push("--base");
            args.push(base.as_str());
        }
        // best-effort: create a PR, or report the existing one.
        let created = Command::new("gh").args(&args).current_dir(&wt).output();
        if let Ok(o) = created {
            let url = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if o.status.success() && url.starts_with("http") {
                return Ok(format!("PR opened: {url}"));
            }
            // maybe it already exists — look it up
            if let Ok(v) = Command::new("gh")
                .args(["pr", "view", &branch, "--json", "url", "-q", ".url"])
                .current_dir(&wt)
                .output()
            {
                let u = String::from_utf8_lossy(&v.stdout).trim().to_string();
                if v.status.success() && u.starts_with("http") {
                    return Ok(format!("PR: {u}"));
                }
            }
        }
        return Ok(format!("pushed {branch} (PR step needs `gh`)"));
    }
    Ok(format!("pushed {branch}"))
}

/// The editor/opener command: `WTA_OPEN_CMD`, else `$EDITOR`/`$VISUAL` (may be
/// multi-word, e.g. "code --reuse-window").
pub fn editor_cmd() -> Option<String> {
    for k in ["WTA_OPEN_CMD", "EDITOR", "VISUAL"] {
        if let Ok(v) = std::env::var(k) {
            if !v.trim().is_empty() {
                return Some(v.trim().to_string());
            }
        }
    }
    // Nothing configured (the dashboard often doesn't inherit your shell's $EDITOR) —
    // fall back to the first common editor actually on PATH.
    ["nvim", "vim", "hx", "vi", "nano", "code"]
        .into_iter()
        .find(|e| {
            std::process::Command::new("sh")
                .args(["-c", &format!("command -v {e}")])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        })
        .map(String::from)
}

/// How a TERMINAL editor is launched (GUI editors always fire-and-forget):
/// `Auto` = a tmux split (or window, `WTA_OPEN_SPLIT=0`) inside tmux, else inline; `Window` = force
/// the tmux path (falls back to inline outside tmux); `Inline` = always take over.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OpenMode {
    Auto,
    Window,
    Inline,
}

/// Resolve [`OpenMode`] from `WTA_OPEN_TMUX` (auto|window|inline); the legacy
/// `WTA_OPEN_INLINE=1` still forces inline. `~/.wta/config.json` seeds WTA_OPEN_TMUX.
pub fn open_mode() -> OpenMode {
    if std::env::var("WTA_OPEN_INLINE").ok().as_deref() == Some("1") {
        return OpenMode::Inline;
    }
    match std::env::var("WTA_OPEN_TMUX").ok().as_deref() {
        Some("window") => OpenMode::Window,
        Some("inline") => OpenMode::Inline,
        _ => OpenMode::Auto,
    }
}

/// GUI editors fork and return immediately (open detached); terminal editors
/// (nvim/vim/helix/emacs -nw/…) take over the tty and must run inline.
pub fn is_gui_editor(cmd: &str) -> bool {
    let prog = cmd.split_whitespace().next().unwrap_or("");
    let base = Path::new(prog).file_name().and_then(|s| s.to_str()).unwrap_or(prog);
    let base = base.trim_end_matches(".sh").trim_end_matches(".exe");
    matches!(
        base,
        "code" | "code-insiders" | "codium" | "vscodium" | "cursor" | "windsurf"
            | "subl" | "sublime_text" | "zed" | "zed-preview" | "idea" | "webstorm"
            | "pycharm" | "rustrover" | "clion" | "goland" | "phpstorm" | "rubymine"
            | "nova" | "atom" | "bbedit" | "mate" | "fleet"
    )
}

/// Width of the editor pane when `e` / `wta open` splits the current tmux window.
const EDITOR_PANE_SIZE: &str = "70%";

/// Where the editor lands inside the user's own tmux: a pane in the CURRENT window by
/// default (the dashboard stays visible next to it), or a separate window when
/// `WTA_OPEN_SPLIT=0`.
fn opens_in_separate_window() -> bool {
    std::env::var("WTA_OPEN_SPLIT").ok().as_deref() == Some("0")
}

/// Human-readable placement, so the caller's confirmation matches what actually happened.
pub fn editor_placement() -> &'static str {
    if opens_in_separate_window() { "a new tmux window" } else { "a split pane" }
}

/// If the user is inside their OWN tmux, open `cmd` on `wt` without blocking — a split
/// of the current window (so the dashboard stays beside the editor), or a separate
/// window under `WTA_OPEN_SPLIT=0`. Uses the user's default tmux server (from `$TMUX`),
/// never wta's `-L wta` socket. Returns true if the pane was created; false (a no-op)
/// when not in tmux.
pub fn open_editor_window(cmd: &str, wt: &Path) -> bool {
    if std::env::var("TMUX").is_err() {
        return false;
    }
    // The worktree has to be an ARGUMENT, not just the cwd: `nvim` alone opens its start
    // screen, while `nvim <dir>` opens the directory browser (netrw, or the file-tree
    // plugin that replaced it). The inline paths already pass it; this one must match.
    let script = format!("{cmd} {}", sh_quote(&wt.to_string_lossy()));
    let mut tmux = Command::new("tmux");
    if opens_in_separate_window() {
        let name = wt.file_name().and_then(|s| s.to_str()).unwrap_or("wta");
        tmux.args(["new-window", "-n", name]);
    } else {
        tmux.args(["split-window", "-h", "-l", EDITOR_PANE_SIZE]);
    }
    tmux.arg("-c")
        .arg(wt)
        .arg(&script)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// `wta open <task>` — open the agent's worktree in the editor. Inside tmux this pops
/// the editor into a PANE OF THE CURRENT WINDOW (non-blocking; `WTA_OPEN_SPLIT=0` uses a
/// separate window); otherwise it runs in the foreground (GUI apps return immediately,
/// terminal editors run until you quit). Force the foreground path with
/// `WTA_OPEN_INLINE=1`.
pub fn open(task: &str) -> Result<()> {
    let root = repo_root()?;
    let wt = worktrees_dir(&root).join(task);
    if !wt.exists() {
        bail!("no worktree for '{task}'");
    }
    let cmd = editor_cmd().context("set WTA_OPEN_CMD or $EDITOR to an editor (e.g. nvim, code)")?;
    let mode = open_mode();
    if !is_gui_editor(&cmd) && mode != OpenMode::Inline {
        if open_editor_window(&cmd, &wt) {
            println!("opened '{task}' in {}", editor_placement());
            return Ok(());
        }
        if mode == OpenMode::Window {
            eprintln!("wta: not inside tmux — opening '{task}' inline instead");
        }
    }
    let mut it = cmd.split_whitespace();
    let prog = it.next().unwrap();
    let args: Vec<&str> = it.collect();
    Command::new(prog)
        .args(&args)
        .arg(&wt)
        .current_dir(&wt)
        .status()
        .with_context(|| format!("failed to run '{cmd}'"))?;
    Ok(())
}

/// Attach to an agent's session in the foreground (blocks until detach).
pub fn attach(spec: &str) -> Result<()> {
    let l = locate(spec)?;
    let task = &l.task;
    let session = tmux::session_name(&l.repo, task);
    if !tmux::has_session(&session) {
        bail!("no running session for '{task}' — start it with `wta new {task}` or resume from `wta dash`");
    }
    tmux::attach_blocking(&session)
}

// ---- mergeability matrix (read-only conflict preview across agent branches) ----

pub struct MergePair {
    pub i: usize,
    pub j: usize,
    pub clean: bool,
    pub files: Vec<String>,
}

pub struct MergeMatrix {
    pub labels: Vec<String>,
    pub pairs: Vec<MergePair>,
}

impl MergeMatrix {
    /// grid[i][j] = Some(clean) for i != j.
    pub fn grid(&self) -> Vec<Vec<Option<bool>>> {
        let n = self.labels.len();
        let mut g = vec![vec![None; n]; n];
        for p in &self.pairs {
            g[p.i][p.j] = Some(p.clean);
            g[p.j][p.i] = Some(p.clean);
        }
        g
    }
}

/// 3-way merge A and B in memory (no working-tree changes, no commit) via
/// `git merge-tree --write-tree`: exit 0 = clean, exit 1 = conflict (stdout is
/// the tree oid then the conflicted file names until a blank line).
fn merge_check(root: &Path, a: &str, b: &str) -> (bool, Vec<String>) {
    let out = Command::new("git")
        .args(["merge-tree", "--write-tree", "--name-only", a, b])
        .current_dir(root)
        .output();
    match out {
        Ok(o) if o.status.success() => (true, Vec::new()),
        Ok(o) => {
            let text = String::from_utf8_lossy(&o.stdout);
            let files: Vec<String> = text
                .lines()
                .skip(1) // first line is the merged tree oid
                .take_while(|l| !l.trim().is_empty())
                .map(|l| l.trim().to_string())
                .collect();
            (false, files)
        }
        Err(_) => (false, vec!["<git merge-tree unavailable — needs git ≥ 2.38>".into()]),
    }
}

/// Pairwise mergeability of the base branch + every managed agent branch.
pub fn mergeability() -> Result<MergeMatrix> {
    let root = repo_root()?;
    let base = base_branch(&root);
    let mut labels = vec![base.clone()];
    let mut refs = vec![base];
    for w in list_managed()? {
        labels.push(w.task);
        refs.push(w.branch);
    }
    let n = refs.len();
    let mut pairs = Vec::new();
    for i in 0..n {
        for j in (i + 1)..n {
            let (clean, files) = merge_check(&root, &refs[i], &refs[j]);
            pairs.push(MergePair { i, j, clean, files });
        }
    }
    Ok(MergeMatrix { labels, pairs })
}

/// `wta matrix` — print the pairwise conflict grid.
pub fn matrix(json: bool) -> Result<()> {
    let m = mergeability()?;
    let n = m.labels.len();

    if json {
        // Stable conflict-graph contract (feeds e.g. a future `land --order`).
        let pairs: Vec<serde_json::Value> = m
            .pairs
            .iter()
            .map(|p| {
                serde_json::json!({
                    "a": m.labels[p.i],
                    "b": m.labels[p.j],
                    "clean": p.clean,
                    "conflicts": p.files,
                })
            })
            .collect();
        let out = serde_json::json!({ "labels": m.labels, "pairs": pairs });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    if n <= 1 {
        println!("no agent branches to compare (create some with `wta new`)");
        return Ok(());
    }
    let grid = m.grid();
    let w = 9usize;
    let short = |s: &str| -> String { s.chars().take(w - 1).collect() };

    print!("{:<pad$}", "", pad = w + 2);
    for l in &m.labels {
        print!("{:<w$}", short(l), w = w);
    }
    println!();
    #[allow(clippy::needless_range_loop)] // i and j index the correlated grid + labels
    for i in 0..n {
        print!("{:<pad$}", short(&m.labels[i]), pad = w + 2);
        for j in 0..n {
            let cell = if i == j {
                "·"
            } else {
                match grid[i][j] {
                    Some(true) => "✓",
                    Some(false) => "✗",
                    None => "?",
                }
            };
            print!("{:<w$}", cell, w = w);
        }
        println!();
    }

    let conflicts: Vec<&MergePair> = m.pairs.iter().filter(|p| !p.clean).collect();
    if conflicts.is_empty() {
        println!("\nall branches merge cleanly (pairwise `git merge-tree` — no files touched)");
    } else {
        println!("\nconflicts (pairwise `git merge-tree`; no files touched):");
        for p in conflicts {
            let files = if p.files.is_empty() { "conflict".to_string() } else { p.files.join(", ") };
            println!("  {} ✗ {}  — {}", m.labels[p.i], m.labels[p.j], files);
        }
    }
    Ok(())
}

/// What `<bin> --version` told doctor.
#[derive(Debug, PartialEq)]
enum Probe {
    /// First non-empty output line.
    Version(String),
    /// The binary resolves, but printed nothing in time.
    NoOutput,
    /// The binary resolves, but the OS would not start it (bad interpreter, wrong format).
    CantRun(String),
    /// Not on PATH (or the path is missing / not executable).
    NotFound,
}

/// `probe_version_within` with doctor's 3s budget.
fn probe_version(bin: &str) -> Probe {
    probe_version_within(bin, std::time::Duration::from_secs(3))
}

/// First line of `<bin> --version` (tries stderr too — some tools print there). PATH
/// resolution is checked first, so a hang or a crash never reads as "not found". stdin
/// is null and the probe is killed after `limit`: an engine that ignores `--version`
/// and waits for input must not hang doctor.
fn probe_version_within(bin: &str, limit: std::time::Duration) -> Probe {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::Instant;
    if bin.is_empty() || !crate::selfpath::runnable(bin) {
        return Probe::NotFound;
    }
    let mut cmd = Command::new(bin);
    cmd.arg("--version").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // own process group, so a timeout kills a wrapper script's children too
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    // PATH resolution passed above, so a spawn error (even ENOENT from a missing
    // `#!` interpreter) means "found but cannot run", not "not found"
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Probe::CantRun(e.to_string()),
    };
    // read the pipes on threads: a full pipe must not block the child, and a
    // grandchild holding a pipe open must not block us
    let reader = |pipe: Option<Box<dyn Read + Send>>| {
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        if let Some(mut p) = pipe {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = p.read_to_end(&mut buf);
                let _ = tx.send(buf);
            });
        }
        rx
    };
    let out_rx = reader(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err_rx = reader(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20))
            }
            _ => break None,
        }
    };
    let Some(status) = status else {
        let _ = Command::new("kill")
            .args(["-KILL", &format!("-{}", child.id())])
            .stderr(Stdio::null())
            .status();
        let _ = child.kill();
        let _ = child.wait();
        return Probe::NoOutput;
    };
    let grace = std::time::Duration::from_millis(500);
    let left = deadline.saturating_duration_since(Instant::now()).max(grace);
    let stdout = out_rx.recv_timeout(left).unwrap_or_default();
    let stderr = err_rx.recv_timeout(grace).unwrap_or_default();
    let text = if status.success() { &stdout } else { &stderr };
    String::from_utf8_lossy(text)
        .lines()
        .next()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .map(Probe::Version)
        .unwrap_or(Probe::NoOutput)
}

/// Does a Claude settings.json wire wta's status hooks? (looks for a `wta status
/// <state>` command in any hook event).
fn hooks_installed(path: &Path) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    let hooks = match v.get("hooks").and_then(|h| h.as_object()) {
        Some(h) => h,
        None => return false,
    };
    hooks.values().any(|arr| {
        arr.as_array().is_some_and(|groups| {
            groups.iter().any(|g| {
                g.get("hooks").and_then(|h| h.as_array()).is_some_and(|hs| {
                    hs.iter().any(|h| {
                        h.get("command")
                            .and_then(|c| c.as_str())
                            .is_some_and(|c| c.contains(" status ") && c.contains("wta"))
                    })
                })
            })
        })
    })
}

/// `wta doctor` — one-shot health check: confirm the fleet will run the agent /
/// version / tmux / git you think it will. Read-only; no changelog feed, no self-
/// update (mutating global binaries mid-fleet is a reproducibility hazard).
/// `cleanupPeriodDays` from a Claude Code settings.json body, if set.
fn cleanup_days(settings: &str) -> Option<u64> {
    serde_json::from_str::<serde_json::Value>(settings).ok()?.get("cleanupPeriodDays")?.as_u64()
}

/// Doctor info line on transcript retention. Informational only — any value is a
/// valid choice; agents idle longer than it just resume as a fresh session.
fn history_line(days: Option<u64>) -> String {
    let (d, src) = match days {
        Some(d) => (d, "cleanupPeriodDays"),
        None => (30, "cleanupPeriodDays not set → default"),
    };
    format!("{src} = {d} days — agents idle longer than that can't --continue; use `wta resume <task> --fresh`")
}

pub fn doctor() -> Result<()> {
    let ok = |b: bool| if b { "\u{2713}" } else { "\u{2717}" }; // ✓ / ✗
    println!("wta {}", env!("CARGO_PKG_VERSION"));

    println!("\ntools");
    match tmux::version() {
        Some(v) => {
            println!("  {} tmux — {v}  (server: {})", ok(true), tmux::server_label())
        }
        None => println!("  {} tmux — NOT FOUND (required)", ok(false)),
    }
    match probe_version("git") {
        Probe::Version(v) => println!("  {} git — {v}", ok(true)),
        Probe::NoOutput => println!("  {} git — found, no version output", ok(true)),
        Probe::NotFound => println!("  {} git — NOT FOUND (required)", ok(false)),
        Probe::CantRun(e) => println!("  {} git — found, cannot run: {e} (required)", ok(false)),
    }
    match probe_version("gh") {
        Probe::Version(v) => println!("  {} gh — {v}  (for `push --pr`)", ok(true)),
        Probe::NoOutput => println!("  {} gh — found, no version output  (for `push --pr`)", ok(true)),
        Probe::NotFound => println!("  \u{2013} gh — not found (optional; only `push --pr` needs it)"),
        Probe::CantRun(e) => println!("  {} gh — found, cannot run: {e}  (for `push --pr`)", ok(false)),
    }

    // Agent engines, per role — the whole point: which binary/version actually runs.
    println!("\nengines");
    let root = repo_root().ok();
    let base = agent_cmd();
    for role in ["worker", "reviewer"] {
        let rev_base = if role == "reviewer" {
            std::env::var("WTA_REVIEW_AGENT_CMD")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| base.clone())
        } else {
            base.clone()
        };
        let (cmd, _note) =
            crate::roles::resolve(role, None, None, None, &rev_base, root.as_deref());
        let bin = cmd.split_whitespace().next().unwrap_or("");
        match probe_version(bin) {
            Probe::Version(v) => println!("  {} {role}: {cmd}  →  {v}", ok(true)),
            Probe::NoOutput => {
                println!("  {} {role}: {cmd}  →  '{bin}' found, no version output", ok(true))
            }
            Probe::NotFound => println!("  {} {role}: {cmd}  →  '{bin}' NOT FOUND on PATH", ok(false)),
            Probe::CantRun(e) => {
                println!("  {} {role}: {cmd}  →  '{bin}' found, cannot run: {e}", ok(false))
            }
        }
    }

    // Claude hooks — optional (screen manifests cover other engines), but they make
    // Claude's needs-input instant instead of pane-inferred.
    println!("\nclaude hooks (optional — fast needs-input for claude)");
    let global_hooks = dirs::home_dir()
        .map(|h| hooks_installed(&h.join(".claude/settings.json")))
        .unwrap_or(false);
    println!("  {} global (~/.claude/settings.json)", ok(global_hooks));
    if let Some(r) = &root {
        let repo_hooks = hooks_installed(&r.join(".claude/settings.json"));
        println!("  {} this repo (.claude/settings.json)", ok(repo_hooks));
    }
    if !global_hooks {
        println!("  \u{2192} run `wta install-hooks --global` to enable (other engines use screen manifests anyway)");
    }
    // A hook that names a deleted binary (old Homebrew Cellar path, `cargo clean`ed
    // target/) fails with exit 127 on every turn, silently. Check each path exists.
    let mut hook_files: Vec<(PathBuf, &str)> = Vec::new();
    if let Some(h) = dirs::home_dir() {
        hook_files.push((h.join(".claude/settings.json"), "wta install-hooks --global"));
    }
    if let Some(r) = &root {
        hook_files.push((r.join(".claude/settings.json"), "wta install-hooks"));
        // the guard hook: a dead path there fails open, so Bash runs unguarded
        for w in list_managed_in(r).unwrap_or_default() {
            hook_files.push((w.path.join(".claude/settings.local.json"), "wta install-hooks"));
        }
    }
    for (_, d) in crate::account::list() {
        hook_files.push((d.join("settings.json"), "wta install-hooks --global"));
    }
    for (file, fix) in &hook_files {
        for bin in crate::selfpath::broken_hook_bins(file) {
            // install-hooks only replaces absolute paths; a bare or relative bin is
            // resolved by the hook's PATH / cwd, which install-hooks cannot judge
            let abs = Path::new(&bin).is_absolute() || bin.starts_with("~/") || bin.starts_with("$HOME/");
            let fix = if abs {
                format!("run `{fix}`")
            } else {
                format!("put `{bin}` on PATH, or run `{fix}` to add an absolute-path hook and remove the old one by hand")
            };
            println!(
                "  {} FAIL {}: hook runs {bin}, which is missing or not executable \u{2192} {fix}",
                ok(false),
                file.display()
            );
        }
    }

    // Claude Code deletes transcripts older than `cleanupPeriodDays` (default 30), and
    // then `wta resume` can no longer continue that agent's conversation.
    println!("\nclaude history (info)");
    let days = dirs::home_dir()
        .and_then(|h| std::fs::read_to_string(h.join(".claude/settings.json")).ok())
        .and_then(|s| cleanup_days(&s));
    println!("  \u{2013} {}", history_line(days));

    // Repo context.
    println!("\nrepo");
    match &root {
        Some(r) => {
            println!("  {} git repo: {}", ok(true), r.display());
            println!("  worktrees under: {}/", worktree_subdir());
            let present: Vec<String> =
                context_files().into_iter().filter(|f| r.join(f).exists()).collect();
            println!(
                "  context files present: {}",
                if present.is_empty() { "(none)".to_string() } else { present.join(", ") }
            );
            let has_verify = r.join(".wta/verify.sh").exists() || r.join(".wta/checks").is_dir();
            let vmark = if has_verify { "\u{2713}" } else { "\u{2013}" };
            println!("  {vmark} .wta verify suite (verify.sh / checks/)");
        }
        None => println!("  \u{2013} not inside a git repo (run from a repo for repo-specific checks)"),
    }

    // Config echo — the env that steers everything above.
    println!("\nconfig");
    println!(
        "  WTA_AGENT_CMD      = {}",
        std::env::var("WTA_AGENT_CMD").unwrap_or_else(|_| "claude (default)".into())
    );
    println!("  tmux server        = {}", tmux::server_label());
    if let Some(note) = tmux::keys_note() {
        println!("    note: {note}");
    }
    println!("  WTA_WORKTREE_DIR   = {}", worktree_subdir());
    let skip = std::env::var("WTA_SKIP_PERMISSIONS").map(|v| v != "0").unwrap_or(true);
    let skip_note = if skip { "--dangerously-skip-permissions" } else { "with prompts" };
    println!("  skip-permissions   = {skip} (claude runs {skip_note})");
    println!("  WTA_CONTEXT_FILES  = {}", context_files().join(" "));
    Ok(())
}

/// `wta detect <task>` — show how the screen-manifest classifier reads an agent's
/// pane right now (its resolved engine + the detected state), for debugging status
/// detection and authoring `~/.wta/detect/<engine>.json` overrides.
pub fn detect(task: &str) -> Result<()> {
    let repo = repo_id()?;
    let session = tmux::session_name(&repo, task);
    if !tmux::has_session(&session) {
        bail!("'{task}' has no live session (nothing to read)");
    }
    let engine = status::read_state(&repo, task).and_then(|s| s.engine);
    let text = tmux::capture(&session).unwrap_or_default();
    let detected = match crate::detect::classify(engine.as_deref(), &text) {
        Some(crate::detect::PaneState::Error) => "error (terminal — auth/quota; fail-closed)",
        Some(crate::detect::PaneState::NeedsInput) => "needs-input",
        Some(crate::detect::PaneState::Working) => "working",
        None => "no match (falls back to pane-hash: changed=working, else ready)",
    };
    println!("task:     {task}");
    println!("engine:   {}", engine.as_deref().unwrap_or("(unknown — generic rules only)"));
    println!("detected: {detected}");
    Ok(())
}

// ---- `wta wait` — block until agent(s) reach a state (scripting primitive) ----

/// The state a `wta wait` blocks on. Mapped from the hook-driven status file
/// (`waiting`/`needs_input`/`exited`) plus live tmux liveness, so a crashed agent
/// (stale `running` file, dead session) still resolves instead of hanging forever.
#[derive(Clone, Copy, PartialEq)]
pub enum WaitCond {
    /// hook wrote `waiting` — the agent finished its turn and is idle
    Idle,
    /// hook wrote `needs_input` — the agent is blocked on a question / permission
    NeedsInput,
    /// the tmux session is gone (or state `exited`) — the agent process ended
    Exited,
    /// any rest state: idle OR needs-input OR exited ("stopped working")
    Done,
}

impl WaitCond {
    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "idle" | "waiting" => Self::Idle,
            "needs-input" | "needs_input" => Self::NeedsInput,
            "exited" | "exit" | "gone" => Self::Exited,
            "done" => Self::Done,
            other => bail!("--until must be idle | needs-input | exited | done (got '{other}')"),
        })
    }
    fn wants_activity(self) -> bool {
        matches!(self, Self::Idle | Self::NeedsInput)
    }
}

/// The resolved runtime phase of an agent — unifying tmux liveness + the hook status
/// file + screen-manifest pane detection (the SAME signals the dashboard uses). This
/// is what makes `wta wait` agent-agnostic (idle/needs-input resolve for codex/gemini,
/// not just Claude) and fail-closed (a broken agent is `Error`, never a false idle).
#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Working,
    Idle,
    NeedsInput,
    Error,
    Exited,
}

fn agent_phase(repo: &str, task: &str) -> Phase {
    let session = tmux::session_name(repo, task);
    if !tmux::has_session(&session) {
        return Phase::Exited;
    }
    let st = status::read_state(repo, task);
    let hook = st.as_ref().map(|s| s.status.as_str()).unwrap_or("");
    if hook == "needs_input" {
        return Phase::NeedsInput; // Claude's Notification hook is authoritative
    }
    if hook == "exited" {
        return Phase::Exited;
    }
    // Screen manifest — agent-agnostic. Error wins (fail-closed), then needs-input, then working.
    let engine = st.as_ref().and_then(|s| s.engine.as_deref());
    let text = tmux::capture(&session).unwrap_or_default();
    match crate::detect::classify(engine, &text) {
        Some(crate::detect::PaneState::Error) => return Phase::Error,
        Some(crate::detect::PaneState::NeedsInput) => return Phase::NeedsInput,
        Some(crate::detect::PaneState::Working) => return Phase::Working,
        None => {}
    }
    // No manifest opinion. Trust a FRESH hook `waiting` — turn-bound: a `waiting` older
    // than the last delivered prompt is a stale prior-turn idle and does NOT count.
    let last_prompt = st.as_ref().map(|s| s.last_prompt_unix).unwrap_or(0);
    let updated = st.as_ref().map(|s| s.updated_unix).unwrap_or(0);
    if hook == "waiting" && updated >= last_prompt {
        return Phase::Idle;
    }
    // Stateless fallback for hookless engines: two captures a beat apart, unchanged = idle.
    if tmux::pane_is_idle(&session) {
        return Phase::Idle;
    }
    Phase::Working
}

/// True if `phase` satisfies `cond` (Error is handled separately — it fail-closes the wait).
fn cond_met(phase: Phase, cond: WaitCond) -> bool {
    match cond {
        WaitCond::Idle => phase == Phase::Idle,
        WaitCond::NeedsInput => phase == Phase::NeedsInput,
        WaitCond::Exited => phase == Phase::Exited,
        WaitCond::Done => matches!(phase, Phase::Idle | Phase::NeedsInput | Phase::Exited),
    }
}

/// A task that can NEVER reach `cond`: we're waiting for it to go idle / need-input but
/// its session already exited without getting there — prevents an infinite wait.
fn cond_deadend(phase: Phase, cond: WaitCond) -> bool {
    cond.wants_activity() && phase == Phase::Exited
}

/// `wta wait <task>... --until <cond>` — block in the foreground until the agent(s)
/// reach a state, from the same signals the dashboard uses (hook status + screen
/// manifests + tmux liveness; no daemon, no event bus). Exit codes are the point:
/// 0 met, 3 unknown task, 4 unreachable (exited before an activity state), 5 a
/// terminal error (fail-closed), 124 timed out — so shell scripts can branch.
pub fn wait(
    tasks: &[String],
    until: &str,
    any: bool,
    timeout: &str,
    poll: &str,
    quiet: bool,
) -> Result<()> {
    use std::io::{IsTerminal, Write};

    let cond = WaitCond::parse(until)?;
    let timeout_secs = if matches!(timeout.trim(), "0" | "0s") {
        0
    } else {
        crate::cron::parse_dur(timeout)?
    };
    let poll_secs = crate::cron::parse_dur(poll)?; // parse_dur rejects 0 → poll is always > 0

    // Existence guard: don't hang forever on a typo. Each task resolves to its repo
    // (from any directory); unknown or ambiguous names exit 3.
    let mut targets: Vec<(String, String)> = Vec::new();
    for t in tasks {
        match locate(t) {
            Ok(l) => targets.push((l.repo, l.task)),
            Err(e) => {
                eprintln!("wta wait: {e}");
                std::process::exit(3);
            }
        }
    }

    let show_progress = !quiet && std::io::stderr().is_terminal();
    let clear = |on: bool| {
        if on {
            eprint!("\r\x1b[K");
            let _ = std::io::stderr().flush();
        }
    };

    let start = std::time::Instant::now();
    let deadline = (timeout_secs > 0).then(|| start + std::time::Duration::from_secs(timeout_secs));

    loop {
        // Resolve every agent's phase ONCE per poll (each resolve does pane I/O), then
        // decide from the snapshot.
        let phases: Vec<Phase> = targets.iter().map(|(repo, t)| agent_phase(repo, t)).collect();

        // Fail-closed: an agent stuck on a terminal error (auth/quota) must abort the
        // wait — never let a scripted `wait && next` proceed on a broken step.
        if let Some(i) = phases.iter().position(|p| *p == Phase::Error) {
            clear(show_progress);
            eprintln!("wta wait: '{}' hit a terminal error (auth/quota) — aborting", tasks[i]);
            std::process::exit(5);
        }

        // Success.
        if any {
            if let Some(i) = phases.iter().position(|p| cond_met(*p, cond)) {
                clear(show_progress);
                println!("{}", tasks[i]); // the winner → stdout, so `$(wta wait a b c --any)` captures it
                return Ok(());
            }
        } else if phases.iter().all(|p| cond_met(*p, cond)) {
            clear(show_progress);
            if !quiet {
                eprintln!("wta wait: all {} agent(s) reached '{until}'", tasks.len());
            }
            return Ok(());
        }

        // Unreachable: for --any, only fail if EVERY task is a dead-end (none can still
        // reach it); for --all, one dead-end already makes "all" impossible.
        let deadend = if any {
            phases.iter().all(|p| cond_deadend(*p, cond))
        } else {
            phases.iter().any(|p| cond_deadend(*p, cond))
        };
        if deadend {
            clear(show_progress);
            eprintln!("wta wait: agent(s) exited before reaching '{until}'");
            std::process::exit(4);
        }

        if let Some(d) = deadline {
            if std::time::Instant::now() >= d {
                clear(show_progress);
                eprintln!("wta wait: timed out after {timeout} waiting for '{until}'");
                std::process::exit(124);
            }
        }

        if show_progress {
            let n = phases.iter().filter(|p| !cond_met(**p, cond)).count();
            eprint!(
                "\r\x1b[K… waiting for {n} agent(s) to reach '{until}' [{}s]",
                start.elapsed().as_secs()
            );
            let _ = std::io::stderr().flush();
        }
        std::thread::sleep(std::time::Duration::from_secs(poll_secs));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_version_times_out_and_tells_missing_from_silent() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, Instant};
        let d = std::env::temp_dir().join(format!("wta-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let script = |name: &str, body: &str| {
            let p = d.join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p.to_string_lossy().into_owned()
        };
        let script_raw = |name: &str, body: &str| {
            let p = d.join(name);
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p.to_string_lossy().into_owned()
        };
        let good = script("good", "echo 'good 1.2.3'");
        let silent = script("silent", "exit 0");
        // ignores --version and waits on a child that keeps the pipes open (stdin is
        // null, so `cat` ends at once); the child's pid goes to a file so we can check
        // the process-group kill reaps it too
        let pidf = d.join("hang.pid");
        let hang = script("hang", &format!("sleep 30 & echo $! > '{}'; cat; wait", pidf.display()));
        // a `#!` interpreter that does not exist: found on PATH, but cannot run
        let badsh = script_raw("badsh", "#!/no/such/interp\n");
        // generous for the quick ones: a fresh script's first exec can be slow (macOS
        // scans it) while the rest of the suite runs
        let lim = Duration::from_secs(10);
        assert_eq!(probe_version_within(&good, lim), Probe::Version("good 1.2.3".into()));
        assert_eq!(probe_version_within(&silent, lim), Probe::NoOutput);
        let t = Instant::now();
        // 2s: long enough for the fresh script to start its child (first exec is slow)
        assert_eq!(probe_version_within(&hang, Duration::from_secs(2)), Probe::NoOutput);
        assert!(t.elapsed() < Duration::from_secs(6), "probe must not hang: {:?}", t.elapsed());
        let pid = std::fs::read_to_string(&pidf).expect("hang script started its child").trim().to_string();
        let gone = (0..50).any(|_| {
            let alive = Command::new("kill").args(["-0", &pid]).stderr(std::process::Stdio::null()).status();
            if alive.is_ok_and(|s| s.success()) {
                std::thread::sleep(Duration::from_millis(20));
                false
            } else {
                true
            }
        });
        assert!(gone, "the timed-out probe's grandchild {pid} must be killed");
        assert!(matches!(probe_version_within(&badsh, lim), Probe::CantRun(_)));
        assert_eq!(probe_version_within(&d.join("nope").to_string_lossy(), lim), Probe::NotFound);
        assert_eq!(probe_version_within("wta-surely-not-on-path-xyz", lim), Probe::NotFound);
        assert_eq!(probe_version_within("", lim), Probe::NotFound);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Removes a scratch dir on drop, so a failed assert does not leave it in temp.
    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A scratch repo on `main` with one commit, plus a linked worktree on branch `feat`
    /// at the standard worktree path.
    fn scratch_repo(tag: &str) -> (Scratch, PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("wta-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let guard = Scratch(dir.clone());
        let wt = worktrees_dir(&dir).join("feat");
        let g = |args: &[&str]| run_git(args, Some(&dir)).unwrap();
        g(&["init", "-q", "-b", "main"]);
        g(&["-c", "commit.gpgsign=false", "-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "base"]);
        g(&["worktree", "add", "-q", "-b", "feat", &wt.to_string_lossy()]);
        (guard, dir, wt)
    }

    fn commit_all(wt: &Path, msg: &str) {
        let w = |args: &[&str]| run_git(args, Some(wt)).unwrap();
        w(&["add", "-A"]);
        w(&["-c", "commit.gpgsign=false", "-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "-m", msg]);
    }

    #[test]
    fn unsaved_work_flags_dirty_files_and_unmerged_commits() {
        let (_g, dir, wt) = scratch_repo("unsaved");
        // fresh branch at main, clean → nothing to lose
        assert_eq!(unsaved_work(&dir, &wt, "feat"), None);
        // untracked file → flagged
        std::fs::write(wt.join("x.txt"), "x").unwrap();
        let why = unsaved_work(&dir, &wt, "feat").unwrap();
        assert!(why.contains("1 uncommitted"), "{why}");
        // committed but on no other branch → flagged, names the branch
        commit_all(&wt, "work");
        let why = unsaved_work(&dir, &wt, "feat").unwrap();
        assert!(why.contains("1 commit(s) on branch 'feat' not on any other branch"), "{why}");
        assert!(!why.contains("uncommitted"), "{why}");
        // merged into main → safe again
        run_git(&["merge", "-q", "--ff-only", "feat"], Some(&dir)).unwrap();
        assert_eq!(unsaved_work(&dir, &wt, "feat"), None);
    }

    #[test]
    fn unsaved_work_safe_when_merged_and_base_deleted() {
        // review-x is based on x; x is landed into main and deleted → review-x's
        // commits that are in main are not "unsaved".
        let (_g, dir, wt) = scratch_repo("basegone");
        std::fs::write(wt.join("a.txt"), "a").unwrap();
        commit_all(&wt, "a");
        run_git(&["merge", "-q", "--ff-only", "feat"], Some(&dir)).unwrap();
        run_git(&["branch", "-q", "x", "feat"], Some(&dir)).unwrap();
        run_git(&["branch", "-q", "-D", "x"], Some(&dir)).unwrap();
        assert_eq!(unsaved_work(&dir, &wt, "feat"), None);
    }

    #[test]
    fn reviewer_busy_refuses_unsaved_work() {
        let (_g, dir, wt) = scratch_repo("revbusy");
        let repo = "wta-test-no-such-repo";
        // absent reviewer → free to (re)create
        assert_eq!(reviewer_busy(&dir, repo, "review-x"), None);
        // existing but clean → old behavior (clear it)
        assert_eq!(reviewer_busy(&dir, repo, "feat"), None);
        std::fs::write(wt.join("notes.md"), "review notes").unwrap();
        let why = reviewer_busy(&dir, repo, "feat").unwrap();
        assert!(why.contains("uncommitted"), "{why}");
        // committed reviewer work (clean worktree) is still refused
        commit_all(&wt, "notes");
        let why = reviewer_busy(&dir, repo, "feat").unwrap();
        assert!(why.contains("commit(s) on branch 'feat'"), "{why}");
    }

    #[test]
    fn remove_worktree_refuses_before_side_effects_then_force_removes() {
        let (_g, dir, wt) = scratch_repo("rmorder");
        let repo = "wta-test-no-such-repo";
        // teardown.sh drops a marker OUTSIDE the worktree when it runs
        let marker = dir.join("teardown-ran");
        std::fs::create_dir_all(dir.join(".wta")).unwrap();
        std::fs::write(dir.join(".wta/teardown.sh"), format!("touch '{}'\n", marker.display())).unwrap();
        std::fs::write(wt.join("wip.txt"), "wip").unwrap();

        let err = remove_worktree(repo, &dir, "feat", &wt, "feat", false, false).unwrap_err();
        assert!(err.to_string().contains("uncommitted"), "{err}");
        assert!(!marker.exists(), "teardown ran before the dirty check");
        assert!(wt.join("wip.txt").exists(), "worktree touched on a refused rm");

        let kept = remove_worktree(repo, &dir, "feat", &wt, "feat", true, false).unwrap();
        assert!(!kept);
        assert!(marker.exists(), "teardown did not run on force");
        assert!(!wt.exists(), "worktree not removed on force");
        assert!(run_git(&["show-ref", "--verify", "--quiet", "refs/heads/feat"], Some(&dir)).is_err());
    }

    #[test]
    fn remove_worktree_keep_branch_keeps_unmerged_branch() {
        let (_g, dir, wt) = scratch_repo("rmkeep");
        let repo = "wta-test-no-such-repo";
        std::fs::write(wt.join("a.txt"), "a").unwrap();
        commit_all(&wt, "a");
        // a plain non-forced rm refuses the unmerged branch
        assert!(remove_worktree(repo, &dir, "feat", &wt, "feat", false, false).is_err());
        assert!(wt.exists());
        // compare's keep-branch mode removes the worktree and keeps the branch
        let kept = remove_worktree(repo, &dir, "feat", &wt, "feat", false, true).unwrap();
        assert!(kept);
        assert!(!wt.exists());
        assert!(run_git(&["show-ref", "--verify", "--quiet", "refs/heads/feat"], Some(&dir)).is_ok());
    }

    #[test]
    fn dedupe_repos_prefers_live_then_fresh_then_smaller_id() {
        let soo = PathBuf::from("/repos/soo");
        let rust = PathBuf::from("/repos/rust");
        // two ids for /repos/soo: the live one (0 canonical, 1 live) must beat the dead
        // one (canonical, 0 live) — the running agent's group wins.
        let out = dedupe_repos_by_root(vec![
            ("dead".into(), soo.clone(), (0, 100, true)),
            ("live".into(), soo.clone(), (1, 50, false)),
            ("rustid".into(), rust.clone(), (1, 10, true)),
        ]);
        assert_eq!(out, vec![("rustid".into(), rust), ("live".into(), soo)]); // sorted by root path
    }

    #[test]
    fn dedupe_repos_tie_breaks_deterministically() {
        let r = PathBuf::from("/repos/x");
        // identical scores → smaller id wins, regardless of input order (no flicker)
        let a = dedupe_repos_by_root(vec![
            ("bbb".into(), r.clone(), (0, 0, false)),
            ("aaa".into(), r.clone(), (0, 0, false)),
        ]);
        let b = dedupe_repos_by_root(vec![
            ("aaa".into(), r.clone(), (0, 0, false)),
            ("bbb".into(), r.clone(), (0, 0, false)),
        ]);
        assert_eq!(a, vec![("aaa".into(), r.clone())]);
        assert_eq!(a, b);
    }

    #[test]
    fn doctor_reports_transcript_retention() {
        assert_eq!(cleanup_days(r#"{"cleanupPeriodDays": 60, "x": 1}"#), Some(60));
        assert_eq!(cleanup_days(r#"{"model": "opus"}"#), None);
        assert_eq!(cleanup_days("not json"), None);
        assert!(history_line(Some(60)).contains("= 60 days"));
        assert!(history_line(None).contains("default = 30 days"));
    }

    #[test]
    fn decisions_prompt_lists_transcripts_or_falls_back_to_diff() {
        let ts: Vec<PathBuf> = (0..7).map(|i| PathBuf::from(format!("/t/{i}.jsonl"))).collect();
        let p = decisions_prompt("main", &ts);
        assert!(p.contains("/t/0.jsonl") && p.contains("/t/4.jsonl"));
        assert!(!p.contains("/t/5.jsonl"), "caps the list at the 5 newest");
        for s in ["DECISIONS", "DROPPED", "UNASKED", "MISREAD", "git diff main...HEAD", "REVIEW: PASS"] {
            assert!(p.contains(s), "missing {s}");
        }
        let none = decisions_prompt("main", &[]);
        assert!(none.contains("No transcript") && none.contains("REVIEW: FAIL"));
    }

    #[test]
    fn sanitize_task_yields_valid_names() {
        assert_eq!(sanitize_task("my repo"), "my-repo");
        assert_eq!(sanitize_task("feature/api.v2"), "feature-api-v2");
        assert_eq!(sanitize_task("--weird--"), "weird");
        assert_eq!(sanitize_task("///"), "session");
        assert_eq!(sanitize_task("ok_name-1"), "ok_name-1");
    }

    #[test]
    fn adopt_candidates_finds_then_skips_taken() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner()); // sets HOME
        let base = std::env::temp_dir().join(format!("wta-adopt-{}", std::process::id()));
        let home = base.join("home");
        let repo = base.join("repo");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git").args(args).current_dir(&repo).output().unwrap();
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(repo.join("f"), "x").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "init"]);
        let root = std::fs::canonicalize(&repo).unwrap();

        // A Claude transcript for the repo root, at the encoded-path project dir.
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", &home);
        let enc: String = root
            .to_string_lossy()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let proj = home.join(".claude/projects").join(&enc);
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("s.jsonl"), "{\"type\":\"user\"}\n").unwrap();

        let cands = adopt_candidates(&root);
        assert_eq!(cands.len(), 1, "root session should be a candidate");
        assert_eq!(cands[0].label, "(repo root)");
        assert!(cands[0].sessions >= 1);
        assert_eq!(cands[0].dir, root);

        // Once adopted, it must not be offered again.
        adopt_core("mine", &root).unwrap();
        assert!(adopt_candidates(&root).is_empty(), "adopted dir should be skipped");

        match old_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn hooks_installed_matches_wta_status_command() {
        let dir = std::env::temp_dir().join(format!("wta-doctor-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wired = dir.join("wired.json");
        std::fs::write(
            &wired,
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"/opt/bin/wta status waiting"}]}]}}"#,
        )
        .unwrap();
        assert!(hooks_installed(&wired));

        let other = dir.join("other.json");
        std::fs::write(
            &other,
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"echo hi"}]}]}}"#,
        )
        .unwrap();
        assert!(!hooks_installed(&other));

        assert!(!hooks_installed(&dir.join("missing.json")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wait_cond_parse_accepts_aliases_and_rejects_junk() {
        assert!(WaitCond::parse("idle").is_ok());
        assert!(WaitCond::parse("waiting").is_ok());
        assert!(WaitCond::parse("needs-input").is_ok());
        assert!(WaitCond::parse("needs_input").is_ok());
        assert!(WaitCond::parse("exited").is_ok());
        assert!(WaitCond::parse("done").is_ok());
        assert!(WaitCond::parse("nonsense").is_err());
        assert!(WaitCond::parse("").is_err());
    }

    #[test]
    fn task_spec_parses_acceptance_criteria_and_final_summary() {
        let md = "# Add auth\n\n## Acceptance Criteria\n- [x] #1 login works\n- [ ] #2 logout works\n- [ ] #3 session persists\n\n## Plan\n- do it\n\n## Final Summary\n<!-- fill later -->\n";
        let s = parse_task_spec(md).unwrap();
        assert_eq!(s.total_ac, 3);
        assert_eq!(s.checked_ac, 1);
        assert_eq!(s.unchecked.len(), 2);
        assert!(!s.has_final_summary); // only an HTML comment → still empty

        // a written Final Summary counts
        let done = "## Acceptance Criteria\n- [x] #1 ok\n## Final Summary\nShipped it; tests green.\n";
        let s2 = parse_task_spec(done).unwrap();
        assert_eq!((s2.checked_ac, s2.total_ac), (1, 1));
        assert!(s2.has_final_summary);

        // no acceptance-criteria section → not a spec (never gates)
        assert!(parse_task_spec("# just notes\nsome text").is_none());
    }

    #[test]
    fn repo_of_worktree_matches_creation_repo_id() {
        // A linked worktree must resolve to its MAIN repo's id (not its own path, and
        // not the process cwd) — this is what makes dashboard resume hit the right session.
        let dir = std::env::temp_dir().join(format!("wta-row-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str], cwd: &std::path::Path| {
            std::process::Command::new("git").args(args).current_dir(cwd).output().unwrap();
        };
        git(&["init", "-q"], &dir);
        git(&["config", "user.email", "t@t"], &dir);
        git(&["config", "user.name", "t"], &dir);
        git(&["config", "commit.gpgsign", "false"], &dir);
        std::fs::write(dir.join("f"), "x").unwrap();
        git(&["add", "-A"], &dir);
        git(&["commit", "-qm", "init"], &dir);
        let wt = dir.join(".agents/task1");
        git(&["worktree", "add", "-q", "-b", "task1", wt.to_str().unwrap()], &dir);

        let main_id = repo_id_of(&dir);
        assert_eq!(main_root_of(&wt).map(|r| repo_id_of(&r)).as_deref(), Some(main_id.as_str()));
        // NOT the worktree's own id (the bug: deriving repo from the wrong path)
        assert_ne!(main_root_of(&wt).map(|r| repo_id_of(&r)), Some(repo_id_of(&wt)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worktree_include_matches_only_listed_ignored_files() {
        let dir = std::env::temp_dir().join(format!("wta-inc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git").args(args).current_dir(&dir).output().unwrap();
        };
        git(&["init", "-q"]);
        std::fs::write(dir.join(".gitignore"), ".env.local\nsecret.txt\n").unwrap();
        std::fs::write(dir.join(".env.local"), "x").unwrap();
        std::fs::write(dir.join("secret.txt"), "x").unwrap(); // ignored but NOT included
        std::fs::create_dir_all(dir.join(".wta")).unwrap();
        std::fs::write(dir.join(".wta/worktree-include"), "# seed\n.env.local\n").unwrap();

        let got = worktree_include_matches(&dir);
        assert!(got.contains(&".env.local".to_string()), "matched: {got:?}");
        assert!(!got.contains(&"secret.txt".to_string()), "should not seed unlisted ignored file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cond_met_maps_phase_to_condition() {
        assert!(cond_met(Phase::Idle, WaitCond::Idle));
        assert!(!cond_met(Phase::Working, WaitCond::Idle));
        assert!(cond_met(Phase::NeedsInput, WaitCond::NeedsInput));
        assert!(cond_met(Phase::Exited, WaitCond::Exited));
        // done = any clean rest state, but NOT working and NOT error
        for p in [Phase::Idle, Phase::NeedsInput, Phase::Exited] {
            assert!(cond_met(p, WaitCond::Done));
        }
        assert!(!cond_met(Phase::Working, WaitCond::Done));
        assert!(!cond_met(Phase::Error, WaitCond::Done)); // error fail-closes, never "done"
        // dead-end only for activity conditions when the session exited
        assert!(cond_deadend(Phase::Exited, WaitCond::Idle));
        assert!(!cond_deadend(Phase::Exited, WaitCond::Exited));
    }

    #[test]
    fn wait_cond_activity_flag() {
        assert!(WaitCond::parse("idle").unwrap().wants_activity());
        assert!(WaitCond::parse("needs-input").unwrap().wants_activity());
        assert!(!WaitCond::parse("exited").unwrap().wants_activity());
        assert!(!WaitCond::parse("done").unwrap().wants_activity());
    }

    #[test]
    fn task_validation_rejects_unsafe_names() {
        for ok in ["good_1", "feature-x", "a1"] {
            assert!(validate_task(ok).is_ok(), "{ok} should be valid");
        }
        for bad in ["a/b", "v1.2", "../evil", "-flag", "", "has space", "a\\b", "order"] {
            assert!(validate_task(bad).is_err(), "{bad:?} should be rejected");
        }
        assert!(validate_task(&"x".repeat(65)).is_err());
    }

    #[test]
    fn agent_argv_tokenizes_multiword_command() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("WTA_AGENT_CMD", "claude --model haiku");
        std::env::remove_var("WTA_SKIP_PERMISSIONS"); // default
        let (prog, extra) = agent_argv("repo", "task", 0, &Launch::from_env(), &[]);
        assert_eq!(prog, "env");
        // the command must be split into separate argv elements, not one string
        assert!(extra.contains(&"claude".to_string()));
        assert!(extra.contains(&"--model".to_string()));
        assert!(extra.contains(&"haiku".to_string()));
        assert!(!extra.iter().any(|s| s == "claude --model haiku"));
        // permission bypass is ON BY DEFAULT for claude
        assert!(extra.contains(&"--dangerously-skip-permissions".to_string()));
        // ...and OFF with WTA_SKIP_PERMISSIONS=0 (`--safe`)
        std::env::set_var("WTA_SKIP_PERMISSIONS", "0");
        let (_, safe) = agent_argv("repo", "task", 0, &Launch::from_env(), &[]);
        std::env::remove_var("WTA_SKIP_PERMISSIONS");
        std::env::remove_var("WTA_AGENT_CMD");
        assert!(!safe.contains(&"--dangerously-skip-permissions".to_string()));
    }

    /// Serializes the tests that set WTA_AGENT_CMD / WTA_SKIP_PERMISSIONS.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn toks(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn resume_args_depend_on_engine() {
        assert_eq!(resume_args_for("claude", None), Some(toks("--continue")));
        assert_eq!(resume_args_for("/usr/local/bin/claude", None), Some(toks("--continue")));
        assert_eq!(resume_args_for("codex", None), Some(toks("resume --last")));
        assert_eq!(resume_args_for("/opt/bin/codex", None), Some(toks("resume --last")));
        // unknown engine: no resume flag → start fresh
        assert_eq!(resume_args_for("gemini", None), None);
        assert_eq!(resume_args_for("", None), None);
        // WTA_AGENT_RESUME_ARGS wins for every engine (empty = relaunch bare)
        assert_eq!(resume_args_for("gemini", Some("--resume latest")), Some(toks("--resume latest")));
        assert_eq!(resume_args_for("claude", Some("")), Some(vec![]));
    }

    #[test]
    fn launch_argv_orders_cmd_bypass_tail() {
        let l = Launch { cmd: toks("claude --model opus --effort high"), skip_perms: true };
        assert_eq!(
            l.argv(&toks("--continue")),
            toks("claude --model opus --effort high --dangerously-skip-permissions --continue")
        );
        // --safe: no bypass
        let l = Launch { cmd: toks("claude --model opus"), skip_perms: false };
        assert_eq!(l.argv(&toks("--continue")), toks("claude --model opus --continue"));
        // codex never gets the claude-only bypass flag; resume is a subcommand
        let l = Launch { cmd: toks("codex -m o3"), skip_perms: true };
        assert_eq!(l.argv(&resume_args_for(l.prog(), None).unwrap()), toks("codex -m o3 resume --last"));
    }

    #[test]
    fn launch_uses_saved_command_and_safe_flag() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("WTA_AGENT_CMD"); // global default: plain claude
        std::env::remove_var("WTA_SKIP_PERMISSIONS"); // global default: bypass on
        let st = status::AgentState {
            agent_cmd: Some(toks("codex -m o3")),
            skip_permissions: Some(false),
            ..Default::default()
        };
        let l = Launch::for_agent(Some(&st));
        assert_eq!(l, Launch { cmd: toks("codex -m o3"), skip_perms: false });
        let st = status::AgentState {
            agent_cmd: Some(toks("claude --model opus")),
            skip_permissions: Some(false),
            ..Default::default()
        };
        // a --safe opus agent resumes as --safe opus, not the global default
        assert_eq!(Launch::for_agent(Some(&st)).argv(&toks("--continue")), toks("claude --model opus --continue"));
    }

    #[test]
    fn old_state_without_launch_fields_uses_env() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // an old state file (no agent_cmd / skip_permissions) still loads...
        let st: status::AgentState =
            serde_json::from_str(r#"{"task":"t","status":"exited","cwd":"/x","updated_unix":1,"engine":"claude"}"#).unwrap();
        assert!(st.agent_cmd.is_none() && st.skip_permissions.is_none());
        // ...and resumes the way it did before: the global command + env bypass
        std::env::remove_var("WTA_AGENT_CMD");
        std::env::remove_var("WTA_SKIP_PERMISSIONS");
        let l = Launch::for_agent(Some(&st));
        assert_eq!(l, Launch { cmd: toks("claude"), skip_perms: true });
        assert_eq!(Launch::for_agent(None), l);
    }

    #[test]
    fn resume_tail_keeps_old_default_for_legacy_and_wrapped_claude() {
        // old state (no saved command): `--continue` for any engine, as before
        assert_eq!(resume_tail_for(&toks("my-agent.sh"), false, None), Some(toks("--continue")));
        assert_eq!(resume_tail_for(&toks("codex"), false, None), Some(toks("--continue")));
        // saved commands use the per-engine table
        assert_eq!(resume_tail_for(&toks("codex -m o3"), true, None), Some(toks("resume --last")));
        assert_eq!(resume_tail_for(&toks("gemini"), true, None), None);
        // Claude behind a wrapper still continues
        assert_eq!(resume_tail_for(&toks("npx @anthropic-ai/claude-code"), true, None), Some(toks("--continue")));
        assert_eq!(resume_tail_for(&toks("env FOO=1 claude"), true, None), Some(toks("--continue")));
        // WTA_AGENT_RESUME_ARGS still wins
        assert_eq!(resume_tail_for(&toks("my-agent.sh"), false, Some("-r")), Some(toks("-r")));
        assert_eq!(resume_tail_for(&toks("gemini"), true, Some("")), Some(vec![]));
    }

    #[test]
    fn recreate_carries_over_account_tags_pin_parent() {
        let prev = status::AgentState {
            account: Some("work".into()),
            tags: vec!["api".into()],
            pinned: true,
            parent: Some("lead".into()),
            sleeping: true,
            ..Default::default()
        };
        let mut s = status::AgentState { task: "t".into(), ..Default::default() };
        carry_over(&prev, &mut s);
        assert_eq!(s.account.as_deref(), Some("work"));
        assert_eq!(s.tags, vec!["api".to_string()]);
        assert!(s.pinned);
        assert_eq!(s.parent.as_deref(), Some("lead"));
        assert!(!s.sleeping, "a recreated agent starts awake");
        // the default account is no account
        let prev = status::AgentState { account: Some("default".into()), ..Default::default() };
        carry_over(&prev, &mut s);
        assert_eq!(s.account, None);
    }

    #[test]
    fn recreate_keeps_saved_launch_and_safe() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("WTA_AGENT_CMD", "claude");
        std::env::remove_var("WTA_SKIP_PERMISSIONS");
        let prev = status::AgentState {
            agent_cmd: Some(toks("claude --model opus")),
            skip_permissions: Some(false),
            ..Default::default()
        };
        let l = launch_for(Some(&prev));
        assert_eq!(l.cmd, toks("claude --model opus"));
        assert!(!l.skip_perms, "a --safe agent stays safe when recreated");
        assert!(!l.argv(&[]).contains(&"--dangerously-skip-permissions".to_string()));
        // old state without a saved launch, and a fresh agent: the env's
        let l = launch_for(Some(&status::AgentState::default()));
        assert_eq!((l.cmd, l.skip_perms), (toks("claude"), true));
        let l = launch_for(None);
        assert_eq!((l.cmd, l.skip_perms), (toks("claude"), true));
        std::env::remove_var("WTA_AGENT_CMD");
    }

    #[test]
    fn env_safe_overrides_saved_bypass() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let st = status::AgentState { agent_cmd: Some(toks("claude")), skip_permissions: Some(true), ..Default::default() };
        std::env::set_var("WTA_SKIP_PERMISSIONS", "0");
        assert!(!Launch::for_agent(Some(&st)).skip_perms, "global opt-out makes resumes safe");
        std::env::remove_var("WTA_SKIP_PERMISSIONS");
        assert!(Launch::for_agent(Some(&st)).skip_perms);
    }

    #[test]
    fn saved_launch_round_trips_through_state() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("wta-launch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        status::TEST_WTA_DIR.with(|d| *d.borrow_mut() = Some(dir.clone()));
        std::env::remove_var("WTA_AGENT_CMD");
        std::env::remove_var("WTA_SKIP_PERMISSIONS");
        std::env::remove_var("WTA_AGENT_RESUME_ARGS");
        let (repo, task) = ("deadbeef", "t1");
        status::update(repo, task, |s| {
            s.agent_cmd = Some(toks("codex -m o3"));
            s.skip_permissions = Some(false);
        })
        .unwrap();
        assert!(dir.join("state").join(repo).join("t1.json").exists());
        // a hook write over it keeps both fields
        status::record(repo, task, "exited", "/x").unwrap();
        let st = status::read_state(repo, task).unwrap();
        assert_eq!(st.agent_cmd, Some(toks("codex -m o3")));
        assert_eq!(st.skip_permissions, Some(false));
        let l = Launch::for_agent(Some(&st));
        assert_eq!(l, Launch { cmd: toks("codex -m o3"), skip_perms: false });
        assert_eq!(resume_tail(Some(&st), &l), Some(toks("resume --last")));
        assert_eq!(resume_note(repo, task, false), None);
        // an engine with no resume flag gets a note
        status::update(repo, task, |s| s.agent_cmd = Some(toks("gemini"))).unwrap();
        assert!(resume_note(repo, task, false).unwrap().contains("'gemini'"));
        assert_eq!(resume_note(repo, task, true), None);
        status::TEST_WTA_DIR.with(|d| *d.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_dir_prefers_adopted_cwd_then_worktree() {
        let dir = std::env::temp_dir().join(format!("wta-resdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("repo");
        let l = Located { repo: "deadbeef".into(), root: root.clone(), wt: dir.join("cwd"), task: "t".into() };
        let mut st = status::AgentState { cwd: dir.join("adopted").to_string_lossy().into(), ..Default::default() };
        // no worktree dir: what locate found
        assert_eq!(resume_dir(&l, None), dir.join("cwd"));
        std::fs::create_dir_all(worktrees_dir(&root).join("t")).unwrap();
        assert_eq!(resume_dir(&l, Some(&st)), worktrees_dir(&root).join("t"));
        st.adopted = true;
        assert_eq!(resume_dir(&l, Some(&st)), dir.join("adopted"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_unknown_name_says_no_such_agent() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("wta-resunk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        status::TEST_WTA_DIR.with(|d| *d.borrow_mut() = Some(dir.clone()));
        let old_sock = std::env::var_os("WTA_TMUX_SOCKET");
        std::env::set_var("WTA_TMUX_SOCKET", format!("wta-test-{}", std::process::id()));
        let e = resume("nope-wta-test-xyz", false).unwrap_err().to_string();
        assert!(e.contains("no such agent"), "{e}");
        match old_sock {
            Some(v) => std::env::set_var("WTA_TMUX_SOCKET", v),
            None => std::env::remove_var("WTA_TMUX_SOCKET"),
        }
        status::TEST_WTA_DIR.with(|d| *d.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_target_resolves_from_outside_any_repo() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Restore the process cwd even if an assert fails.
        struct Cwd(PathBuf);
        impl Drop for Cwd {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.0);
            }
        }
        let dir = std::env::temp_dir().join(format!("wta-resout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("repo");
        let outside = dir.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        status::TEST_WTA_DIR.with(|d| *d.borrow_mut() = Some(dir.join("wta")));
        let old_sock = std::env::var_os("WTA_TMUX_SOCKET");
        std::env::set_var("WTA_TMUX_SOCKET", format!("wta-test-{}", std::process::id()));
        std::process::Command::new("git").args(["init", "-q"]).current_dir(&root).output().unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let wt = worktrees_dir(&root).join("t-out");
        std::fs::create_dir_all(&wt).unwrap();
        let repo = repo_id_of(&root);
        status::record(&repo, "t-out", "exited", &wt.to_string_lossy()).unwrap();
        let guard = Cwd(std::env::current_dir().unwrap());
        std::env::set_current_dir(&outside).unwrap();
        assert!(repo_root().is_err(), "test cwd must be outside any git repo");
        // the old bare-name path bailed here with "not inside a git repo"
        let l = locate("t-out").expect("agent found from a non-repo dir");
        assert_eq!((l.repo.as_str(), l.task.as_str()), (repo.as_str(), "t-out"));
        assert_eq!(resume_dir(&l, status::read_state(&l.repo, &l.task).as_ref()), wt);
        drop(guard);
        match old_sock {
            Some(v) => std::env::set_var("WTA_TMUX_SOCKET", v),
            None => std::env::remove_var("WTA_TMUX_SOCKET"),
        }
        status::TEST_WTA_DIR.with(|d| *d.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn leftover_branch_only_without_an_agent_here() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("wta-leftover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("repo");
        std::fs::create_dir_all(&root).unwrap();
        status::TEST_WTA_DIR.with(|d| *d.borrow_mut() = Some(dir.join("wta")));
        let old_sock = std::env::var_os("WTA_TMUX_SOCKET");
        std::env::set_var("WTA_TMUX_SOCKET", format!("wta-test-{}", std::process::id()));
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(["-c", "user.email=t@t", "-c", "user.name=t", "-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(&root)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
        };
        git(&["init", "-q"]);
        std::fs::write(root.join("f"), "x").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "init"]);
        // no branch: nothing (cross-repo lookup takes over)
        assert!(leftover_branch(&root, "y").is_none());
        git(&["branch", &branch_name("y")]);
        let l = leftover_branch(&root, "y").expect("local branch");
        assert_eq!((l.repo.as_str(), l.task.as_str()), (repo_id_of(&root).as_str(), "y"));
        // an agent of that name here wins over the bare branch
        status::record(&repo_id_of(&root), "y", "exited", &root.to_string_lossy()).unwrap();
        assert!(leftover_branch(&root, "y").is_none());
        match old_sock {
            Some(v) => std::env::set_var("WTA_TMUX_SOCKET", v),
            None => std::env::remove_var("WTA_TMUX_SOCKET"),
        }
        status::TEST_WTA_DIR.with(|d| *d.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn edit_distance_counts_single_edits() {
        assert_eq!(edit_distance("", ""), 0);
        assert_eq!(edit_distance("auth", "auth"), 0);
        assert_eq!(edit_distance("auth", "atuh"), 2);
        assert_eq!(edit_distance("auth", "aut"), 1);
        assert_eq!(edit_distance("auth", "oauth"), 1);
        assert_eq!(edit_distance("kitten", "sitting"), 3);
    }

    #[test]
    fn unknown_names_never_create_state() {
        let dir = std::env::temp_dir().join(format!("wta-unknown-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        status::TEST_WTA_DIR.with(|d| *d.borrow_mut() = Some(dir.clone()));
        let repo = "deadbeef";
        let task = "nope-wta-test";
        let e = stop_session(repo, task).unwrap_err().to_string();
        assert!(e.contains("no such agent"), "{e}");
        let e = rm_in(repo, &dir.join("repo"), task, false).unwrap_err().to_string();
        assert!(e.contains("no such agent"), "{e}");
        assert!(!dir.join("state").join(repo).join(format!("{task}.json")).exists());
        let e = locate("nope-wta-test-xyz").err().map(|e| e.to_string()).unwrap_or_default();
        assert!(e.contains("no such agent"), "{e}");
        status::TEST_WTA_DIR.with(|d| *d.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ambiguous_labels_use_repo_id_for_same_dir_names() {
        let found = vec![
            ("aaaa".to_string(), PathBuf::from("/w/api")),
            ("bbbb".to_string(), PathBuf::from("/o/api")),
            ("cccc".to_string(), PathBuf::from("/o/web")),
        ];
        assert_eq!(ambiguous_labels(&found, "x"), vec!["aaaa/x", "bbbb/x", "web/x"]);
        assert_eq!(task_of("api/x"), "x");
        assert_eq!(task_of("x"), "x");
    }

    #[test]
    fn did_you_mean_suggests_close_names_only() {
        let names: Vec<String> = ["auth-fix", "billing", "api", "docs"].iter().map(|s| s.to_string()).collect();
        assert_eq!(did_you_mean("auth-fx", &names).as_deref(), Some("auth-fix"));
        assert_eq!(did_you_mean("biling", &names).as_deref(), Some("billing"));
        assert_eq!(did_you_mean("auth", &names).as_deref(), Some("auth-fix")); // prefix
        assert_eq!(did_you_mean("apj", &names).as_deref(), Some("api"));
        assert_eq!(did_you_mean("zzz", &names), None);
        assert_eq!(did_you_mean("totally-other", &names), None);
        assert_eq!(did_you_mean("x", &[]), None);
    }
}
