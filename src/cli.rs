use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "wta",
    version,
    about = "worktree task agents — a harness for parallel AI coding agents"
)]
pub struct Cli {
    /// tmux server: "wta" (default, isolated socket) or "default" (your own tmux)
    #[arg(long, global = true)]
    pub server: Option<String>,

    #[command(subcommand)]
    pub cmd: Option<Command>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Create a worktree + branch, copy local context, start the agent in a tmux session
    New {
        task: String,
        /// Base the agent's branch on an existing branch (default: HEAD)
        #[arg(long)]
        base: Option<String>,
        /// Shared-branch workflow: branch off <target> AND make it the land/PR target,
        /// so several agents can each work isolated then converge on it (`wta land`).
        #[arg(long, conflicts_with = "base")]
        into: Option<String>,
        /// Run the agent with no permission prompts (default; claude --dangerously-skip-permissions)
        #[arg(long)]
        yolo: bool,
        /// Keep permission prompts ON for this agent (opt out of the default skip)
        #[arg(long)]
        safe: bool,
        /// Model for this agent (claude --model), e.g. opus-4.8, sonnet-5, haiku-4.5
        #[arg(long)]
        model: Option<String>,
        /// Reasoning effort (claude --effort): low | medium | high | xhigh | max
        #[arg(long)]
        effort: Option<String>,
        /// Role to spawn as — picks that role's engine/model/effort from ~/.wta/roles.json
        /// (built-ins: architect, backend, frontend, reviewer, tester; default: worker)
        #[arg(long)]
        role: Option<String>,
        /// Claude account to run on (see `wta account`); default: your normal ~/.claude
        #[arg(long)]
        account: Option<String>,
        /// Tags for the new agent, e.g. --tag api --tag urgent
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// Everything after `--` is passed to the agent command (default: claude)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        agent_args: Vec<String>,
    },
    /// Clone a repo, then start an agent in it (asks for the name, like `new`)
    Clone {
        /// git URL, or GitHub `owner/repo`
        url: String,
        /// folder to clone into (default: `<clone_dir>/<repo>`, else next to the repo you are in, else here)
        dir: Option<String>,
        /// name of the agent to start (asked for when omitted; empty = clone only)
        #[arg(long, short)]
        task: Option<String>,
        /// Everything after `--` is passed to the agent command (default: claude)
        #[arg(last = true)]
        agent_args: Vec<String>,
    },
    /// Register an EXISTING dir (an outside Claude session) as an agent under its repo,
    /// grouped with your others — continue it inside wta later with Enter / `wta resume`
    Adopt {
        /// name for the adopted agent
        task: String,
        /// the directory to adopt (default: the current directory)
        #[arg(long)]
        dir: Option<String>,
    },
    /// List wta-managed agents (worktrees) with diffstat vs the base branch
    Ls {
        /// emit a stable JSON fleet snapshot (for scripts / CI / an agent)
        #[arg(long)]
        json: bool,
    },
    /// Token usage + estimated $ per agent (from Claude Code transcripts)
    Cost {
        /// a single agent (default: all agents in this repo, with a total)
        task: Option<String>,
        /// spend-over-time: a burn sparkline + model timeline per agent (compare side by side)
        #[arg(long)]
        chart: bool,
        /// chart dollars instead of tokens (Y-axis in estimated $)
        #[arg(long)]
        usd: bool,
        /// chart the cumulative running total instead of the per-bucket rate
        #[arg(long)]
        cumulative: bool,
        /// dump the per-message time series (ts, tokens, $, model) as JSON for analysis
        #[arg(long)]
        json: bool,
    },
    /// Preview which agent branches merge cleanly vs each other + base (no files touched)
    Matrix {
        /// emit the conflict graph as JSON
        #[arg(long)]
        json: bool,
    },
    /// Spawn N agents on the SAME prompt (names <name>-1..N); compare with `matrix`, merge the winner
    Fanout {
        /// name prefix for the agents (creates <name>-1 .. <name>-N)
        name: String,
        /// how many agents to spawn
        #[arg(short = 'n', long, default_value_t = 3)]
        count: u32,
        /// base the agents' branches on an existing branch (default: HEAD)
        #[arg(long)]
        base: Option<String>,
        /// shared-branch workflow: branch off <target> and make it the land/PR target
        #[arg(long, conflicts_with = "base")]
        into: Option<String>,
        /// run agents with no permission prompts (default; claude --dangerously-skip-permissions)
        #[arg(long)]
        yolo: bool,
        /// keep permission prompts ON (opt out of the default skip)
        #[arg(long)]
        safe: bool,
        /// model for every agent (claude --model), e.g. opus-4.8, sonnet-5
        #[arg(long)]
        model: Option<String>,
        /// reasoning effort (claude --effort): low | medium | high | xhigh | max
        #[arg(long)]
        effort: Option<String>,
        /// role for every agent — picks that role's engine/model/effort (default: worker)
        #[arg(long)]
        role: Option<String>,
        /// everything after `--` is passed to each agent (e.g. the prompt)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        agent_args: Vec<String>,
    },
    /// Attach to an agent's tmux session in the foreground (Ctrl-q to detach)
    Attach { task: String },
    /// Open the agent's worktree in your editor ($WTA_OPEN_CMD or $EDITOR, e.g. nvim, code)
    Open { task: String },
    /// Spawn an independent reviewer agent on <builder>'s branch (maker/checker)
    Review {
        /// the agent whose work to review
        builder: String,
        /// agent CLI for the reviewer (default: $WTA_REVIEW_AGENT_CMD or $WTA_AGENT_CMD)
        #[arg(long)]
        by: Option<String>,
        /// model for the reviewer (claude --model), e.g. sonnet-5, haiku-4.5
        #[arg(long)]
        model: Option<String>,
        /// reasoning effort (claude --effort): low | medium | high | xhigh | max
        #[arg(long)]
        effort: Option<String>,
        /// audit the builder's DECISIONS from its transcript + diff: choices made,
        /// work dropped, changes nobody asked for, and misread requests
        #[arg(long)]
        decisions: bool,
        /// discard an existing review-<builder> agent even if it is running or has
        /// uncommitted work
        #[arg(long)]
        replace: bool,
    },
    ///Show (or scaffold) an agent's checkable spec `.wta/task.md` (acceptance criteria + Final Summary)
    Task {
        /// the agent (omit to use the current worktree — an agent can run it on itself)
        task: Option<String>,
        /// scaffold a `.wta/task.md` template if absent
        #[arg(long)]
        new: bool,
        /// emit JSON
        #[arg(long)]
        json: bool,
    },
    /// Scaffold `.wta/` convention stubs (verify.sh, setup.sh, teardown.sh)
    Init,
    /// Show the resolved agent command per role (model/effort from config + flags)
    Roles,
    /// Watch the fleet and escalate stuck / needs-input / crashed agents (read-only unless --failover)
    Supervise {
        /// only this repo (default: watch every repo you have agents in)
        #[arg(long)]
        here: bool,
        /// seconds between checks
        #[arg(long, default_value_t = 15)]
        interval: u64,
        /// flag an agent that's been idle with no new changes this long (seconds) as stuck
        #[arg(long, default_value_t = 300)]
        stuck_secs: u64,
        /// ACT (opt-in): when an agent hits its Claude usage limit, move it to the
        /// account with the most room left (`wta account`) and tell it to continue
        #[arg(long)]
        failover: bool,
    },
    /// Show or edit an agent's tags: `wta tag <task> api +urgent -old` (no edits = print)
    Tag {
        task: String,
        /// tags to add (`x` / `+x`) or remove (`-x`)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        edits: Vec<String>,
    },
    /// Pin an agent to the top of its repo group in the dashboard (`--off` unpins)
    Pin {
        task: String,
        #[arg(long)]
        off: bool,
    },
    /// Rank a fanout group (checks, acceptance criteria, diff, tokens); `--keep` the best
    Compare {
        /// the group: the name you gave `wta fanout` (or a parent agent's name)
        group: String,
        /// run .wta/verify.sh in each member first
        #[arg(long)]
        verify: bool,
        /// keep this member and remove the others (agents with uncommitted work or unmerged commits are kept)
        #[arg(long)]
        keep: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Search every agent's conversation for text (newest first)
    Search {
        /// text to find (case-insensitive)
        #[arg(required = true)]
        query: Vec<String>,
        /// only this repo's agents
        #[arg(long)]
        here: bool,
        /// how many hits to show
        #[arg(short = 'n', long, default_value_t = 30)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Tokens used in the last 5h / 7d per Claude account (all sessions on the account)
    Usage,
    /// Run agents on more than one Claude account: add, list, move an agent
    Account {
        #[command(subcommand)]
        action: AccountAction,
    },
    /// Migrate <from>'s context into a NEW agent: branch off it + seed a handoff note
    Handoff {
        /// the agent to hand off FROM (its committed work is carried over)
        from: String,
        /// the new agent's task name
        new: String,
        /// initial prompt for the new agent (everything after the names)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        prompt: Vec<String>,
    },
    /// Re-prompt an agent with `.wta/verify.sh` output until it passes (or a guard trips)
    Loop {
        /// the agent to drive
        task: String,
        /// guard: give up after this many fix attempts
        #[arg(long, default_value_t = 6)]
        max: u32,
        /// guard: stop if the agent's diff is unchanged this many attempts running (0 = off)
        #[arg(long = "no-progress", default_value_t = 2)]
        no_progress: u32,
        /// guard: overall wall-clock budget in seconds (0 = no limit)
        #[arg(long, default_value_t = 0)]
        timeout: u64,
        /// optional kickoff prompt sent before the first verify (everything after the task)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        prompt: Vec<String>,
    },
    /// Lock a command into a permanent regression check every future agent must pass
    Lock {
        /// name of the check (letters/digits/-/_); omit together with --list
        name: Option<String>,
        /// list the repo's locked checks instead of adding one
        #[arg(long)]
        list: bool,
        /// record which agent this check came from (in the check header)
        #[arg(long)]
        from: Option<String>,
        /// a note recorded in the check header
        #[arg(long)]
        note: Option<String>,
        /// the command that must pass (everything after --)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Remove a locked check added by `wta lock`
    Unlock { name: String },
    /// Scheduled agent dispatch — routines that fire `wta new` on a cadence (work while you sleep)
    Cron {
        #[command(subcommand)]
        action: CronAction,
    },
    /// Send a one-line note into another agent's pane (agents can call this too)
    Send {
        /// the agent to message
        task: String,
        /// report delivery as JSON `{task, submitted}` (put --json before the message)
        #[arg(long)]
        json: bool,
        /// the message (everything after the task name)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        message: Vec<String>,
    },
    /// Shared coordination board: `wta board` prints it, `wta board "<claim>"` appends
    Board {
        /// a claim to append (omit to print the board)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        entry: Vec<String>,
    },
    /// One-shot health check: resolved engine/version per role, tmux/git, hooks, config
    Doctor,
    /// Opt-in safety: block destructive commands (force-push, rm -rf, reset --hard) in each agent
    Guard {
        #[command(subcommand)]
        action: Option<GuardAction>,
    },
    /// PreToolUse hook target — reads a tool call on stdin, exits 2 to block (internal)
    #[command(hide = true)]
    GuardCheck,
    /// Show how the screen-manifest classifier reads an agent's pane (engine + detected state)
    Detect { task: String },
    /// Block until agent(s) reach a state — for scripting A-then-B (idle/needs-input/exited/done)
    Wait {
        /// one or more agents in the current repo
        #[arg(required = true)]
        tasks: Vec<String>,
        /// condition to wait for: idle | needs-input | exited | done
        #[arg(long, default_value = "done")]
        until: String,
        /// return as soon as ANY listed agent meets it (default: wait for ALL); prints the winner
        #[arg(long)]
        any: bool,
        /// give up after this long, e.g. 30m, 2h (0 = no limit)
        #[arg(long, default_value = "0")]
        timeout: String,
        /// how often to poll, e.g. 1s, 5s (bare number = seconds)
        #[arg(long, default_value = "1s")]
        poll: String,
        /// suppress the progress line on stderr
        #[arg(long)]
        quiet: bool,
    },
    /// vim-style copy mode over an agent's conversation: scroll, search, select lines,
    /// yank to the clipboard — keyboard only, and independent of how the agent draws
    /// (reads its transcript when wta knows the format, else the tmux scrollback)
    Copy {
        task: Option<String>,
        /// resolve the agent from its tmux session name instead (used by the Alt-y popup)
        #[arg(long)]
        session: Option<String>,
    },
    /// Jump the current tmux client to another live agent (bound to Alt-]/Alt-[/Alt-o
    /// while attached; not meant to be run by hand)
    #[command(hide = true)]
    Switch {
        #[arg(short = 'c', long)]
        client: String,
        #[arg(short = 's', long)]
        session: String,
        /// next | prev | last
        #[arg(short = 'd', long)]
        dir: String,
    },
    /// Show or change global settings in ~/.wta/config.json (also editable in the dash: `,`)
    Config {
        /// setting name (omit to list every setting + its value); e.g. editor, agent, model
        key: Option<String>,
        /// new value (omit to print just this setting); "default" or "-" clears it
        value: Option<String>,
    },
    /// Stop an agent's session but KEEP its worktree, so it can be resumed later
    Stop {
        task: Option<String>,
        /// the agent's tmux session name instead of a task (what the attached ⌥s key passes)
        #[arg(long, conflicts_with = "task")]
        session: Option<String>,
    },
    /// Resume a stopped agent — re-spawn its session in the existing worktree
    Resume {
        task: String,
        /// start a NEW conversation in the same worktree (skip `--continue`) — for when
        /// there's nothing to continue, or you want a clean context
        #[arg(long)]
        fresh: bool,
    },
    /// Commit + push the agent's branch; with --pr, also open a PR via gh
    Push {
        task: String,
        #[arg(long)]
        pr: bool,
    },
    /// Merge the agent's committed work into its target branch locally (the shared branch
    /// from `--into` / `--base`), so several agents can converge on it without a PR
    Land {
        task: String,
        /// discard the agent afterwards (like `wta rm`) once it's landed
        #[arg(long)]
        rm: bool,
    },
    /// Destroy an agent: kill the session AND remove its worktree and branch
    Rm {
        task: String,
        #[arg(long)]
        force: bool,
    },
    /// Emit agent status (called by Claude Code hooks): OSC user-var + ~/.wta/state file
    Status { state: String },
    /// Wire Claude Code hooks (UserPromptSubmit/Notification/Stop) to `wta status`
    InstallHooks {
        #[arg(long)]
        global: bool,
    },
    /// Live dashboard — all repos by default (a tree), or `--here` for the current repo
    Dash {
        /// only the current repo's agents (default is a global tree of every repo)
        #[arg(long)]
        here: bool,
    },
    /// Notify a Telegram chat when an agent needs input / finishes
    /// (set WTA_TELEGRAM_TOKEN + WTA_TELEGRAM_CHAT)
    #[cfg(feature = "telegram")]
    Bridge {
        /// Send one test message to verify config, then exit
        #[arg(long)]
        test: bool,
    },
}

#[derive(Subcommand)]
pub enum AccountAction {
    /// Create an account (its own Claude config dir) and start `claude` on it to /login
    Add {
        name: String,
        /// only create it; log in later
        #[arg(long)]
        no_login: bool,
    },
    /// List accounts, their agents, and tokens used in the last 5h / 7d
    Ls,
    /// Move an agent to an account ("default" = your normal Claude); a running agent
    /// restarts there and continues its conversation
    Use { task: String, name: String },
}

#[derive(Subcommand)]
pub enum GuardAction {
    /// Turn guard ON for this repo (new agents get the safety hook)
    On,
    /// Turn guard OFF for this repo
    Off,
    /// Show whether guard is on + the built-in and custom rules
    Status,
    /// Dry-run a command through the rules without an agent
    Test {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum CronAction {
    /// Add a routine: fire `wta new` in a repo on a cadence with a prompt
    Add {
        /// routine name (letters/digits/-/_)
        name: String,
        /// how often to fire, e.g. 30m, 2h, 1d
        #[arg(long)]
        every: String,
        /// repo to run in (default: the current repo)
        #[arg(long)]
        repo: Option<PathBuf>,
        /// prompt for each spawned agent (everything after the name)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        prompt: Vec<String>,
    },
    /// List routines and when each is next due
    List,
    /// Remove a routine
    Rm { name: String },
    /// Enable a disabled routine
    Enable { name: String },
    /// Disable a routine (keep it, but stop firing)
    Disable { name: String },
    /// Fire every due routine once, then exit (wire into system cron / launchd)
    Tick,
    /// Run the scheduler in the foreground until Ctrl-C (leave it running)
    Start {
        /// seconds between checks
        #[arg(long, default_value_t = 60)]
        interval: u64,
    },
}
