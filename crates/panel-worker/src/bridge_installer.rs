//! One-command global installer and status inspector for `UnmanagedAgentBridge` plugins
//! (`pi`, OpenCode, and Antigravity).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

/// Result of installing/updating all three runtime bridges under a target `HOME`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeInstallReport {
    pub pi_extension_dir: PathBuf,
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

    // Install real copies under the runtime's own directories instead of pointing global configs at
    // this source checkout. That keeps the bridges working after the repo moves or is rebuilt.
    // 1. pi (~/.pi/agent/extensions/pi-panel-bridge)
    let pi_extension_dir = home_dir.join(".pi/agent/extensions/pi-panel-bridge");
    install_bridge_package(&packages_dir.join("pi-panel-bridge"), &pi_extension_dir)?;
    let pi_settings_path = home_dir.join(".pi/agent/settings.json");
    cleanup_legacy_pi_extension_entries(&pi_settings_path)?;

    // 2. OpenCode (~/.config/opencode/plugins/panel-unmanaged-bridge.ts)
    let unmanaged_pkg_src = packages_dir.join("panel-unmanaged-bridge");
    let unmanaged_installed_dir = home_dir.join(".panel/bridges/panel-unmanaged-bridge");
    install_bridge_package(&unmanaged_pkg_src, &unmanaged_installed_dir)?;
    let opencode_dir = home_dir.join(".config/opencode/plugins");
    fs::create_dir_all(&opencode_dir)?;
    let opencode_plugin_path = opencode_dir.join("panel-unmanaged-bridge.ts");
    let opencode_entry = unmanaged_installed_dir.join("src/opencode.ts");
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
        unmanaged_installed_dir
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

    let mcp_server_path = unmanaged_installed_dir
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
        pi_extension_dir,
        pi_settings_path,
        opencode_plugin_path,
        antigravity_plugin_dir: agy_dir,
    })
}

/// Inspect global bridge installation state and local `~/.panel/ipc.*` reachability.
pub fn bridges_status(home_dir: &Path) -> BridgeStatusReport {
    let pi_installed = home_dir
        .join(".pi/agent/extensions/pi-panel-bridge/src/index.ts")
        .is_file();

    let unmanaged_installed_dir = home_dir.join(".panel/bridges/panel-unmanaged-bridge");
    let opencode_installed = home_dir
        .join(".config/opencode/plugins/panel-unmanaged-bridge.ts")
        .is_file()
        && unmanaged_installed_dir.join("src/opencode.ts").is_file();

    let agy_dir = home_dir.join(".gemini/config/plugins/panel-bridge");
    let antigravity_installed = agy_dir.join("plugin.json").is_file()
        && agy_dir.join("hooks.json").is_file()
        && agy_dir.join("mcp_config.json").is_file()
        && unmanaged_installed_dir
            .join("src/antigravity/hook-runner.ts")
            .is_file()
        && unmanaged_installed_dir
            .join("src/antigravity/mcp-server.ts")
            .is_file();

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

fn install_bridge_package(src_pkg: &Path, dest: &Path) -> io::Result<()> {
    let src_dir = src_pkg.join("src");
    if !src_dir.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("bridge source directory missing: {}", src_dir.display()),
        ));
    }
    if dest.exists() {
        fs::remove_dir_all(dest)?;
    }
    fs::create_dir_all(dest)?;
    let package_json = src_pkg.join("package.json");
    if package_json.is_file() {
        fs::copy(&package_json, dest.join("package.json"))?;
    }
    copy_dir_follow(&src_dir, &dest.join("src"))?;

    // Copy only declared runtime dependencies so the installed bridge is self-contained without
    // dragging devDependencies along.
    if let Ok(raw) = fs::read_to_string(&package_json) {
        if let Ok(value) = serde_json::from_str::<Value>(&raw) {
            if let Some(deps) = value.get("dependencies").and_then(Value::as_object) {
                for dep in deps.keys() {
                    let dep_src = src_pkg.join("node_modules").join(dep);
                    if !dep_src.exists() {
                        return Err(io::Error::new(
                            io::ErrorKind::NotFound,
                            format!(
                                "runtime dependency {dep} missing for bridge at {}",
                                src_pkg.display()
                            ),
                        ));
                    }
                    copy_dir_follow(&dep_src, &dest.join("node_modules").join(dep))?;
                }
            }
        }
    }
    Ok(())
}

fn copy_dir_follow(src: &Path, dest: &Path) -> io::Result<()> {
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dest_path = dest.join(entry.file_name());
        let metadata = fs::metadata(&src_path)?;
        if metadata.is_dir() {
            copy_dir_follow(&src_path, &dest_path)?;
        } else if metadata.is_file() {
            fs::copy(&src_path, &dest_path)?;
        }
    }
    Ok(())
}

fn cleanup_legacy_pi_extension_entries(settings_path: &Path) -> io::Result<()> {
    let raw = match fs::read_to_string(settings_path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    let Ok(mut root) = serde_json::from_str::<Value>(&raw) else {
        return Ok(());
    };
    let Some(obj) = root.as_object_mut() else {
        return Ok(());
    };
    let Some(exts) = obj.get_mut("extensions").and_then(Value::as_array_mut) else {
        return Ok(());
    };
    let before = exts.len();
    exts.retain(|v| !v.as_str().is_some_and(|s| s.contains("pi-panel-bridge")));
    if exts.len() != before {
        fs::write(settings_path, serde_json::to_string_pretty(&root)? + "\n")?;
    }
    Ok(())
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
        fs::write(
            repo.join("packages/pi-panel-bridge/src/index.ts"),
            "export default function () {}\n",
        )
        .expect("pi entry");
        fs::write(
            repo.join("packages/pi-panel-bridge/package.json"),
            serde_json::to_string_pretty(&json!({
                "name": "pi-panel-bridge",
                "dependencies": { "typebox": "1.3.27" }
            }))
            .expect("json"),
        )
        .expect("pi package json");
        fs::create_dir_all(repo.join("packages/pi-panel-bridge/node_modules/typebox"))
            .expect("typebox dir");
        fs::write(
            repo.join("packages/pi-panel-bridge/node_modules/typebox/package.json"),
            "{}\n",
        )
        .expect("typebox package");

        let unmanaged = repo.join("packages/panel-unmanaged-bridge");
        fs::create_dir_all(unmanaged.join("src/antigravity")).expect("unmanaged dir");
        fs::write(
            unmanaged.join("src/opencode.ts"),
            "export default function () {}\n",
        )
        .expect("opencode entry");
        fs::write(
            unmanaged.join("src/antigravity/hook-runner.ts"),
            "// hook\n",
        )
        .expect("hook");
        fs::write(unmanaged.join("src/antigravity/mcp-server.ts"), "// mcp\n").expect("mcp");
        fs::write(
            unmanaged.join("package.json"),
            serde_json::to_string_pretty(&json!({ "name": "panel-unmanaged-bridge" }))
                .expect("json"),
        )
        .expect("unmanaged package json");

        // Pre-seed unrelated user pi extension, an old repo-pointing bridge entry, and an
        // unrelated OpenCode plugin.
        fs::create_dir_all(home.join(".pi/agent")).expect("pi agent dir");
        fs::write(
            home.join(".pi/agent/settings.json"),
            serde_json::to_string_pretty(&json!({
                "theme": "dark",
                "extensions": [
                    "/user/custom-ext.ts",
                    "/old/repo/packages/pi-panel-bridge/src/index.ts"
                ]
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
        assert!(report.pi_extension_dir.join("src/index.ts").is_file());
        assert!(report
            .pi_extension_dir
            .join("node_modules/typebox/package.json")
            .is_file());
        assert!(report.pi_settings_path.is_file());
        assert!(report.opencode_plugin_path.is_file());
        assert!(report.antigravity_plugin_dir.join("hooks.json").is_file());

        // The global configs must reference the installed copies, never the checkout.
        let settings: Value = serde_json::from_str(
            &fs::read_to_string(&report.pi_settings_path).expect("read settings"),
        )
        .expect("parse settings");
        assert_eq!(settings["theme"], "dark");
        let exts = settings["extensions"].as_array().expect("extensions");
        assert_eq!(exts.len(), 1);
        assert_eq!(exts[0], "/user/custom-ext.ts");
        let opencode_wrapper =
            fs::read_to_string(&report.opencode_plugin_path).expect("read oc wrapper");
        assert!(opencode_wrapper.contains(".panel/bridges/panel-unmanaged-bridge"));
        assert!(!opencode_wrapper.contains(&repo.to_string_lossy().to_string()));
        let hooks = fs::read_to_string(report.antigravity_plugin_dir.join("hooks.json"))
            .expect("read hooks");
        assert!(hooks.contains(".panel/bridges/panel-unmanaged-bridge"));
        assert!(!hooks.contains(&repo.to_string_lossy().to_string()));

        // Second run is idempotent and preserves unrelated user entries.
        let _ = install_bridges(&home, &repo).expect("install second");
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
