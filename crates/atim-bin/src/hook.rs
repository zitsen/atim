use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;

#[cfg(unix)]
use std::os::unix::io::AsRawFd;

/// Run the Atim Hook — Claude Code SessionStart hook.
///
/// Claude Code invokes this at the start of each session, piping a JSON
/// payload to stdin with `{ "session_id": "uuid" }`.
///
/// The hook:
///   1. Reads the JSON from stdin
///   2. Validates the session_id
///   3. Gets the current tmux window_id via `tmux display-message`
///   4. Writes the mapping to `session_map.json` atomically
pub fn run_hook(cmd: HookCommand) -> Result<(), Box<dyn std::error::Error>> {
    match cmd {
        HookCommand::Install => {
            install_hook();
            Ok(())
        }
        HookCommand::Run => run(),
    }
}

pub enum HookCommand {
    Install,
    Run,
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    let input = input.trim().to_string();

    if input.is_empty() {
        return Err("no input from stdin".into());
    }

    let payload: serde_json::Value = serde_json::from_str(&input)?;
    let session_id = payload
        .get("session_id")
        .and_then(|v| v.as_str())
        .ok_or("missing session_id field")?;

    if !is_valid_uuid(session_id) {
        return Err(format!("invalid session_id format: {session_id}").into());
    }

    // Only sessions running inside a tmux pane map to an atim window. The hook
    // is registered globally, so it also fires for sessions launched outside
    // tmux (for example SDK workers spawned by an orchestrator); those have
    // no window and must not write a mapping.
    let session_cwd = payload.get("cwd").and_then(|v| v.as_str());
    let Some(window_id) = get_tmux_window_id(session_cwd)? else {
        return Ok(());
    };

    let map_path = session_map_path();
    let mut map: HashMap<String, String> = if map_path.exists() {
        let data = std::fs::read_to_string(&map_path)?;
        serde_json::from_str(&data).unwrap_or_default()
    } else {
        HashMap::new()
    };

    map.insert(window_id, session_id.to_string());
    atomic_write_json(&map_path, &map)?;

    Ok(())
}

/// Resolve the tmux window this hook runs in, or `None` when the session is
/// not inside a tmux pane, the pane cannot be queried, or its directory does
/// not match the session's cwd.
///
/// Without a pane target, `tmux display-message` answers for the active
/// client's window — so a session outside tmux would be mapped onto whatever
/// window happens to be focused. Target `$TMUX_PANE` and verify the pane's
/// path against the session cwd before trusting the window id.
fn get_tmux_window_id(
    session_cwd: Option<&str>,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    let pane = std::env::var("TMUX_PANE").ok().filter(|p| !p.is_empty());
    let in_tmux = pane.is_some()
        || std::env::var("TMUX")
            .map(|v| !v.is_empty())
            .unwrap_or(false);
    // On unix, neither variable set means the session is not inside a tmux
    // pane (e.g. an SDK worker launched by an orchestrator). On Windows psmux
    // may not export them, so fall through to the pane-path check below.
    if !in_tmux && cfg!(unix) {
        return Ok(None);
    }

    // psmux ships a `tmux` alias on Windows, so "tmux" works on both
    // platforms. ATIM_TMUX_BINARY overrides for custom installs.
    let binary = std::env::var("ATIM_TMUX_BINARY").unwrap_or_else(|_| "tmux".to_string());
    let mut cmd = std::process::Command::new(&binary);
    cmd.args(["display-message", "-p"]);
    // Target the pane the hook is running in. Without -t, tmux resolves the
    // window against the active client's current window, which is a different
    // window whenever the session has more than one — /clear would then bind
    // the new session to the wrong window.
    if let Some(pane) = &pane {
        cmd.args(["-t", pane]);
    }
    cmd.arg("#{window_id}\t#{pane_current_path}");
    let output = cmd.output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        eprintln!("warning: not in tmux? {stderr}");
        return Ok(None);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stdout = stdout.trim();
    let (window_id, pane_path) = stdout.split_once('\t').unwrap_or((stdout, ""));
    if window_id.is_empty() || window_id == "unknown" {
        return Ok(None);
    }

    // A pane whose directory differs from the session's cwd means the tmux
    // environment was inherited by a process running elsewhere (e.g. an
    // orchestrator started from a tmux window) — do not bind that window.
    if let (Some(cwd), false) = (session_cwd, pane_path.is_empty())
        && !same_dir(cwd, pane_path)
    {
        return Ok(None);
    }

    Ok(Some(window_id.to_string()))
}

fn same_dir(a: &str, b: &str) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

fn session_map_path() -> PathBuf {
    if let Ok(dir) = std::env::var("ATIM_DIR") {
        PathBuf::from(dir).join("session_map.json")
    } else {
        let home = home::home_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
        home.join(".atim").join("session_map.json")
    }
}

fn is_valid_uuid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != 5 {
        return false;
    }
    parts
        .iter()
        .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_hexdigit()))
}

fn atomic_write_json(path: &PathBuf, data: &HashMap<String, String>) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(data)?;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let tmp_path = path.with_extension("tmp");
    let file = std::fs::File::create(&tmp_path)?;
    #[cfg(unix)]
    {
        let fd = file.as_raw_fd();
        unsafe { libc::flock(fd, libc::LOCK_EX) };
        std::fs::write(&tmp_path, &json)?;
        file.sync_all()?;
        unsafe { libc::flock(fd, libc::LOCK_UN) };
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&tmp_path, &json)?;
    }
    drop(file);

    std::fs::rename(&tmp_path, path)?;
    Ok(())
}

fn install_hook() {
    let hook_dir = config_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("claude")
        .join("hooks");

    let hook_path = hook_dir.join("SessionStart");
    let binary_path = std::env::current_exe().ok();

    if std::fs::create_dir_all(&hook_dir).is_err() {
        eprintln!("Could not create hook directory: {:?}", hook_dir);
        std::process::exit(1);
    }

    match &binary_path {
        Some(path) => {
            // Legacy script location, kept for setups that point settings at it.
            let script = format!("#!/bin/sh\nexec {} hook\n", path.display());
            if std::fs::write(&hook_path, &script).is_err() {
                eprintln!("Could not write hook script to {:?}", hook_path);
                std::process::exit(1);
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ =
                    std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755));
            }
            println!("Hook script installed at {:?}", hook_path);

            // Claude Code reads hooks from ~/.claude/settings.json — register
            // the SessionStart hook there so /clear and resume fire it.
            match register_claude_session_hook(path) {
                Ok(true) => println!("SessionStart hook registered in Claude settings"),
                Ok(false) => println!("SessionStart hook already registered in Claude settings"),
                Err(e) => {
                    eprintln!("Could not register the SessionStart hook in Claude settings: {e}");
                    std::process::exit(1);
                }
            }
        }
        None => {
            eprintln!("Could not determine binary path");
            std::process::exit(1);
        }
    }
}

/// Add `{"type":"command","command":"<atim> hook"}` to
/// `hooks.SessionStart` in Claude Code's settings.json without touching the
/// rest of the file. Returns whether an entry was added.
fn register_claude_session_hook(exe: &std::path::Path) -> Result<bool, Box<dyn std::error::Error>> {
    let settings_dir = std::env::var("CLAUDE_CONFIG_DIR")
        .ok()
        .map(PathBuf::from)
        .or_else(|| home::home_dir().map(|h| h.join(".claude")))
        .ok_or("cannot determine Claude config directory")?;
    register_hook_in_settings(&settings_dir.join("settings.json"), exe)
}

/// Add the SessionStart hook entry to the settings file at `path`.
fn register_hook_in_settings(
    path: &std::path::Path,
    exe: &std::path::Path,
) -> Result<bool, Box<dyn std::error::Error>> {
    let mut root: serde_json::Value = if path.exists() {
        serde_json::from_str(&std::fs::read_to_string(path)?)?
    } else {
        serde_json::json!({})
    };
    let obj = root
        .as_object_mut()
        .ok_or("settings.json root is not an object")?;
    if !obj.contains_key("hooks") {
        obj.insert("hooks".into(), serde_json::json!({}));
    }
    let hooks = obj
        .get_mut("hooks")
        .and_then(|v| v.as_object_mut())
        .ok_or("settings.json hooks is not an object")?;
    if !hooks.contains_key("SessionStart") {
        hooks.insert("SessionStart".into(), serde_json::json!([]));
    }
    let list = hooks
        .get_mut("SessionStart")
        .and_then(|v| v.as_array_mut())
        .ok_or("settings.json hooks.SessionStart is not an array")?;

    let command = format!("'{}' hook", exe.display());
    let already = list.iter().any(|entry| {
        entry
            .get("hooks")
            .and_then(|h| h.as_array())
            .is_some_and(|hs| {
                hs.iter().any(|h| {
                    h.get("command").and_then(|c| c.as_str()).is_some_and(|c| {
                        c == command || (c.ends_with(" hook") && c.contains("atim"))
                    })
                })
            })
    });
    if already {
        return Ok(false);
    }

    list.push(serde_json::json!({
        "hooks": [{ "type": "command", "command": command }]
    }));
    let serialized = serde_json::to_string_pretty(&root)?;
    atomic_write_text(path, &serialized)?;
    Ok(true)
}

fn atomic_write_text(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

fn config_dir() -> Option<PathBuf> {
    std::env::var("XDG_CONFIG_HOME")
        .ok()
        .map(PathBuf::from)
        .or_else(|| home::home_dir().map(|h| h.join(".config")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_register_hook_in_settings_adds_and_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("atim-hook-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        std::fs::write(
            &path,
            r#"{"env":{"X":"1"},"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"x"}]}]}}"#,
        )
        .unwrap();
        let exe = std::path::Path::new("/home/me/.local/bin/atim");
        assert!(register_hook_in_settings(&path, exe).unwrap());

        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["env"]["X"], "1");
        assert!(v["hooks"]["PreToolUse"].is_array());
        assert_eq!(
            v["hooks"]["SessionStart"][0]["hooks"][0]["command"],
            "'/home/me/.local/bin/atim' hook"
        );

        // Second run adds nothing.
        assert!(!register_hook_in_settings(&path, exe).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
