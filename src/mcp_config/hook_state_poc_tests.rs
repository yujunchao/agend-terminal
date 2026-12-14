use super::*;

fn tmp(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "agend-hookpoc-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// Windows hook exe: Claude Code runs hook commands through bash, which
/// eats unquoted backslashes. The Windows branch must emit forward slashes
/// only. Exercised via the pure fn so it runs on Linux CI too.
#[test]
fn shell_safe_exe_path_windows_uses_forward_slashes() {
    let out = shell_safe_exe_path(r"C:\Users\x\.cargo\bin\agend-terminal.exe", true);
    assert_eq!(out, "C:/Users/x/.cargo/bin/agend-terminal.exe");
    assert!(!out.contains('\\'), "no backslash may survive: {out}");
}

#[test]
fn shell_safe_exe_path_quotes_paths_with_spaces() {
    assert_eq!(
        shell_safe_exe_path(r"C:\Program Files\agend\agend-terminal.exe", true),
        "\"C:/Program Files/agend/agend-terminal.exe\""
    );
    assert_eq!(
        shell_safe_exe_path("/opt/my tools/agend-terminal", false),
        "\"/opt/my tools/agend-terminal\""
    );
}

#[test]
fn shell_safe_exe_path_posix_passthrough() {
    assert_eq!(
        shell_safe_exe_path("/home/u/.cargo/bin/agend-terminal", false),
        "/home/u/.cargo/bin/agend-terminal"
    );
}

/// The platform wrapper never emits a backslash on the current host (on
/// Windows that is the bug fixed here; on unix there are none to begin with).
#[test]
fn hook_command_exe_has_no_backslash_on_this_platform() {
    let exe = std::env::current_exe().unwrap();
    assert!(!hook_command_exe(&exe).contains('\\'));
    assert!(!current_hook_exe().contains('\\'));
}

/// Upgrade path: a settings file written by the old code carries the
/// backslash form. Upsert must REPLACE it (marker match is on the
/// subcommand, not the exe), leaving exactly one entry per event — the new
/// shell-safe one — never two.
#[test]
fn upsert_state_hooks_replaces_legacy_backslash_entry() {
    let dir = tmp("legacy-bs");
    let path = dir.join(".claude").join("settings.local.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let legacy = r"C:\Users\x\.cargo\bin\agend-terminal.exe hook-event --instance agent-x";
    let legacy_entry =
        json!({"hooks": [{"type": "command", "command": legacy, "async": true, "timeout": 10}]});
    std::fs::write(
        &path,
        serde_json::to_string(&json!({
            "hooks": {"Stop": [legacy_entry.clone()], "PreToolUse": [legacy_entry]}
        }))
        .unwrap(),
    )
    .unwrap();

    upsert_state_hooks(&path, "agent-x").unwrap();

    let cfg: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let expected = format!("{} hook-event --instance agent-x", current_hook_exe());
    for (ev, groups) in cfg["hooks"].as_object().unwrap() {
        let ours: Vec<_> = groups
            .as_array()
            .unwrap()
            .iter()
            .filter(|g| g.to_string().contains("hook-event --instance"))
            .collect();
        assert_eq!(ours.len(), 1, "{ev}: exactly one of our entries");
        let cmd = ours[0]["hooks"][0]["command"].as_str().unwrap();
        assert_eq!(cmd, expected, "{ev}: new shell-safe command");
        assert!(!cmd.contains('\\'), "{ev}: no backslash left: {cmd}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// #hook-state-poc: the hooks upsert is merge-preserving at all three
/// levels (top-level keys / other events / foreign entries under the same
/// event) and idempotent (re-run replaces our marker entry, no
/// duplicates). Observe-only contract pinned: async:true on every entry.
#[test]
fn upsert_state_hooks_merge_preserving_and_idempotent() {
    let dir = tmp("merge");
    let path = dir.join(".claude").join("settings.local.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    // Pre-existing user content: a foreign top-level key, a foreign hook
    // event, and a foreign entry under an event we also wire.
    std::fs::write(
        &path,
        serde_json::to_string(&json!({
            "permissions": {"allow": ["Bash(ls *)"]},
            "hooks": {
                "FileChanged": [{"matcher": "*.rs", "hooks": [{"type": "command", "command": "user-watcher"}]}],
                "Stop": [{"hooks": [{"type": "command", "command": "user-stop-bell"}]}],
            }
        }))
        .unwrap(),
    )
    .unwrap();

    upsert_state_hooks(&path, "agent-x").unwrap();
    upsert_state_hooks(&path, "agent-x").unwrap(); // idempotent re-run

    let cfg: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    // Foreign top-level key preserved.
    assert_eq!(cfg["permissions"]["allow"][0], "Bash(ls *)");
    // Foreign event preserved.
    assert_eq!(cfg["hooks"]["FileChanged"][0]["matcher"], "*.rs");
    // Foreign entry under a shared event preserved + exactly ONE of ours.
    let stop = cfg["hooks"]["Stop"].as_array().unwrap();
    assert!(stop
        .iter()
        .any(|g| g.to_string().contains("user-stop-bell")));
    assert_eq!(
        stop.iter()
            .filter(|g| g.to_string().contains("hook-event --instance"))
            .count(),
        1,
        "idempotent: exactly one of our entries after re-run"
    );
    // Observe-only contract: every injected entry is async.
    for ev in ["PreToolUse", "Notification", "Stop"] {
        let ours = cfg["hooks"][ev]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g.to_string().contains("hook-event --instance"))
            .unwrap_or_else(|| panic!("our entry present for {ev}"));
        assert_eq!(ours["hooks"][0]["async"], true, "{ev} must be async");
        assert!(
            ours["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .contains("--instance agent-x"),
            "instance embedded for attribution"
        );
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// #2413 Phase D (agy): the agy hooks upsert writes per-workspace
/// `.agents/hooks.json` with agy's OWN event keys mapped to the
/// CLAUDE-compatible `--event` the shadow server already understands (so
/// Evidence + reducer are reused unchanged). Agy has no tool-granularity hooks
/// (t-…93090-0: live probe + dogfood — see fn doc), so only the two it fires
/// are wired: PreInvocation→UserPromptSubmit, Stop→Stop. Merge-preserving,
/// idempotent, and self-healing (a stale agend-shadow reporter under a RETIRED
/// key — the old PreTool/PostTool — is stripped on re-configure) while ownership
/// is PRECISE (name=="agend-shadow", not a bare command substring), so an
/// operator hook that merely mentions the marker text in its command survives
/// (#2451 data-loss fix). Reverse-mutation: break EVENT_MAP (e.g.
/// PreInvocation→"X") → the `--event UserPromptSubmit` assert fails; emit a
/// claude KEY (PreToolUse) → the agy-key lookup + "no claude key" assert fail;
/// drop the global strip/prune → the stale-PreTool self-heal assert fails;
/// widen ownership back to the command substring → the operator-mentions-marker
/// preserve assert fails.
#[test]
fn upsert_agy_state_hooks_maps_events_merges_and_is_idempotent() {
    let dir = tmp("agy-hooks");
    let path = dir.join(".agents").join("hooks.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    // Pre-existing: operator hook under a shared event (Stop) + a foreign
    // event (SessionStart, with a 2nd operator hook whose COMMAND mentions the
    // marker but whose NAME is not ours — reviewer-6 #2451 data-loss
    // counterexample, MUST survive) + a STALE agend-shadow reporter under a
    // RETIRED key (PreTool, as older code wrote) that self-healing must strip.
    std::fs::write(
        &path,
        serde_json::to_string(&json!({
            "hooks": {
                "Stop": [{"name": "user-bell", "command": "say done"}],
                "SessionStart": [
                    {"name": "user-greet", "command": "echo hi"},
                    {"name": "operator-mentions-marker",
                     "command": "printf 'hook-event --instance is documented here'"},
                ],
                "PreTool": [{"name": "agend-shadow",
                             "command": "/x hook-event --instance old --event PreToolUse"}],
            }
        }))
        .unwrap(),
    )
    .unwrap();

    upsert_agy_state_hooks(&path, "agent-x").unwrap();
    upsert_agy_state_hooks(&path, "agent-x").unwrap(); // idempotent re-run

    let cfg: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();

    for (agy_ev, claude_ev) in [("PreInvocation", "UserPromptSubmit"), ("Stop", "Stop")] {
        let arr = cfg["hooks"][agy_ev]
            .as_array()
            .unwrap_or_else(|| panic!("event {agy_ev} present"));
        let ours: Vec<_> = arr
            .iter()
            .filter(|e| {
                e["command"]
                    .as_str()
                    .is_some_and(|c| c.contains("hook-event --instance"))
            })
            .collect();
        assert_eq!(ours.len(), 1, "{agy_ev}: exactly one of ours after re-run");
        let cmd = ours[0]["command"].as_str().unwrap();
        assert!(
            cmd.contains("--instance agent-x"),
            "{agy_ev}: instance embedded"
        );
        assert!(
            cmd.contains(&format!("--event {claude_ev}")),
            "{agy_ev} → --event {claude_ev}; got {cmd}"
        );
    }
    // Merge-preserving: operator + foreign entries survive.
    let stop = cfg["hooks"]["Stop"].as_array().unwrap();
    assert!(
        stop.iter().any(|e| e["command"] == "say done"),
        "operator Stop hook preserved"
    );
    assert_eq!(cfg["hooks"]["SessionStart"][0]["command"], "echo hi");
    // #2451 data-loss fix: an operator hook whose COMMAND mentions the marker
    // but whose NAME is not ours MUST survive (ownership is name-based, not a
    // command substring). reviewer-6's counterexample, locked in.
    let ss = cfg["hooks"]["SessionStart"].as_array().unwrap();
    assert!(
        ss.iter().any(|e| e["name"] == "operator-mentions-marker"),
        "operator hook mentioning the marker text in its command must be preserved"
    );
    // No tool granularity: PreTool/PostTool are not mapped, and the stale
    // agend-shadow reporter under the retired PreTool key is self-healed away
    // (its only entry was ours → stripped → the empty event pruned).
    assert!(
        cfg["hooks"].get("PreTool").is_none() && cfg["hooks"].get("PostTool").is_none(),
        "retired tool-hook keys absent (dead mapping removed + stale entry self-healed)"
    );
    // agy config must use AGY event KEYS, never claude's.
    assert!(
        cfg["hooks"].get("PreToolUse").is_none() && cfg["hooks"].get("UserPromptSubmit").is_none(),
        "agy hooks.json must key on agy events (PreInvocation), not claude's"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// #hook-state-poc: flag OFF (default) → configure_claude writes NO hooks
/// key at all — zero behavior change without AGEND_HOOK_STATE_POC=1.
/// The flag is now deployed FLEET-WIDE (the shadow experiment), so the
/// test must clear it explicitly — same env-false-fail class as the
/// AGEND_RESTART_HANDOFF fix in #1964 (a fleet agent's inherited env must
/// not flip the contract under test).
#[test]
// #2014: shares AGEND_HOOK_STATE_POC with hook_shadow's env test. Also serialized
// against `shadow_observer` because this test now drives the AGEND_SHADOW_OBSERVER=0
// kill-switch (the plane is default-ON since the graduate), which other shadow tests
// also flip.
#[serial_test::serial(hook_state_poc, shadow_observer)]
fn hooks_not_injected_without_flag() {
    // Serialize the process-global env flips; restore before asserting so a panic can't
    // leak them to other tests. The serial groups + local mutex coordinate the shared
    // AGEND_HOOK_STATE_POC / AGEND_SHADOW_OBSERVER vars across tests.
    static GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _g = GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let prev = std::env::var("AGEND_HOOK_STATE_POC").ok();
    std::env::remove_var("AGEND_HOOK_STATE_POC");
    // The Shadow Observer is now default-ON, and its `|| shadow::enabled()` gate also
    // drives hook injection — so prove the no-hooks path with BOTH flags off: the
    // explicit `=0` kill-switch (an absent var would now mean ON).
    let prev_shadow = std::env::var("AGEND_SHADOW_OBSERVER").ok();
    std::env::set_var("AGEND_SHADOW_OBSERVER", "0");

    let dir = tmp("flag-off");
    // configure_claude needs a git repo; it git-inits itself.
    let result = configure_claude(&dir, &dir, Some("agent-y"));
    if let Some(v) = prev {
        std::env::set_var("AGEND_HOOK_STATE_POC", v);
    }
    match prev_shadow {
        Some(v) => std::env::set_var("AGEND_SHADOW_OBSERVER", v),
        None => std::env::remove_var("AGEND_SHADOW_OBSERVER"),
    }
    result.unwrap();
    let cfg: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(dir.join(".claude/settings.local.json")).unwrap(),
    )
    .unwrap();
    assert!(
        cfg.get("hooks").is_none(),
        "no hooks without the PoC flag, got {cfg}"
    );
    assert!(cfg.get("mcpServers").is_some(), "mcp config still written");
    std::fs::remove_dir_all(&dir).ok();
}
