//! `panel-worker` daemon entry point.
//!
//! This binary is the M4 process `docs/specs/m4-panel-worker.md` describes: one long-lived daemon on
//! the developer's work PC that holds every outbound payload to the three-layer
//! [`Sanitizer`](panel_worker::sanitizer::Sanitizer), keeps a local SQLite WAL queue so no event is
//! lost while the Hub is unreachable, serves the loopback IPC surface for `pi-panel-bridge`, and
//! drives the local `pi` agent through Stage 2 exploration/comparison, Stage 3 implementation and
//! Stage 4 acceptance.
//!
//! All of that is assembled by [`panel_worker::daemon::Daemon`]; this file only reads the
//! configuration, reports a startup failure in a way an operator can act on, and waits for
//! `Ctrl-C`/`SIGTERM`.
//!
//! | Variable | Required | Meaning |
//! | :--- | :--- | :--- |
//! | `PANEL_HUB_URL` | yes* | Hub base URL, e.g. `https://hub.example.com` |
//! | `PANEL_WORKER_ID` | yes* | this Worker's identity (`workers.worker_id` on the Hub) |
//! | `PANEL_NODE_TOKEN` | yes* | the Worker `Node Token` the Hub issued |
//! | `PANEL_PI_BINARY` | yes* | resolved absolute path of the `pi` executable |
//! | `PANEL_WORKER_CONFIG` | no | path to `worker.toml` / `worker.json` (defaults to `~/.panel/worker.toml`) |
//! | `PANEL_REPO_ROOT` | fallback | bound repository when no config file defines `[[projects]]` |
//! | `PANEL_PROJECT_ID` | fallback | project id when no config file defines `[[projects]]` |
//! | `PANEL_MAX_CONCURRENT_SESSIONS` | no | global concurrency cap across Stage 2/3 sessions (default `4`) |
//! | `PANEL_BRIDGE_EXTENSION` | no | path to `pi-panel-bridge/src/index.ts` loaded via `--extension` |
//! | `PANEL_HUB_CA_CERT` | no | PEM root CA of the enterprise TLS proxy |
//! | `PANEL_IPC_PORT` | no | loopback port for `local_ipc`; default `0` (ephemeral) |
//! | `PANEL_TARGET_BRANCH` | no | local branch a Stage 4 sign-off merges into; default `main` |
//! | `PANEL_ACCEPTANCE_CMDS` | no | Stage 4 `global_acceptance_cmds` (JSON array, `;;`, newline, or CSV) |
//!
//! (*May also be supplied in `worker.toml` / `worker.json`.)
//!
//! `HOME` must be set: the offline queue, the `0600` IPC token and every worktree live under
//! `~/.panel`, and the daemon refuses to fall back to the working directory. Send `SIGHUP` to
//! hot-reload `worker.toml` and re-sync projects with the Hub.
//!
//! ```text
//! PANEL_HUB_URL=https://hub.example.com \
//! PANEL_WORKER_ID=work-wsl-01 \
//! PANEL_NODE_TOKEN=node_… \
//! PANEL_REPO_ROOT=$HOME/work/adopt-a-pet \
//! PANEL_PROJECT_ID=project_9d31c0f4 \
//! PANEL_PI_BINARY=/usr/local/bin/pi \
//!   panel-worker
//! ```

use std::error::Error;
use std::ffi::OsString;
use std::path::PathBuf;

use panel_worker::daemon::{
    load_worker_config_file, Daemon, DaemonConfig, PI_BINARY_ENV, SANDBOX_MODE_ENV,
    WORKER_CONFIG_ENV, WORKER_CONFIG_FILE, WORKTREES_DIR_ENV,
};
use panel_worker::{
    bridges_status, format_doctor_report_text, inspect_project_health, run_sandbox_exec_from_args,
    DoctorConfig, SandboxMode, SandboxProbeStatus, SANDBOX_EXEC_SUBCOMMAND,
};

fn main() -> Result<(), Box<dyn Error>> {
    let raw_args: Vec<OsString> = std::env::args_os().collect();
    if raw_args.get(1).and_then(|s| s.to_str()) == Some(SANDBOX_EXEC_SUBCOMMAND) {
        if let Err(err) = run_sandbox_exec_from_args(&raw_args[2..]) {
            eprintln!("panel-worker {SANDBOX_EXEC_SUBCOMMAND}: {err}");
            std::process::exit(126);
        }
        return Ok(());
    }

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async_main())
}

async fn async_main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    if let Some(cmd) = args.next() {
        match cmd.as_str() {
            "doctor" => {
                let mut json_mode = false;
                let mut config_path: Option<PathBuf> = None;
                while let Some(arg) = args.next() {
                    match arg.as_str() {
                        "--json" => json_mode = true,
                        "--config" => {
                            let val = args.next().ok_or("`--config` requires a path")?;
                            config_path = Some(PathBuf::from(val));
                        }
                        other => {
                            eprintln!("panel-worker doctor: unknown option `{other}`");
                            std::process::exit(2);
                        }
                    }
                }
                return run_doctor_cli(json_mode, config_path);
            }
            "install-bridges" => {
                let home = panel_worker::panel_home_dir()
                    .and_then(|p| p.parent().map(|h| h.to_path_buf()))
                    .or_else(|| std::env::var_os("HOME").map(std::path::PathBuf::from))
                    .ok_or("HOME is not set")?;
                let root = std::env::current_dir()?;
                let report = panel_worker::install_bridges(&home, &root)?;
                println!("Installed unmanaged bridges:");
                println!("  pi: {}", report.pi_extension_dir.display());
                println!("  opencode: {}", report.opencode_plugin_path.display());
                println!("  antigravity: {}", report.antigravity_plugin_dir.display());
                return Ok(());
            }
            "bridges-status" => {
                let home = std::env::var_os("HOME")
                    .map(std::path::PathBuf::from)
                    .ok_or("HOME is not set")?;
                let status = panel_worker::bridges_status(&home);
                println!("Unmanaged bridge status:");
                println!(
                    "  pi: {}",
                    if status.pi_installed {
                        "installed"
                    } else {
                        "missing"
                    }
                );
                println!(
                    "  opencode: {}",
                    if status.opencode_installed {
                        "installed"
                    } else {
                        "missing"
                    }
                );
                println!(
                    "  antigravity: {}",
                    if status.antigravity_installed {
                        "installed"
                    } else {
                        "missing"
                    }
                );
                println!(
                    "  ipc.addr: {}",
                    status.ipc_addr.as_deref().unwrap_or("missing")
                );
                println!(
                    "  ipc.token: {}",
                    if status.ipc_token_present {
                        "present"
                    } else {
                        "missing"
                    }
                );
                return Ok(());
            }
            other => {
                eprintln!("panel-worker: unknown subcommand `{other}`");
                std::process::exit(2);
            }
        }
    }

    let config = match DaemonConfig::from_env() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("panel-worker: {error}");
            std::process::exit(2);
        }
    };
    let projects = config.effective_projects();
    println!(
        "panel-worker {} — hub {} as worker {} ({} project(s), max_concurrent_sessions={})",
        env!("CARGO_PKG_VERSION"),
        config.hub_base_url,
        config.worker_id,
        projects.len(),
        config.max_concurrent_sessions
    );
    for project in &projects {
        println!(
            "  project {} ({:?}) -> {} [target={}]",
            project.project_id,
            project.name,
            project.repo_root.display(),
            project.target_branch
        );
    }

    let daemon = Daemon::start(config).await?;
    println!(
        "panel-worker: loopback IPC on {} (token {})",
        daemon.ipc().base_url(),
        daemon.ipc().token_path().display()
    );
    println!("panel-worker: connecting to the Hub; events are buffered until it answers");

    // The signal itself is `panel-process`'s: `Ctrl-C` and `SIGTERM` both stop the link, the IPC
    // server and every managed session together. What stops is this binary's business.
    daemon.run(panel_process::shutdown_signal()).await;
    println!("panel-worker: stopped");
    Ok(())
}

fn run_doctor_cli(json_mode: bool, explicit_config: Option<PathBuf>) -> Result<(), Box<dyn Error>> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let panel_dir = home.join(".panel");
    let config_path = explicit_config
        .or_else(|| {
            std::env::var(WORKER_CONFIG_ENV)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| {
            let candidate = panel_dir.join(WORKER_CONFIG_FILE);
            candidate.exists().then_some(candidate)
        });

    let file_cfg = match &config_path {
        Some(path) => Some(load_worker_config_file(path, &home)?),
        None => None,
    };

    let sandbox_mode = std::env::var(SANDBOX_MODE_ENV)
        .ok()
        .and_then(|v| v.parse::<SandboxMode>().ok())
        .or_else(|| file_cfg.as_ref().and_then(|c| c.sandbox_mode))
        .unwrap_or(SandboxMode::Auto);
    let sandbox_probe = SandboxProbeStatus::probe();
    let pi_binary_path = std::env::var(PI_BINARY_ENV)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| file_cfg.as_ref().and_then(|c| c.pi_binary_path.clone()))
        .unwrap_or_else(|| PathBuf::from("pi"));
    let worktrees_dir = std::env::var(WORKTREES_DIR_ENV)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| file_cfg.as_ref().and_then(|c| c.worktrees_dir.clone()))
        .unwrap_or_else(|| panel_dir.join("worktrees"));

    let bridges = bridges_status(&home);

    let mut project_targets: Vec<(String, PathBuf, Vec<String>)> = file_cfg
        .as_ref()
        .map(|cfg| {
            cfg.projects
                .iter()
                .map(|p| {
                    (
                        p.project_id.clone(),
                        p.repo_root.clone(),
                        p.acceptance_cmds.clone(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    if project_targets.is_empty() {
        let cwd = std::env::current_dir()?;
        project_targets.push(("local".to_string(), cwd, Vec::new()));
    }

    let mut project_reports = Vec::with_capacity(project_targets.len());
    for (project_id, repo_root, acceptance_cmds) in &project_targets {
        let doc_cfg = DoctorConfig {
            repo_root: repo_root.clone(),
            worktrees_dir: Some(worktrees_dir.clone()),
            acceptance_cmds: acceptance_cmds.clone(),
            sandbox_mode,
            sandbox_probe: Some(sandbox_probe.clone()),
            pi_binary_path: Some(pi_binary_path.clone()),
            commit_sha: None,
            project_id: Some(project_id.clone()),
            home_dir: None,
        };
        let findings = inspect_project_health(&doc_cfg);
        project_reports.push((project_id.clone(), repo_root.clone(), findings));
    }

    if json_mode {
        let payload = serde_json::json!({
            "workstation": {
                "sandbox_mode": sandbox_mode,
                "landlock_supported": sandbox_probe.supported,
                "landlock_detail": sandbox_probe.detail,
                "bridges": {
                    "pi_installed": bridges.pi_installed,
                    "opencode_installed": bridges.opencode_installed,
                    "antigravity_installed": bridges.antigravity_installed,
                    "ipc_token_present": bridges.ipc_token_present,
                },
            },
            "projects": project_reports
                .iter()
                .map(|(id, root, findings)| {
                    serde_json::json!({
                        "project_id": id,
                        "repo_root": root,
                        "findings": findings,
                    })
                })
                .collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!(
            "Workstation: sandbox={sandbox_mode}, landlock={} ({}), bridges(pi={}, opencode={}, antigravity={})",
            sandbox_probe.supported,
            sandbox_probe.detail,
            bridges.pi_installed,
            bridges.opencode_installed,
            bridges.antigravity_installed,
        );
        for (id, root, findings) in &project_reports {
            println!("Project `{id}` ({}):", root.display());
            print!("{}", format_doctor_report_text(findings));
        }
    }

    Ok(())
}
