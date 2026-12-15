//! One-command global installer and status inspector for `UnmanagedAgentBridge` plugins
//! (`pi`, OpenCode, and Antigravity).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

/// Result of installing/updating all three runtime bridges under a target `HOME`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeInstallReport {
    pub pi_settings_path: PathBuf,
    pub opencode_plugin_path: PathBuf,
    pub antigravity_plugin_dir: PathBuf,
}

/// Installation & IPC discovery status for each runtime bridge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeStatusReport {
    pub pi_installed: bool,
    pub opencode_installed: bool,
    pub antigravity_installed: bool,
    pub ipc_addr_present: bool,
    pub ipc_token_present: bool,
    pub ipc_addr: Option<String>,
}

/// Idempotently install or update global bridge configs for `pi`, OpenCode, and Antigravity
/// under `home_dir` without clobbering unrelated user plugins or settings.
pub fn install_bridges(
    home_dir: &Path,
    workspace_or_packages_root: &Path,
) -> io::Result<BridgeInstallReport> {
    let packages_dir = resolve_packages_dir(workspace_or_packages_root);
    let pi_entry = packages_dir.join("pi-panel-bridge/src/index.ts");
    let unmanaged_dir = packages_dir.join("panel-unmanaged-bridge");

    // 1. pi (~/.pi/agent/settings.json)
    let pi_settings_path = home_dir.join(".pi/agent/settings.json");
    install_pi_settings(&pi_settings_path, &pi_entry)?;

    // 2. OpenCode (~/.config/opencode/plugins/panel-unmanaged-bridge.ts)
    let opencode_dir = home_dir.join(".config/opencode/plugins");
    fs::create_dir_all(&opencode_dir)?;
    let opencode_plugin_path = opencode_dir.join("panel-unmanaged-bridge.ts");
    let opencode_entry = unmanaged_dir.join("src/opencode.ts");
    let opencode_wrapper = format!(
        "// Managed by `panel-worker install-bridges`\nexport {{ default, createOpenCodePanelPlugin }} from {:?};\n",
        opencode_entry.to_string_lossy()
    );
    fs::write(&opencode_plugin_path, opencode_wrapper)?;

    // 3. Antigravity (~/.gemini/config/plugins/panel-bridge/{plugin.json,hooks.json,mcp_config.json})
    let agy_dir = home_dir.join(".gemini/config/plugins/panel-bridge");
    fs::create_dir_all(&agy_dir)?;

    let plugin_json = json!({
        "name": "panel-bridge",
        "version": "0.1.0",
        "description": "ADeck panel unmanaged agent bridge (hooks + Stdio MCP)",
        "hooks": "./hooks.json",
        "mcpServers": "./mcp_config.json"
    });
    fs::write(
        agy_dir.join("plugin.json"),
        serde_json::to_string_pretty(&plugin_json)? + "\n",
    )?;

    let hook_cmd = format!(
        "node {:?}",
        unmanaged_dir
            .join("src/antigravity/hook-runner.ts")
            .to_string_lossy()
    );
    let hooks_json = json!({
        "hooks": {
            "SessionStart": [{ "hooks": [{ "type": "command", "command": hook_cmd }] }],
            "PreInvocation": [{ "hooks": [{ "type": "command", "command": hook_cmd }] }],
            "PreToolUse": [{ "hooks": [{ "type": "command", "command": hook_cmd }] }],
            "PostToolUse": [{ "hooks": [{ "type": "command", "command": hook_cmd }] }],
            "Stop": [{ "hooks": [{ "type": "command", "command": hook_cmd }] }]
        }
    });
    fs::write(
        agy_dir.join("hooks.json"),
        serde_json::to_string_pretty(&hooks_json)? + "\n",
    )?;

    let mcp_server_path = unmanaged_dir
        .join("src/antigravity/mcp-server.ts")
        .to_string_lossy()
        .to_string();
    let mcp_config = json!({
        "mcpServers": {
            "panel-bridge": {
                "command": "node",
                "args": [mcp_server_path]
            }
        }
    });
    fs::write(
        agy_dir.join("mcp_config.json"),
        serde_json::to_string_pretty(&mcp_config)? + "\n",
    )?;

    Ok(BridgeInstallReport {
        pi_settings_path,
        opencode_plugin_path,
        antigravity_plugin_dir: agy_dir,
    })
}

/// Inspect global bridge installation state and local `~/.panel/ipc.*` reachability.
pub fn bridges_status(home_dir: &Path) -> BridgeStatusReport {
    let pi_settings_path = home_dir.join(".pi/agent/settings.json");
    let pi_installed = fs::read_to_string(&pi_settings_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|val| val.get("extensions")?.as_array().cloned())
        .is_some_and(|exts| {
            exts.iter()
                .filter_map(|v| v.as_str())
                .any(|s| s.contains("pi-panel-bridge"))
        });

    let opencode_installed = home_dir
        .join(".config/opencode/plugins/panel-unmanaged-bridge.ts")
        .is_file();

    let agy_dir = home_dir.join(".gemini/config/plugins/panel-bridge");
    let antigravity_installed = agy_dir.join("plugin.json").is_file()
        && agy_dir.join("hooks.json").is_file()
        && agy_dir.join("mcp_config.json").is_file();

    let ipc_addr = fs::read_to_string(home_dir.join(".panel/ipc.addr"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let ipc_token_present = home_dir.join(".panel/ipc.token").is_file();

    BridgeStatusReport {
        pi_installed,
        opencode_installed,
        antigravity_installed,
        ipc_addr_present: ipc_addr.is_some(),
        ipc_token_present,
        ipc_addr,
    }
}

fn resolve_packages_dir(root: &Path) -> PathBuf {
    let candidate = root.join("packages");
    if candidate.is_dir() {
        candidate
    } else {
        root.to_path_buf()
    }
}

fn install_pi_settings(settings_path: &Path, pi_entry: &Path) -> io::Result<()> {
    if let Some(parent) = settings_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut root = match fs::read_to_string(settings_path) {
        Ok(raw) => serde_json::from_str::<Value>(&raw).unwrap_or_else(|_| json!({})),
        Err(err) if err.kind() == io::ErrorKind::NotFound => json!({}),
        Err(err) => return Err(err),
    };
    if !root.is_object() {
        root = json!({});
    }
    let entry_str = pi_entry.to_string_lossy().to_string();
    let obj = root.as_object_mut().expect("object");
    let extensions = obj
        .entry("extensions")
        .or_insert_with(|| Value::Array(Vec::new()));
    if !extensions.is_array() {
        *extensions = Value::Array(Vec::new());
    }
    let arr = extensions.as_array_mut().expect("array");
    if !arr.iter().any(|v| v.as_str() == Some(&entry_str)) {
        // Remove any older pi-panel-bridge entry before adding the current path.
        arr.retain(|v| !v.as_str().is_some_and(|s| s.contains("pi-panel-bridge")));
        arr.push(Value::String(entry_str));
    }
    fs::write(settings_path, serde_json::to_string_pretty(&root)? + "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_bridges_is_idempotent_preserves_existing_plugins_and_reports_status() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join("packages/pi-panel-bridge/src")).expect("pi dir");
        fs::create_dir_all(repo.join("packages/panel-unmanaged-bridge/src/antigravity"))
            .expect("unmanaged dir");

        // Pre-seed unrelated user pi extension and OpenCode plugin.
        fs::create_dir_all(home.join(".pi/agent")).expect("pi agent dir");
        fs::write(
            home.join(".pi/agent/settings.json"),
            serde_json::to_string_pretty(&json!({
                "theme": "dark",
                "extensions": ["/user/custom-ext.ts"]
            }))
            .expect("json"),
        )
        .expect("seed settings");
        fs::create_dir_all(home.join(".config/opencode/plugins")).expect("oc dir");
        fs::write(
            home.join(".config/opencode/plugins/user-plugin.ts"),
            "// keep me\n",
        )
        .expect("seed oc plugin");

        let before = bridges_status(&home);
        assert!(!before.pi_installed);
        assert!(!before.opencode_installed);
        assert!(!before.antigravity_installed);

        let report = install_bridges(&home, &repo).expect("install first");
        assert!(report.pi_settings_path.is_file());
        assert!(report.opencode_plugin_path.is_file());
        assert!(report.antigravity_plugin_dir.join("hooks.json").is_file());

        // Second run is idempotent and preserves unrelated user entries.
        let _ = install_bridges(&home, &repo).expect("install second");
        let settings: Value = serde_json::from_str(
            &fs::read_to_string(&report.pi_settings_path).expect("read settings"),
        )
        .expect("parse settings");
        assert_eq!(settings["theme"], "dark");
        let exts = settings["extensions"].as_array().expect("extensions");
        assert_eq!(exts.len(), 2);
        assert_eq!(exts[0], "/user/custom-ext.ts");
        assert!(home
            .join(".config/opencode/plugins/user-plugin.ts")
            .is_file());

        let after = bridges_status(&home);
        assert!(after.pi_installed);
        assert!(after.opencode_installed);
        assert!(after.antigravity_installed);
        assert!(!after.ipc_addr_present);
    }
}
