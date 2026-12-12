# Changelog

All notable changes to **wta** are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/), and the project follows
[Semantic Versioning](https://semver.org/).

## [0.4.5] — 2026-12-12

### Fixed
- **Safe remove** — `wta rm` (and dashboard `D`) without force now refuses an agent
  with uncommitted files or unmerged, unpushed commits BEFORE it kills the session or
  runs `teardown.sh`, so answering `n` to the force prompt leaves the agent running.
  Commits count as unsaved only when no other local branch or remote holds them.
  `compare --keep` still removes a loser with commits, and keeps its branch.
- **`wta review --replace`** — `wta review` no longer discards an existing
  `review-<builder>` that is running or has uncommitted work or commits unless you pass `--replace`.
- **Resume keeps the agent's command** — `wta resume`, `Enter`, account moves and
  `supervise --failover` now relaunch the engine/role/model/effort and `--safe` the
  agent was started with. Codex resumes with `resume --last`; engines with no known
  resume flag start fresh with a note.
- `wta stop`/`rm` with an unknown name now fail with `no such agent: X` (plus a "did you mean" hint) instead of adding a phantom dashboard row.
- `attach`, `stop`, `send`, `wait`, `push`, `land`, `rm`, `loop`, `review` and `handoff` find the agent from any directory; use `<repo>/<task>` when the name exists in several repos.
- **`WTA_HINT_BAR=0` / `hint_bar off` no longer drops** the in-session keys
  (PgUp, Alt-[ ] o y s); it hides only the bar. `wta doctor` notes that these keys
  exist only on the dedicated server.
- **Queued diff comments survive a dash restart** — the `C` queue is saved per agent
  under `~/.wta/state/<repo>/comments/`. `S` in the Diff tab sends it now, even if
  the agent is not ready (never into a ▲ dialog; notes whose send fails are kept in
  `comments/unsent/`).
- **Hooks survive upgrades.** Hooks, the guard hook, `cron` and the tmux keys now use
  the `wta` on PATH (e.g. `/opt/homebrew/bin/wta`) when it is the same binary, not the
  versioned Cellar or `target/` path. `wta install-hooks` rewrites stale wta entries
  (and `--global` also fixes account settings).
- **`wta doctor` flags broken hooks** — FAIL when a wta hook in `~/.claude`, the repo or
  an account's settings.json names a missing or non-executable binary, with the fix command.
- **Stale guard hooks are found and fixed.** `wta doctor` checks each agent worktree's
  guard hook, and `wta install-hooks` rewrites it when it names an old path.
- **Recreate keeps the agent's setup** — the dashboard's resume-failed `r` (recreate)
  now keeps the saved command, `--safe`, account, tags, pin and parent.
- **`wta resume <name>` works from any directory** and says `fresh conversation` when
  the engine cannot continue. `review`/`handoff` prefer the local branch of the repo you
  are in.
- **Queued comments wait out a dialog** — an agent at a dialog keeps its queue (the
  dash says so once) instead of moving the notes to `unsent/`.
- **`install-hooks` removes dead wta hooks** (any `status …` entry whose binary is
  gone). `wta doctor` no longer hangs on an engine that ignores `--version`.
- Failed lookups no longer leave empty repo folders in `~/.wta/state`; old empty ones
  are cleaned up.

## [0.4.4] — 2026-11-16

### Added
- **`wta review <builder> --decisions`** — a decision audit. The reviewer reads the
  builder's transcripts and the diff, and reports the choices it made, work it
  dropped, changes nobody asked for, and requests it misread. It falls back to the
  diff when there is no transcript.
- **`wta doctor` shows transcript retention** — Claude Code's `cleanupPeriodDays`
  (default 30 days). Agents idle longer than that cannot `--continue`; use
  `wta resume <task> --fresh`.

## [0.4.3] — 2026-11-09

### Fixed
- **The stop key is now `⌥s` (Alt-s), not `⌥x`.** Many tmux configs bind
  `M-x kill-pane`; run inside such a tmux, `⌥x` never reached the agent and closed the
  pane wta was running in. The old binding is removed from wta's tmux server.

## [0.4.2] — 2026-11-09

### Added
- **Clone a repo and start an agent in it.** Dashboard **`R`** (or `n` → **＋ clone a
  repo**): type a git URL or GitHub `owner/repo`, check the folder, and the clone runs in
  the background. When it is done, the agent-name box opens for the new repo, as with
  `n`. CLI: **`wta clone <url> [dir] [-t task] [-- agent args]`** — asks for the agent
  name when `-t` is not given.
- **`clone_dir` setting** (`wta config clone_dir ~/code`, or `,` in the dashboard):
  where new clones go. Default: next to the repo you are in.

## [0.4.1] — 2026-11-08

### Added
- **`⌥x` (Alt-x) stops the agent you are attached to**, after a y/n prompt. Same as
  `wta stop`: the worktree stays, you drop back to the dashboard. New
  `wta stop --session <name>` behind it. The hint bar shows the key.

### Fixed
- **Dashboard no longer freezes for seconds while you scroll with `j`/`k`.** All git,
  tmux and file reads for the list now run on background threads. Before, every refresh
  read the whole fleet on the UI thread — about 0.4 s each time, and 2–3 s with one big
  worktree. Now a frame takes a few milliseconds whatever the fleet size.
- The fleet read itself is about 3× faster: repos and agents are read in parallel
  (24 agents: 180 ms → 55 ms), so the list after an action (kill, new, resume) updates
  at once.
- Queued keys are handled together before the next frame, so a held `j` moves many rows
  for one redraw and one preview load.
- A worktree with thousands of untracked files (an unignored `node_modules`, build
  output) no longer stalls the stats or the Diff tab: wta counts and shows the first 300
  untracked files (text, ≤ 1 MiB each) and notes how many it skipped. Untracked-file
  diffs are built in-process instead of one `git diff --no-index` per file.

## [0.4.0] — 2026-10-26

### Added
- **Organize the fleet.** The dashboard list now holds many agents without getting lost:
  - **`/` filter** — type to narrow the list live. Words match the task, repo, base,
    tags, account, or state; `#tag`, `is:pinned`, `is:needs`, `is:sleeping`, `is:child`
    are special. `Esc` clears it.
  - **`P` pin** (`wta pin`) — a pinned agent (`★`) sorts to the top of its repo group.
  - **`T` tags** (`wta tag <task> api +urgent -old`, `wta new --tag x`) — shown as `#tag`.
  - **Groups** — `fanout`, `review` and `handoff` record which agent started which. The
    list draws children under their parent and gathers fanout siblings under one
    `⑂ name ×N` label. **`z`** folds a group to one line (`+N`).
  - **Sleep** — an agent you stop with `s` shows a dim `z`, not a red `✗`, so a stop
    you chose looks different from a crash. Resuming wakes it.
  - **`B` board** — columns Working · Needs you · Ready · Merged · Stopped; `h`/`l`
    between columns, `j`/`k` inside one.
- **Comment on a diff line.** In the Diff tab, `Shift+↑↓` moves a line cursor and `C`
  writes a note on that line (`file:line` and the code are filled in). Notes wait
  (`✎N`) and go to the agent together, in one message, when it is `●` ready.
- **Compare a fanout and keep the best.** `=` in the dashboard or `wta compare <group>
  [--verify] [--keep <task>]` ranks the group by checks › acceptance criteria › diff
  size › tokens (`★` marks the best) and keeps one, removing the rest. Agents with
  uncommitted work are never removed.
- **Multiple Claude accounts.** `wta account add <name>` makes an account (its own
  `CLAUDE_CONFIG_DIR`, with your settings and hooks copied in) and starts `claude` on it
  to log in. `wta new --account <name>` runs an agent there; `wta account use <task>
  <name>` moves one — its conversation is copied over and a running agent restarts and
  continues. `wta account ls` lists accounts and their agents.
- **Usage window.** `wta usage` shows tokens used in the last 5 hours and 7 days per
  account, over every session on the account. The dashboard's top band shows the 5-hour
  number.
- **Usage-limit failover.** A pane that shows a Claude usage-limit stop gets
  `⚠ limit — A`; **`A`** moves the agent to the next account. `wta supervise
  --failover` (opt-in) does it for you, picking the account with the most room.
- **`wta search <text>`** — find text in every agent's conversation, in every repo,
  newest first (`--here`, `-n`, `--json`).
- **Telegram buttons.** A needs-input ping shows the agent's question and buttons:
  ✅ Approve (Enter on the dialog), ❌ Deny (Esc), 📄 Diff, 👀 Peek. Approve and Deny act
  only when a dialog is really on screen. New `/peek <task>` and `/diff <task>`.
- `wta ls --json` includes `pinned`, `tags`, `parent` and `account`.

### Fixed
- **Long messages no longer fail the echo check.** `wta send`, quick-send, Telegram and
  diff comments confirm the typed text is on screen before pressing Enter. A long line
  wraps mid-word in the pane, so the check failed; it now ignores all whitespace.
- **The editor opened on its start screen instead of the worktree.** Inside tmux, `e` /
  `wta open` ran the editor with the worktree only as the *cwd* and never passed it as an
  argument, so `nvim` showed its intro rather than the directory browser. It is now passed
  (shell-quoted, so paths with spaces survive), matching what the non-tmux paths always did.

### Changed
- **`e` / `wta open` split the CURRENT tmux window** (editor pane 70% wide) instead of
  spawning a separate window, so the editor appears next to the dashboard you were already
  looking at. `WTA_OPEN_SPLIT=0` restores the separate window.

## [0.3.4] — 2026-09-15

### Added
- **Settings page — no more hunting for env vars.** Press `,` in the dashboard for a
  settings editor over `~/.wta/config.json`: set your **editor** (for `e` / `wta open`),
  the **default agent CLI**, default **model** and **effort** for new agents, the green
  **hint bar** on/off, and the editor **open mode** (auto / new tmux window / inline).
  Text fields edit inline (Enter), enum fields cycle (Enter / ←→), `d` resets a field to
  default. Same thing on the CLI: `wta config` lists everything, `wta config <key> <value>`
  sets one, `wta config <key> default` clears it. Environment variables still win over the
  file, so existing setups are untouched.
- **`WTA_OPEN_TMUX` / `open_mode`** controls how a terminal editor launches: `auto`
  (default — new tmux window when inside tmux, else inline), `window` (always a new tmux
  window), or `inline` (always take over the screen).

## [0.3.3] — 2026-09-02

### Fixed
- **Resume finds the conversation even when the agent's directory moved or the row's path
  is wrong.** `claude --continue` keys the transcript on the directory it ran in, so an
  adopted/main-checkout agent (or a repo you renamed, e.g. `sooth-solana` → `soo`) could
  report "No conversation found to continue" because resume looked in the worktree path
  instead of where the conversation actually lives. Resume now prefers a directory that
  has a Claude transcript — the passed worktree, else the agent's recorded cwd — and
  `wta resume <task>` from the wrong directory now locates the agent in whatever repo owns
  it (erroring only if the name is ambiguous across repos) instead of failing outright.
- **Dashboard `stop` (s) and `kill` (D) now act on the exact agent the row tracks.** They
  used to recompute the repo id from the path (`repo_id_of(repo_root())`); when an agent's
  live session runs under a non-canonical ("phantom") repo id — e.g. an adopted or
  main-checkout agent, or one created by an older wta from inside a worktree — the
  recomputed id named a different, dead session, so `stop`/`kill` silently no-op'd and the
  agent kept running. Both now use the row's actual repo id (`stop_session` / `rm_in`), and
  `stop` preserves the agent's real cwd instead of assuming the worktree path (which had
  also broken resume for such agents). `rm` on a non-worktree agent (adopted / main
  checkout) only untracks it, never deleting an unrelated worktree.
- **Global dashboard no longer doubles/flickers a stopped or running agent.** Running
  `wta` from inside a linked worktree used `git rev-parse --show-toplevel`, which returns
  the *worktree's* root, hashing to a different ("phantom") repo id for the same physical
  repo. The global dashboard then listed that repo's agents under two groups whose tied
  sort reordered every refresh, so a row appeared to duplicate and flash. `repo_root()`
  now resolves the MAIN repo root (via `git-common-dir`) regardless of where wta runs, so
  the repo id is stable; and `discover_repos()` collapses any lingering duplicate ids for
  one physical root, keeping the id whose agents are actually live (then freshest, then
  canonical) — deterministically, so nothing flickers even before old state is cleaned up.

## [0.3.2] — 2026-09-01

### Added
- **wta copy mode — vim-style, keyboard-only, agent-agnostic.** `c` on an agent in the
  dashboard, **`Alt-y` while attached** (a tmux popup over the agent, works through an
  outer tmux), or `wta copy <task>`. tmux's own copy mode only sees tmux history, which
  is empty for alternate-screen renderers (Claude Code ≥ 2.1 fullscreen), and every agent
  CLI has a different (or no) keyboard-selection story — so wta builds the text itself:
  the agent's transcript when it knows the format (Claude Code JSONL, rendered as
  `you ›` / `claude ›` messages with tool calls summarized and results folded), else the
  session's full tmux scrollback. Keys: `j`/`k`, `Ctrl-u`/`Ctrl-d`, `PgUp`/`PgDn`,
  `g`/`G`, `[`/`]` message jumps, `/` `n` `N` search, `v` line selection, `y` yank to
  the clipboard (pbcopy / wl-copy / xclip / xsel, else OSC 52), `Y` current line, **`m`
  yank the whole message**, **`⏎` fold/unfold** a long tool result, **`?`** key card, `q`.
  Long tool results fold to 6 lines behind a `… (+N lines) ⏎ unfold` marker. The
  transcript dir is resolved from the agent's real cwd (the tmux pane path), so it's
  found even when the recorded state cwd is the repo root.
- **Switch agents while attached — no dashboard round-trip.** `Alt-]` / `Alt-[` (macOS
  `⌥`) jump to the next / previous live agent, `Alt-o` toggles to the last agent you were
  on (Alt-Tab style). The cycle is every live agent in dashboard order across all repos;
  a `‹2/5› repo › task` toast shows where you landed. Keys are prefix-free (pass through
  an outer tmux) and chosen to avoid the common outer-tmux Alt bindings. "Last" is tracked
  per tmux client, so one client's switching never disturbs another's. New hidden
  `wta switch` subcommand backs the bindings.
- **Attached status bar shows the agent's live state.** The left `repo › task` chip now
  carries a state glyph (`⟳` working · `●` ready · `▲` needs you) and turns yellow when
  the agent needs you — updated by both the dashboard and the `wta status` hook, so it's
  live with or without a dashboard open. `WTA_HINT_BAR=0` hides the bar entirely.
- **Resume failures explain themselves.** Resuming an agent whose session dies right
  after launch (the classic case: `claude --continue` in a worktree with no saved
  conversation → *"No conversation found to continue"*, exit 1) used to just flip the
  row back to ✗ with no clue why. wta now pre-checks for a Claude transcript before
  spawning, and otherwise watches the new pane for ~2s and captures what it printed.
  The dashboard opens a **resume failed** modal with the reason and two ways out:
  **`f`** start a fresh conversation in the same worktree (branch + uncommitted work
  kept), or **`r`** recreate from scratch (`rm` + `new` under the same name and base).
- **`wta resume <task> --fresh`** — re-spawn without `--continue` (new conversation,
  same worktree). The CLI error for a dead resume now prints the pane's last output
  plus both recovery commands.
- **Prefix-free keyboard scrollback while attached: `PgUp`/`PgDn`, `Alt-k`, `Shift-↑`.**
  This fixes scrolling when wta runs inside your own tmux (WezTerm → tmux → wta): the
  outer server eats `Ctrl-b`, so `Ctrl-b [` opened copy mode on the outer pane — the
  shell's history, not the agent's chat. The keys are bound on wta's own server and
  decide per keypress via `#{alternate_on}`: an alternate-screen agent (Claude Code
  ≥ 2.1's fullscreen renderer, which scrolls its own buffer — tmux history is empty)
  gets the key forwarded so it scrolls natively; a classic/plain-output agent gets tmux
  copy mode one page up (repeat to keep paging, `Shift-↑/↓` page inside copy mode, then
  your own `mode-keys`). The attached status bar is now a row of green key chips: **`repo › task`** on the left,
  `PgUp scroll · ⌥y copy · ^q back` on the right (macOS glyphs; `M-y`/`C-q` elsewhere).
  The manual shows the `~/.claude/keybindings.json` `Scroll` bindings for vim-style keys.

## [0.3.0] — 2026-08-11

### Added
- **`wta adopt <task> [--dir <path>]`** — register an EXISTING directory (a Claude
  session you're already running outside wta) as an agent under its repo, so it joins
  your dashboard group. It doesn't spawn a session or touch your files; press Enter in
  the dashboard (or `wta resume <task>`) to continue that conversation (`--continue`)
  inside a wta-managed session when you're ready. `rm` on an adopted agent only untracks
  it — your directory and branch are left alone.
- **Adopt from the dashboard** — press **`a`** to pick a repo, then one of *that repo's*
  existing Claude sessions (scanned from the repo root + its git worktrees, newest
  first), name it, and it joins the group as a resumable agent. Same effect as the CLI.

### Changed
- **Dashboard launches instantly.** Token/cost accounting now parses transcripts on a
  background worker thread instead of on the UI thread before the first paint — with a
  ~656 MB transcript set, launch went from a multi-second freeze to immediate. A cheap
  mtime check re-parses a session only after it writes new output, so an idle fleet
  does no transcript I/O (previously the full parse re-ran on every periodic sweep).
  Diff/merge git calls no longer run across the whole fleet on the first frame either.

## [0.2.0] — 2026-08-11

### Added
- **`wta wait <task>… --until idle|needs-input|exited|done`** — block until agent(s)
  reach a state, with distinct exit codes (0/3/4/5/124) so shell scripts and Makefiles
  can sequence agents. `--all`/`--any`/`--timeout`/`--poll`.
- **Agent-agnostic status detection** (screen manifests) — non-Claude agents get live
  `working`/`needs-input`/`error` state from the pane, extensible via
  `~/.wta/detect/<engine>.json`. `wta detect <task>` inspects it.
- **`wta guard`** — opt-in safety hook that blocks destructive commands (force-push,
  `rm -rf`, `reset --hard`, `git clean -fdx`) per agent; `~/.wta/guard.d/*.sh` extend it.
- **`.wta/task.md`** — an optional checkable spec; `wta loop` is done only when
  `verify.sh` passes **and** every acceptance criterion is checked; `wta handoff` carries
  it forward. `wta task [--new] [--json]`.
- **`.wta/worktree-include`** — seed gitignored files (`.env.local`, certs, …) into each
  new worktree.
- **`wta doctor`** — health check: resolved engine/version per role, tmux/git, hooks.
- **`--json`** on `ls`, `matrix`, and `send` (with a `submitted` field).
- **Dashboard (k9s-style)** — a top summary band (scope · agent count · colored status
  rollup · fleet tokens); a **fleet-table overlay** (`t`, `esc`/`q` closes) with aligned
  columns (state/model/base/tokens/burn/changes/AC/age) and the selected agent's
  **tokens-over-time chart** panel below it (btop-style); per-repo counts; rounded
  borders; **vim keys** (`gg`/`G`, `Ctrl-d`/`u`); and `e` opens the worktree in nvim in a
  **new tmux window** instead of suspending the dashboard.

### Changed
- `wta send` confirms the agent **consumed the turn** (not just that keystrokes landed)
  and fails loud otherwise.
- **Token counts are `input + output` only.** The cache fields (`cache_write`/`read`)
  are the prompt-caching machinery re-processing the same context every turn and inflate
  "usage" into the tens of millions on long sessions. The `$` estimate still counts cache
  at proper rates and now shows only in `wta cost`, labeled a list-price API estimate
  (not your cost on a Max/Pro subscription).

### Fixed
- **Dashboard resume** now re-spawns the exact selected agent (repo-scoped, cwd-
  independent) — fixes "nothing happens / no session" and same-named agents across repos.
- **`wta open` / `e`** falls back to `nvim`/`vim`/… on PATH when `$EDITOR` is unset.

## [0.1.35] — 2026-07-18

### Changed
- **Roles carry no built-in behavior.** The suggested role names (`architect`,
  `backend`, `frontend`, `reviewer`, `tester`) are pure convention now — a role does
  exactly what you set in `~/.wta/roles.json` (engine/model/effort) and nothing more,
  and any name works the same. Removed the baked-in default efforts (previously
  architect → high, reviewer/tester → low).

## [0.1.34] — 2026-07-18

### Added
- **Per-role engines** — `wta new/fanout --role <name>` spawns as a role (`architect`,
  `backend`, `frontend`, `reviewer`, `tester`, or any name you define), each with its
  own engine (`cmd`), model, and effort from `~/.wta/roles.json`. `wta roles` lists
  them. Run a heterogeneous team — e.g. a planner on one model, executors on another CLI.
- **Shared-branch teams** — `wta new/fanout --into <target>` branches off a target and
  makes it the diff/PR/land target; **`wta land <task> [--rm]`** merges an agent's work
  into that target **locally** (no PR) — safely, in a throwaway checkout that never
  touches your working copy. Several isolated agents can converge on one branch.
- `WTA_BRANCH_PREFIX` to control the new-agent branch prefix.

### Changed
- **Agent branches default to the bare task name** (`wta new foo` → branch `foo`),
  not `agent/<task>`. Set `WTA_BRANCH_PREFIX=agent/` to restore the old naming.
- **wta follows the worktree's real branch.** `push`/`land`/`rm`/`review`/`handoff` read
  the branch the worktree is actually on, so an agent can switch its own branch and wta
  keeps up — and legacy `agent/<task>` agents keep working.
- A `Ctrl-q ↩ return to wta` status bar shows while attached to an agent (dedicated
  socket; not shown in the dashboard Preview).

### Fixed
- **Attach respects a split layout** — attaching to an agent from inside your own tmux
  now stays in the current pane instead of a full-window popup. `WTA_ATTACH_POPUP=1`
  restores the old popup.
- **Token meter no longer inflated by cache reads.** Claude Code re-reads the whole
  cached context each turn, so summing `cache_read` made a fresh session read millions
  of tokens. The count is now input + output + cache-write (cache-reads shown
  separately in `wta cost`, still counted in the `$` estimate).

## [0.1.33] — 2026-07-13

### Changed
- Description wording: **“a harness for parallel AI coding agents”** (dropped “terminal”
  as a noun-modifier — wta runs *in* a terminal, it isn’t one).

## [0.1.32] — 2026-07-13

### Changed
- **Repositioned around the loop-engineering harness.** The README and the crate/CLI
  description now lead with driving agents to green (loop + verify + lock), switching
  context across a fleet (handoff + the global dashboard), and cost analysis — instead
  of the tmux/TUI plumbing. New description: *“A terminal harness for parallel AI
  coding agents — drive each to green in its own git worktree, switch between them, and
  track cost.”* Trimmed the README and the comparison table (wta is terminal-native,
  not framed against Windows), and refreshed the dashboard screenshot for the
  base-branch + tokens sidebar. No code behavior change.

## [0.1.31] — 2026-07-13

### Added
- **Base branch is now persisted and shown per agent.** Each agent records the branch
  it's based on / targets (from `--base`, else the branch it was forked off). The
  dashboard sidebar and `wta ls` now show that **base branch** — the working branch is
  always `agent/<task>` (the same as the task name), so the base is the branch info
  that actually varies. This also fixes the diff/merge cluster from the audit:
  - The **Diff tab, sidebar +/- counts, `wta ls`, and the merge matrix** now diff
    against the agent's real base (no longer hard-coded to `main`/`master`), so an
    agent based on `develop`/`release/x` no longer shows an inflated diff.
  - **`wta push --pr`** now passes `gh pr create --base <base>`, so a PR opens against
    the branch the agent targets instead of the repo default.

### Changed
- **Dashboard shows token count, not dollars.** The per-agent line now shows tokens
  used (e.g. `1.3M`) instead of the `~$` estimate. Dollar estimates are still available
  via `wta cost` and its charts (`--usd`).

### Fixed
- **Wrapper `claude` commands are recognized consistently.** A `claude.sh`,
  `claude-1.2`, or absolute-path claude now gets `--dangerously-skip-permissions` and
  the folder-trust pre-seed on every launch path (previously only the `--model`/
  `--effort` path recognized them, so such agents could get stuck on the trust dialog).

### Internal
- Unified drifted duplicates (the `is_claude` check, base-branch detection,
  cost-in-dollars formula, task-name sanitization), removed stale `dead_code`
  attributes and dev-artifact comments, and moved the misplaced test module — the
  codebase is now `clippy`-clean.

## [0.1.30] — 2026-07-13

### Added
- **Cost charts — token/spend over time.** `wta cost <task> --chart` now renders a
  tall terminal bar chart of **token usage × time** for one agent (Y = tokens/bucket,
  X = the session span), so you can *see* where an agent's budget went. Toggles:
  `--usd` charts estimated dollars instead of tokens, and `--cumulative` shows the
  running-total curve instead of the per-bucket rate. `wta cost --chart` (all agents)
  keeps a compact one-row burn sparkline per agent for side-by-side comparison, and
  `wta cost --json` dumps the per-message series (ts, tokens, $, model) for external
  analysis. All parsed from transcripts Claude Code already writes — no tracking
  overhead, no background daemon. Model changes are shown in the timeline.

### Fixed
- **`install-hooks` now fails closed.** It previously replaced an existing but
  unparseable `~/.claude/settings.json` with `{}` and silently overwrote it, dropping
  `permissions.deny`/`env`/`model` and any non-wta hooks. It now refuses and errors
  instead of clobbering config it can't parse.
- **Telegram bot token no longer leaks to stderr.** ureq embeds the full request URL
  (with the `bot<token>` segment) in its error text; on any HTTP error/rate-limit that
  token was printed verbatim (and repeatedly, in the poll loop). The token is now
  redacted from all bridge error messages.
- **cron no longer starves dash-prefixed routines.** The per-routine concurrency cap
  used a prefix match, so a routine whose name is a dash-prefix of another (e.g.
  `deploy` vs `deploy-nightly`) was permanently skipped while the longer routine's
  agent was alive. The cap now matches only the routine's own `<name>-<timestamp>`
  agent sessions.
- **`order` is now a reserved task name.** An agent named `order` shared its state file
  with the dashboard's ordering sidecar (`order.json`), making it invisible and
  colliding on isolation slots. It's now rejected at creation.

## [0.1.29] — 2026-07-13

### Added
- **Cost meter — per-agent tokens + estimated $.** Parses each agent's Claude Code
  transcripts (`~/.claude/projects/…/*.jsonl`) for token usage and estimates the
  dollar cost from a built-in price table (tokens are exact; `$` is a labeled
  estimate). Surfaced three ways: **`wta cost [<task>]`** (per-agent tokens + ~$ with
  in/out/cache breakdown + total), a `~$` figure per agent **in the dashboard**
  (cadence-cached), and on **`wta loop`**'s pass/give-up line. This is the guardrail
  the three spend-multipliers (fanout/loop/cron) were missing.

## [0.1.28] — 2026-07-13

### Added
- **`wta supervise` — a fleet watcher (escalate-only).** A foreground process that
  classifies every agent and **alerts you** (sound + toast + a printed line) when one
  needs input, looks stuck (idle with no new changes for `--stuck-secs`, default 5m),
  or **crashed with uncommitted work** — plus a live status table grouped by repo. It
  is strictly **read-only**: it never sends, kills, or changes an agent. `--here` for
  the current repo (default: all), `--interval`/`--stuck-secs` to tune. (This is v1 of
  the supervisor; the autonomous decide/act layer is deliberately deferred until these
  escalations are validated in practice — you can accept/dismiss and see if the signal
  is trustworthy first.)

## [0.1.27] — 2026-07-13

### Added
- **Per-role model + effort.** Choose the model and reasoning effort per role.
  `wta new`/`fanout`/`review` take `--model <m>` and `--effort <low|medium|high|xhigh|max>`
  (Claude Code launch flags), and roles have config defaults in `~/.wta/roles.json`
  (global) + `<repo>/.wta/roles.json` (repo). Precedence: **CLI flag > env
  (`WTA_<ROLE>_MODEL`/`_EFFORT`) > repo config > global config > base command**, merged
  per-key (a repo can set the model and inherit the global effort). `wta roles` prints
  the resolved command per role (a dry-run + cost view). `--model`/`--effort` are added
  only when the agent is `claude`; other agents ignore them with a warning. Safety: a
  **repo config cannot set `cmd`** (a pulled repo can't choose which binary runs) — only
  the global config / env may. With no config, behavior is identical to before.

## [0.1.26] — 2026-07-13

### Added
- **`wta lock` — self-hardening verify (turn a failure into a regression check).**
  `wta lock <name> -- "<command>"` writes `.wta/checks/<name>.sh`; every agent's verify
  gate now runs `.wta/verify.sh` **plus** every `.wta/checks/*.sh` (under `set -e`), so
  a bug you just found can't silently come back — each future agent in the repo must
  pass it. `wta lock --list` shows them, `wta unlock <name>` removes one. Checks run
  against each agent's own worktree, exactly like `verify.sh`; a repo can have
  checks-only (no `verify.sh`). Both `wta loop` and the dashboard's `v` run the full
  suite. Optional `--from <agent>` / `--note <text>` are recorded in the check header.

## [0.1.25] — 2026-07-12

### Added
- **`wta cron` — scheduled agent dispatch ("work while you sleep").** Define
  *routines* that fire `wta new` in a repo on a cadence, so a fleet works unattended:
  `wta cron add <name> --every <30m|2h|1d> [--repo <path>] -- "<prompt>"`,
  `wta cron list` (next-due + last-run), `rm`/`enable`/`disable`. Run the scheduler
  with `wta cron start` (leave it in a tmux pane / nohup), or wire `wta cron tick`
  (fire-all-due-once) into system cron / launchd. Each fire spawns a fresh agent
  `<name>-<ts>` that runs the prompt autonomously; review the results in `wta dash`
  the next morning. Routines live in `~/.wta/routines.json` (never clobbered if
  corrupt); `--every` is floored at 60s. Hardened for unattended running (adversarial
  review): the fire is persisted *before* the agent is spawned (at-most-once — a
  crash/save-failure can't re-fire duplicates), and a **per-routine concurrency cap**
  means a routine won't fire again while its previous agent is still around (remove
  it to let it fire) — so a routine can't pile up a fleet. Run one scheduler (either
  `cron start` OR `tick` from system cron, not both).

## [0.1.24] — 2026-07-12

### Added
- **`wta handoff <from> <new> [-- <prompt>]`** — migrate an agent's context into a
  new agent: branches the new agent off `<from>`'s branch (carrying its committed
  work) and seeds the new agent's `CLAUDE.local.md` with a factual handoff note —
  files changed vs base, its commits, an explicit warning listing any *uncommitted*
  work that did **not** come along, and your prompt.
- **`wta loop <task> [--max N] [--no-progress N] [--timeout SECS] [-- <prompt>]`** —
  automated maker/checker fix loop: runs `.wta/verify.sh` in the agent's worktree;
  on failure, relays the output tail to the agent, waits for it to go idle, and
  re-verifies — until it passes or a **termination guard** trips. Three guards make
  it safe to leave running unattended: an iteration cap (`--max`, default 6), a
  wall-clock budget (`--timeout` seconds, 0 = off), and a **no-progress detector**
  (`--no-progress`, default 2 — stop if the agent leaves its worktree diff unchanged
  that many attempts running). Without these a verify that never passes would loop
  and bill forever.

## [0.1.23] — 2026-07-10

### Added
- **Hook-driven notifications.** Alerts are now fired by the Claude Code **Stop /
  Notification hooks** (`wta install-hooks`), independent of the dashboard: when an
  agent finishes a turn or asks a question you're alerted **even while attached inside
  the agent or with the dashboard closed**, exactly once per turn (never by pane
  polling). Two surfaces:
  - a **sound** (`WTA_NOTIFY_SOUND=0` to silence, or a file path for your own), and
  - a **compact, self-dismissing terminal toast** — a small nvim-style box in the
    top-right of your terminal, line 1 `⚡ <task>` and line 2 `<repo> · done|needs
    input · +A -B` (uncommitted diff stats). It's drawn *inside* the terminal via
    `tmux display-popup` (no macOS notification, no permissions), so it shows
    regardless of OS notification settings; auto-closes after `WTA_TMUX_SECS` seconds
    (default 4), disable with `WTA_TMUX_NOTIFY=0`. Requires tmux; reaches your
    terminal from an agent's hook via a bridge file (`~/.wta/tmux-client`).

  Only wta-managed agents notify (gated on `WTA_TASK`), so plain `claude` sessions
  that share global hooks stay silent.

### Fixed
- **Opening the dashboard no longer chimes for every idle agent.** On first sight an
  agent was mis-read as `Running` then `Ready`, a phantom "finished" edge for the
  whole fleet. First sight now reads `Ready`. (The dashboard now only sets the `◆`
  review marker; the audible/visible alert comes from the hook, above.)

## [0.1.21] — 2026-07-06

### Added
- **Global dashboard.** Bare `wta` (and `wta dash`) now opens one dashboard showing
  **every repo's agents** in a selectable tree grouped by repo — start an agent in
  any repo and it appears under that repo automatically, no relaunch. Every action
  (attach/kill/push/verify/…) runs in the selected agent's own repo; `n` prompts for
  which repo to create in. `wta dash --here` keeps the old current-repo-only view.

## [0.1.20] — 2026-07-06

### Changed
- **Agents now skip permission prompts by default.** `wta new`/`fanout` run claude
  with `--dangerously-skip-permissions` out of the box, so agents work fully
  unattended (the worktree isolates files; the agent can still run any command —
  a deliberate "trust the task" default). Opt out per-agent with **`wta new --safe`**
  or globally with **`WTA_SKIP_PERMISSIONS=0`**.

## [0.1.19] — 2026-07-06

### Fixed (second multi-agent audit, of the v0.1.16–0.1.18 code)
- **`~/.claude.json` can't be corrupted by concurrent writers.** The trust pre-seed
  wrote a fixed `~/.claude.json.wta-tmp`; two concurrent wta processes could share
  that inode and rename a half-written config over your real one. Now a
  per-process temp file, cleaned up if the rename fails.
- **The peer-relay dialog guard no longer fails open.** It's now case-insensitive
  and broader (`[Y/n]`, `(yes/no)`, "press enter", numbered menus), and `send_text`
  re-checks the pane right before pressing Enter — so a relayed/quick-send message
  can never silently answer a permission/trust prompt.
- **Injected context files + the fleet digest can't be committed by the agent.**
  They're added to each worktree's git exclude, so the agent's own `git add -A`
  never stages them — closing a leak the push-time unstage couldn't (an agent that
  self-commits mid-run). Also fixes the diff/`ls` count inflation.
- **wta's ephemeral files** (`board.md`, `run-log.md`) get a `.wta/.gitignore` so
  they don't clutter `git status`.

## [0.1.18] — 2026-07-06

### Added — cross-agent awareness (agents isolated, but not blind)
- **Fleet digest** — each new agent's `CLAUDE.local.md` is seeded with a snapshot of
  the other active agents and the files they're touching (from the worktrees/branches
  wta already tracks), so it starts aware of its peers. Kept out of pushes.
- **Peer relay** — `wta send <task> "<msg>"` types a note into another agent's pane;
  agents can call it themselves. **Refuses to send when the target is at a
  permission/trust dialog** (so a message can't silently answer it) or busy.
- **Shared board** — `wta board` prints `<repo>/.wta/board.md`; `wta board "<claim>"`
  appends a line. Works from any worktree. Advisory coordination.

## [0.1.17] — 2026-07-06

### Added
- **`wta new <task> --yolo`** (and `wta fanout --yolo`, or `WTA_SKIP_PERMISSIONS=1`
  as a default) — run the agent with **no permission prompts**, i.e. `claude
  --dangerously-skip-permissions`. Fully unattended; the worktree is the only file
  blast radius. Off by default; Claude-only.

## [0.1.16] — 2026-07-06

### Fixed
- **Fresh agents no longer get stuck on Claude's trust prompt.** The matcher was
  looking for pre-2.1 wording ("Do you trust the files in this folder?") that no
  longer exists in Claude Code 2.1.x, so auto-trust never fired. Now: (1) the
  matcher recognizes both wording generations (whitespace-normalized, and refuses
  the "pre-approves" variant); (2) wta **pre-accepts folder-trust** for each new
  worktree path in `~/.claude.json` at spawn — so CLI spawns (`new`/`fanout`/
  `review`) work even with no dashboard watching; (3) the dashboard grace window
  is anchored to the prompt appearing, with a 120s cap. All gated by
  `WTA_AUTO_TRUST`; the pre-seed never clobbers an unparseable config and keeps it `0600`.

### Added
- **`WTA_COPY_PERMISSIONS=1`** (opt-in) — copies the repo's
  `.claude/settings.local.json` tool-permission grants into each worktree, so
  agents stop re-approving every Bash/Edit. Kept out of pushes.

## [0.1.15] — 2026-07-05

### Added
- **Audible notifications.** Off-screen finish / needs-input now plays a real
  system sound (`afplay` on macOS, `paplay` on Linux) in addition to the terminal
  bell, which many terminals mute. Silence with `WTA_NOTIFY_SOUND=0`, or point it
  at your own sound file.

## [0.1.14] — 2026-07-05

### Fixed (audit, cont.)
- **Isolation slots no longer collide.** `WTA_INDEX`/`WTA_PORT_BASE` are now
  assigned as the lowest free slot among the repo's current agents (was a
  `hash % 100` that collided ~50% of the time at ~12 agents) and **persisted per
  agent**, so the slot stays stable across resume.
- **`push` can't leak a custom context file.** It now unstages the exact files
  injected at `new` time (recorded per agent) rather than re-reading
  `WTA_CONTEXT_FILES` from the (possibly different) push-time environment.

## [0.1.13] — 2026-07-05

### Fixed (from a multi-agent code audit)
- **Multi-word agent commands now work.** `WTA_AGENT_CMD="claude --model haiku"`
  and `wta review --by "…"` were passed as a single program name → the pane died
  instantly, leaving an orphan worktree that looked alive. The command is now
  tokenized like the other configurable commands.
- **Task names are validated** (letters, digits, `-`, `_`, ≤64 chars). Names with
  `/`, `.`, `..`, or spaces are rejected up front, so the tmux session, worktree
  path, and state file can never diverge or escape `.agents`.
- **`wta new <task> --base X`** now errors instead of silently reusing a leftover
  unmerged `agent/<task>` branch and ignoring `--base`.
- **Telegram bridge** is keyed by `(repo, task)` — no more spurious/suppressed
  pings for same-named agents across repos; `deliver` prefers a live session.
- **Verify-check processes are reaped** (kill + wait on timeout, on task removal,
  and on dashboard quit) — no orphaned/zombie `verify.sh`.
- **Verify logs** moved from world-writable `/tmp` into wta's per-user state dir.

## [0.1.12] — 2026-07-05

### Added
- **Cross-agent review** — `wta review <builder> [--by <cmd>]` spawns an
  independent reviewer agent (`review-<builder>`) on the builder's branch that
  critiques the diff against tests/spec and ends with `REVIEW: PASS`/`FAIL`
  (agents can't self-grade). Point `--by` / `WTA_REVIEW_AGENT_CMD` at a cheaper model.
- **`wta init`** — scaffold `.wta/` convention stubs (`verify.sh`, `setup.sh`,
  `teardown.sh`); idempotent, never overwrites.
- **Run-log** — when a `.wta/` dir exists, wta appends stop/rm/push events to
  `.wta/run-log.md` for a lightweight audit trail.

## [0.1.11] — 2026-07-05

### Added
- **Verification gate.** Drop an executable `.wta/verify.sh` (your tests/lint) in
  the repo; wta runs it for each agent when it finishes (or on demand with `v`),
  shows `✓`/`⟳`/`✗` in the sidebar, surfaces the failing line, and **grays out
  failing branches in the mergeability matrix** — so you don't merge on "the agent
  said it's done." Runs **async** (spawn + poll) so a slow suite never blocks the
  dashboard.

## [0.1.10] — 2026-07-05

### Added
- **Per-worktree isolation slots.** Each agent gets a stable `WTA_INDEX` (0–99)
  and `WTA_PORT_BASE` (a unique 10-port block) in its pane and in `setup.sh`, so
  parallel agents stop colliding on port 3000 / a shared dev DB.
- **`✓ merged` status.** Agents whose branch has landed in the base branch show a
  distinct glyph, so you know which are safe to `rm`.
- **No-instructions nudge.** `wta new` prints a one-line tip when the repo has no
  `AGENTS.md`/`CLAUDE.md` (agents ground better with one). Never creates or commits
  anything.

## [0.1.9] — 2026-07-05

### Added
- **Open the worktree in your editor** — `e` in the dashboard (and `wta open <task>`)
  opens the selected agent's worktree via `WTA_OPEN_CMD` / `$EDITOR`. GUI editors
  (`code`, `cursor`, `zed`, JetBrains…) launch detached; terminal editors
  (`nvim`/LazyVim, `vim`, `helix`, `emacs -nw`…) open inline and return you to the
  dashboard on quit. Force with `WTA_OPEN_INLINE=1`/`0`.

## [0.1.8] — 2026-07-05

### Fixed
- **Releases actually publish again.** The release CI built the Intel-Mac binary
  on a `macos-13` runner that was perpetually stuck `queued`, which blocked the
  publish step for every tag since v0.1.4 (so `curl`/release binaries were frozen
  at v0.1.3). The Intel target now cross-compiles on the Apple-Silicon `macos-14`
  runner. No code changes vs 0.1.7.

## [0.1.7] — 2026-07-05

### Added
- **Notifications.** When an off-screen agent finishes or asks for input, wta
  rings the terminal bell and marks it for review (`◆`), with a "N need you"
  count in the menu bar. Viewing the agent clears it.
- **`.wta/teardown.sh` hook.** Mirror of `setup.sh`; runs on `wta rm` inside the
  worktree before it's removed — stop containers, free ports, etc.

### Fixed
- **Untracked files now show in the diff and the sidebar +/- counts.** Files an
  agent *created* were previously invisible.
- **Force-kill warns about unpushed commits** ("⚠ N unpushed commits will be lost
  too") before discarding a branch's committed-but-unpushed work.
- **`git worktree prune` before every add** — self-heals stale worktree claims so
  creation no longer fails with "already used by worktree at <missing-path>".

## [0.1.6] — 2026-07-04

### Added
- **Colored live Preview.** The Preview tab captures with `tmux capture-pane -e`
  and renders the agent's real ANSI colors inline — no need to attach.
- **Preview scroll mode.** The first `Shift+↑` snapshots the full scrollback so
  you can page back through history; `Esc` returns to live output.
- **Branch-picker windowing** — the `b`/`--base` picker scrolls around the cursor
  (selection stays visible) and shows a "no matching branches" empty state.

### Fixed
- Width/unicode-aware truncation of sidebar rows, so long or CJK task/branch names
  no longer overflow the pane.

## [0.1.5] — 2026-07-04

### Added
- **`wta fanout <name> -n N -- <prompt>`** — spawn N agents on the same prompt,
  then compare with `wta matrix` and merge the winner. The front half of a
  spawn → compare → merge loop.

### Fixed
- **Per-repo namespacing.** tmux sessions and `~/.wta` state/order are now keyed
  by repo, so the same agent name in two repos no longer collides (previously a
  silent session/state corruption).
- **`push` no longer leaks context files.** Injected files (`CLAUDE.local.md`,
  `.env`, …) are excluded from the commit, so they can't land in a PR.
- `stop` now records an `exited` status, so the Telegram bridge stops reporting a
  stopped agent as running.

## [0.1.4] — 2026-07-04

### Fixed
- Killing from the dashboard handles dirty worktrees via a force-confirm prompt,
  and `rm` is tolerant of stale/ghost state (always cleans up its state file).
- The dashboard is scoped to the current repo.

## [0.1.3] — 2026-07-02

### Added
- **Quick-send (`i`)** — send one line to a Ready agent without attaching, with a
  hardened send (echo-confirm + submit-confirm).
- **Auto-dismiss** of Claude's per-folder trust prompt on a fresh worktree
  (`WTA_AUTO_TRUST`, strict match, startup-scoped).

### Changed
- Git diffstat moved off the render loop (cache + cadence) for a smoother UI.

## [0.1.2] — 2026-07-02

### Added
- **Mergeability matrix** (`wta matrix` / `m`) — preview which agent branches
  conflict with each other and main *before* merging, via `git merge-tree`
  (read-only).

### Fixed
- `install-hooks` no longer clobbers existing Claude Code hooks (append + idempotent).
- Preview scroll clamping; bounded the status-hash map.

## [0.1.1] — 2026-07-02

### Added
- Reorder agents with `J`/`K`, persisted to `~/.wta/order.json`.

## [0.1.0] — 2026-07-02

Initial release: a keyboard-first TUI dashboard that runs a fleet of AI coding
agents in parallel — each in its own **git worktree + persistent tmux session**
on a dedicated tmux server. Attach/detach (`Ctrl-q`), a Preview/Diff view, live
status, `push`/PR, and `brew`/`curl`/`cargo` install.

[0.1.21]: https://github.com/zakrad/wta/releases/tag/v0.1.21
[0.1.20]: https://github.com/zakrad/wta/releases/tag/v0.1.20
[0.1.19]: https://github.com/zakrad/wta/releases/tag/v0.1.19
[0.1.18]: https://github.com/zakrad/wta/releases/tag/v0.1.18
[0.1.17]: https://github.com/zakrad/wta/releases/tag/v0.1.17
[0.1.16]: https://github.com/zakrad/wta/releases/tag/v0.1.16
[0.1.15]: https://github.com/zakrad/wta/releases/tag/v0.1.15
[0.1.14]: https://github.com/zakrad/wta/releases/tag/v0.1.14
[0.1.13]: https://github.com/zakrad/wta/releases/tag/v0.1.13
[0.1.12]: https://github.com/zakrad/wta/releases/tag/v0.1.12
[0.1.11]: https://github.com/zakrad/wta/releases/tag/v0.1.11
[0.1.10]: https://github.com/zakrad/wta/releases/tag/v0.1.10
[0.1.9]: https://github.com/zakrad/wta/releases/tag/v0.1.9
[0.1.8]: https://github.com/zakrad/wta/releases/tag/v0.1.8
[0.1.7]: https://github.com/zakrad/wta/releases/tag/v0.1.7
[0.1.6]: https://github.com/zakrad/wta/releases/tag/v0.1.6
[0.1.5]: https://github.com/zakrad/wta/releases/tag/v0.1.5
[0.1.4]: https://github.com/zakrad/wta/releases/tag/v0.1.4
[0.1.3]: https://github.com/zakrad/wta/releases/tag/v0.1.3
[0.1.2]: https://github.com/zakrad/wta/releases/tag/v0.1.2
[0.1.1]: https://github.com/zakrad/wta/releases/tag/v0.1.1
[0.1.0]: https://github.com/zakrad/wta/releases/tag/v0.1.0
