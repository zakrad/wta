//! The path wta writes into hooks and tmux keys, and checks for hooks that point at a
//! binary that is gone.
//!
//! `current_exe()` can be a versioned path (Homebrew's `Cellar/wta/<ver>/bin/wta`) or a
//! build dir (`target/release/wta`). An upgrade or a `cargo clean` deletes it, and every
//! hook that names it then fails with exit 127. So we write the PATH entry instead when
//! it is the same binary (e.g. `/opt/homebrew/bin/wta`), which survives upgrades.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The path to write into hooks / key bindings: the `wta` on PATH when it resolves to
/// this same binary, else `current_exe()`.
pub fn stable_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(pick_stable(&exe, std::env::var_os("PATH")))
}

/// `stable_exe()` as a string, falling back to a bare `wta`.
pub fn stable_exe_str() -> String {
    stable_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| "wta".into())
}

/// First `wta` on `path_var` whose canonical path equals `exe`'s, else `exe`.
fn pick_stable(exe: &Path, path_var: Option<OsString>) -> PathBuf {
    let Ok(real) = exe.canonicalize() else {
        return exe.to_path_buf();
    };
    let name = exe.file_name().map(|n| n.to_os_string()).unwrap_or_else(|| "wta".into());
    if let Some(pv) = path_var {
        for dir in std::env::split_paths(&pv) {
            if !dir.is_absolute() {
                continue; // a relative PATH entry depends on the hook's cwd
            }
            let cand = dir.join(&name);
            if cand.canonicalize().ok().as_deref() == Some(real.as_path()) {
                return cand;
            }
        }
    }
    exe.to_path_buf()
}

/// Is `bin` runnable? A path must exist and be executable; a bare name must be on PATH.
/// A leading `~/` or `$HOME/` is expanded; other `$VAR`s can't be judged, so they pass.
pub fn runnable(bin: &str) -> bool {
    let expanded = expand_home(bin, dirs::home_dir().as_deref());
    let bin = expanded.to_string_lossy();
    if bin.contains('$') {
        return true;
    }
    if bin.contains('/') {
        return is_exec(&expanded);
    }
    std::env::var_os("PATH")
        .map(|pv| std::env::split_paths(&pv).any(|d| is_exec(&d.join(bin.as_ref()))))
        .unwrap_or(false)
}

/// `bin` with a leading `~/` or `$HOME/` replaced by `home`.
fn expand_home(bin: &str, home: Option<&Path>) -> PathBuf {
    match (bin.strip_prefix("~/").or_else(|| bin.strip_prefix("$HOME/")), home) {
        (Some(rest), Some(h)) => h.join(rest),
        _ => PathBuf::from(bin),
    }
}

fn is_exec(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

/// If `cmd` is a wta hook command `<bin> <sub>` (bin's file name is `wta`), its bin.
/// `sub` is e.g. `status waiting` or `guard-check`. A prefix with shell syntax (an env
/// assignment, `cd x &&`, `;`) is not ours: we would drop it on rewrite.
pub fn hook_bin<'a>(cmd: &'a str, sub: &str) -> Option<&'a str> {
    let bin = cmd.trim().strip_suffix(sub)?.strip_suffix(' ')?.trim();
    let quoted = bin.len() >= 2
        && (bin.starts_with('\'') && bin.ends_with('\'') || bin.starts_with('"') && bin.ends_with('"'));
    let bin = if quoted {
        &bin[1..bin.len() - 1]
    } else {
        if bin.contains(|c: char| c.is_whitespace() || matches!(c, '=' | ';' | '&' | '|')) {
            return None;
        }
        bin
    };
    (Path::new(bin).file_name()? == "wta").then_some(bin)
}

/// The bin of any wta hook command (`wta status <state>` or `wta guard-check`).
pub fn any_hook_bin(cmd: &str) -> Option<&str> {
    if let Some(b) = hook_bin(cmd, "guard-check") {
        return Some(b);
    }
    let (head, state) = cmd.trim().rsplit_once(' ')?;
    hook_bin(cmd, &format!("status {state}")).filter(|_| head.ends_with(" status"))
}

/// A wta hook (`<bin> status <x>` / `<bin> guard-check`) whose bin is an absolute path
/// (after `~/` / `$HOME/` expansion) that is missing or not executable: it fails on
/// every event and makes doctor fail. A bare name depends on the PATH the hook runs
/// with, and a relative path on the hook's cwd (the project dir, not ours), so neither
/// is judged here.
fn dead_hook(cmd: &str) -> bool {
    any_hook_bin(cmd).is_some_and(|b| {
        expand_home(b, dirs::home_dir().as_deref()).is_absolute() && !runnable(b)
    })
}

/// Put `cmd` (= `<bin> <sub>`) into one hook event's group list. A wta entry with the
/// same `sub` but another bin (stale path) is rewritten in place; extra copies are
/// dropped. Other wta hooks in the event whose bin is gone (e.g. an old
/// `/old/wta status needs-input`) are dropped too; non-wta hooks and wta hooks whose
/// bin still runs are kept. When none exists, `new_group` is appended.
///
/// Limits: only the event being written is cleaned, and only absolute bins are judged
/// (see `dead_hook`), so a bare `wta` that is not on PATH or a dead hook in another
/// event stays (doctor still reports it).
pub fn upsert_hook(list: &mut Vec<serde_json::Value>, cmd: &str, sub: &str, new_group: serde_json::Value) {
    let mut placed = false;
    let mut emptied = vec![false; list.len()];
    for (i, g) in list.iter_mut().enumerate() {
        let Some(hs) = g.get_mut("hooks").and_then(|h| h.as_array_mut()) else { continue };
        let before = hs.len();
        hs.retain_mut(|h| {
            // exact match too, so a binary not named `wta` (e.g. `wta-dev`) stays idempotent
            let c = h.get("command").and_then(|c| c.as_str());
            let ours = c.is_some_and(|c| c == cmd || hook_bin(c, sub).is_some());
            if !ours {
                return !c.is_some_and(dead_hook);
            }
            if placed {
                return false;
            }
            h["command"] = serde_json::Value::String(cmd.to_string());
            placed = true;
            true
        });
        emptied[i] = hs.is_empty() && before > 0;
    }
    let mut i = 0;
    list.retain(|_| {
        i += 1;
        !emptied[i - 1]
    });
    if !placed {
        list.push(new_group);
    }
}

/// wta hook binaries in a Claude settings file that are missing or not executable.
pub fn broken_hook_bins(settings: &Path) -> Vec<String> {
    let Ok(bytes) = std::fs::read(settings) else { return Vec::new() };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) else { return Vec::new() };
    let mut out: Vec<String> = Vec::new();
    let Some(hooks) = v.get("hooks").and_then(|h| h.as_object()) else { return out };
    for groups in hooks.values().filter_map(|a| a.as_array()) {
        for hs in groups.iter().filter_map(|g| g.get("hooks").and_then(|h| h.as_array())) {
            for c in hs.iter().filter_map(|h| h.get("command").and_then(|c| c.as_str())) {
                if let Some(bin) = any_hook_bin(c) {
                    if !runnable(bin) && !out.iter().any(|b| b == bin) {
                        out.push(bin.to_string());
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wta-selfpath-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn make_exec(p: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(p, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn prefers_path_symlink_to_cellar_binary() {
        let d = tmp("pick");
        let cellar = d.join("Cellar/wta/0.4.4/bin");
        let bin = d.join("bin");
        std::fs::create_dir_all(&cellar).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let real = cellar.join("wta");
        make_exec(&real);
        std::os::unix::fs::symlink(&real, bin.join("wta")).unwrap();
        let other = d.join("other");
        std::fs::create_dir_all(&other).unwrap();
        make_exec(&other.join("wta")); // a different wta earlier on PATH: not ours

        let pv = std::env::join_paths([other.clone(), bin.clone()]).unwrap();
        assert_eq!(pick_stable(&real, Some(pv)), bin.join("wta"));
        // not on PATH → keep current_exe
        let pv = std::env::join_paths([other]).unwrap();
        assert_eq!(pick_stable(&real, Some(pv)), real);
        assert_eq!(pick_stable(&real, None), real);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn parses_hook_bins() {
        assert_eq!(hook_bin("/opt/bin/wta status waiting", "status waiting"), Some("/opt/bin/wta"));
        assert_eq!(hook_bin("/opt/bin/wta status running", "status waiting"), None);
        assert_eq!(hook_bin("/opt/bin/notwta status waiting", "status waiting"), None);
        assert_eq!(any_hook_bin("/x/wta status needs_input"), Some("/x/wta"));
        assert_eq!(any_hook_bin("/x/wta guard-check"), Some("/x/wta"));
        assert_eq!(any_hook_bin("wta status waiting"), Some("wta"));
        assert_eq!(any_hook_bin("echo hi"), None);
        assert_eq!(any_hook_bin("/x/wta foo waiting"), None);
        // shell prefixes are not ours
        assert_eq!(any_hook_bin("WTA_X=1 /x/wta status waiting"), None);
        assert_eq!(any_hook_bin("cd /x && /y/wta status waiting"), None);
        assert_eq!(any_hook_bin("'/a b/wta' guard-check"), Some("/a b/wta"));
    }

    #[test]
    fn runnable_expands_home_and_skips_vars() {
        assert!(runnable("$SOMEDIR/wta"));
        assert!(!runnable("/definitely/not/here/wta"));
        let h = Path::new("/h");
        assert_eq!(expand_home("~/.cargo/bin/wta", Some(h)), h.join(".cargo/bin/wta"));
        assert_eq!(expand_home("$HOME/bin/wta", Some(h)), h.join("bin/wta"));
        assert_eq!(expand_home("/x/wta", Some(h)), PathBuf::from("/x/wta"));
    }

    #[test]
    fn upsert_is_idempotent_for_other_bin_names() {
        let cmd = "/x/wta-dev status waiting";
        let group = json!({"hooks": [{"type": "command", "command": cmd}]});
        let mut list = Vec::new();
        upsert_hook(&mut list, cmd, "status waiting", group.clone());
        upsert_hook(&mut list, cmd, "status waiting", group);
        assert_eq!(list.len(), 1);
    }

    #[test]
    fn detects_broken_hook_bins() {
        let d = tmp("broken");
        let good = d.join("wta");
        make_exec(&good);
        let gone = d.join("target/release/wta");
        let s = d.join("settings.json");
        let v = json!({"hooks": {
            "Stop": [{"hooks": [{"type": "command", "command": format!("{} status waiting", gone.display())}]}],
            "Notification": [{"hooks": [{"type": "command", "command": format!("{} status needs_input", good.display())}]}],
            "PreToolUse": [{"hooks": [{"type": "command", "command": "echo hi"}]}],
        }});
        std::fs::write(&s, serde_json::to_vec(&v).unwrap()).unwrap();
        assert_eq!(broken_hook_bins(&s), vec![gone.to_string_lossy().into_owned()]);
        assert!(broken_hook_bins(&d.join("missing.json")).is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn upsert_drops_dead_wta_hooks_with_other_subs() {
        let d = tmp("dead");
        let live = d.join("live/wta");
        std::fs::create_dir_all(live.parent().unwrap()).unwrap();
        make_exec(&live);
        let noexec = d.join("noexec/wta");
        std::fs::create_dir_all(noexec.parent().unwrap()).unwrap();
        std::fs::write(&noexec, "#!/bin/sh\n").unwrap(); // exists, but mode 0644
        let gone = d.join("gone/wta");
        let live_other = format!("{} status stop", live.display());
        let mut list = vec![
            json!({"matcher": "x", "hooks": [
                {"type": "command", "command": "echo keep"},
                {"type": "command", "command": format!("{} status needs-input", gone.display())},
                {"type": "command", "command": live_other.clone()},
            ]}),
            json!({"hooks": [{"type": "command", "command": format!("{} status stop", gone.display())}]}),
            json!({"hooks": [{"type": "command", "command": format!("{} guard-check", noexec.display())}]}),
            json!({"hooks": [{"type": "command", "command": "wta status other"}]}), // bare name: not judged
            // relative: runs from the project dir, not ours → not judged
            json!({"hooks": [{"type": "command", "command": "./no/such/bin/wta status stop"}]}),
        ];
        let cmd = format!("{} status waiting", live.display());
        let group = json!({"hooks": [{"type": "command", "command": cmd.clone()}]});
        upsert_hook(&mut list, &cmd, "status waiting", group.clone());
        assert_eq!(list.len(), 4, "groups left empty by dead hooks are dropped: {list:?}");
        assert_eq!(list[0]["matcher"], "x");
        let first: Vec<&str> =
            list[0]["hooks"].as_array().unwrap().iter().map(|h| h["command"].as_str().unwrap()).collect();
        assert_eq!(first, vec!["echo keep", live_other.as_str()]);
        assert_eq!(list[1]["hooks"][0]["command"], "wta status other");
        assert_eq!(list[2]["hooks"][0]["command"], "./no/such/bin/wta status stop");
        assert_eq!(list[3]["hooks"][0]["command"], cmd.as_str());
        // idempotent
        upsert_hook(&mut list, &cmd, "status waiting", group);
        assert_eq!(list.len(), 4);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn upsert_rewrites_stale_entry_in_place() {
        let mut list = vec![
            json!({"hooks": [{"type": "command", "command": "echo keep"},
                             {"type": "command", "command": "/old/target/release/wta status waiting"}]}),
            json!({"hooks": [{"type": "command", "command": "/older/wta status waiting"}]}),
        ];
        let cmd = "/opt/homebrew/bin/wta status waiting";
        let group = json!({"hooks": [{"type": "command", "command": cmd}]});
        upsert_hook(&mut list, cmd, "status waiting", group.clone());
        assert_eq!(list.len(), 1, "duplicate stale group dropped");
        assert_eq!(list[0]["hooks"][0]["command"], "echo keep");
        assert_eq!(list[0]["hooks"][1]["command"], cmd);
        // idempotent
        upsert_hook(&mut list, cmd, "status waiting", group.clone());
        assert_eq!(list.len(), 1);
        // none present → appended
        let mut empty = Vec::new();
        upsert_hook(&mut empty, cmd, "status waiting", group);
        assert_eq!(empty.len(), 1);
    }
}
