//! Host `PI_*` environment hygiene for the scenarios that spawn a real `pi` CLI.
//!
//! A developer (or gate) shell that itself runs under `pi` exports host agent variables
//! (`PI_SUBAGENT_CHILD`, `PI_SESSION_FILE`, …). When those leak into a spawned real `pi`,
//! the panel bridge (`packages/pi-panel-bridge/src/config.ts`) classifies the child as a
//! subagent (`isSubagentChild`) and registers neither orchestrator tools nor the unmanaged
//! heartbeat — so a scenario times out waiting for the session it spawned. These helpers
//! scrub the host variables at the two seams a scenario can reach:
//!
//! - a directly built [`Command`] (scenario12's unmanaged `pi`), via [`scrub_host_pi_env`];
//! - this test process's own environment (scenarios 13/14, whose real `pi` is spawned by the
//!   in-process Worker's `PiDriver` and therefore inherits it), via
//!   [`scrub_process_host_pi_env`].

use std::ffi::OsString;

use tokio::process::Command;

/// Whether `key` is a host `pi` variable that must never reach a spawned `pi` under test:
/// the subagent marker and the host session pointers (`PI_SESSION_*`, incl. `PI_SESSION_FILE`).
fn is_host_pi_env_key(key: &str) -> bool {
    key == "PI_SUBAGENT_CHILD" || key.starts_with("PI_SESSION_")
}

/// The host `PI_*` variables currently present, collected up front so callers never mutate
/// the environment while iterating it (the Unix `environ` iterator is not mutation-safe).
fn host_pi_env_keys() -> Vec<OsString> {
    std::env::vars_os()
        .map(|(key, _)| key)
        .filter(|key| is_host_pi_env_key(&key.to_string_lossy()))
        .collect()
}

/// Removes every host `PI_*` variable and every `PANEL_*` session-injection variable from
/// `command`, so the spawned `pi` starts fresh — for scenario12, as an unmanaged session
/// regardless of what the test shell exports.
pub fn scrub_host_pi_env(command: &mut Command) {
    for key in std::env::vars_os().map(|(key, _)| key).filter(|key| {
        let key = key.to_string_lossy();
        is_host_pi_env_key(&key) || key.starts_with("PANEL_")
    }) {
        command.env_remove(key);
    }
}

/// Removes the host `PI_*` variables from **this test process's** environment.
///
/// Scenarios 13/14 never build the `pi` command themselves — the in-process Worker's
/// `PiDriver` does, and that command inherits this process's environment. Scrubbing here is
/// therefore the only test-side seam, and it is sound for the same reason one [`crate::support::stack::Stack`]
/// per test binary is: each scenario is its own binary with exactly one test.
pub fn scrub_process_host_pi_env() {
    for key in host_pi_env_keys() {
        std::env::remove_var(key);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// Both tests below mutate the same process-global env vars; cargo runs a module's unit
    /// tests in parallel threads, so they serialize on this lock to stay deterministic.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[tokio::test]
    async fn scrub_host_pi_env_removes_host_and_panel_vars_from_command() {
        let mut command = {
            let _env_guard = ENV_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::env::set_var("PI_SUBAGENT_CHILD", "1");
            std::env::set_var("PI_SESSION_FILE", "/tmp/host-session.json");
            std::env::set_var("PI_SESSION_ID", "host-session");
            std::env::set_var("PANEL_SESSION_ID", "host-panel-session");
            std::env::set_var("PANEL_IPC_URL", "http://127.0.0.1:1");

            // The command captures its scrubbed env eagerly, so the lock only has to cover the
            // synchronous mutation (it must not be held across the `await` below).
            let mut command = Command::new("env");
            scrub_host_pi_env(&mut command);
            command
        };
        let output = command.output().await.expect("env runs");

        let env = String::from_utf8_lossy(&output.stdout);
        assert!(!env.contains("PI_SUBAGENT_CHILD="), "leaked: {env}");
        assert!(!env.contains("PI_SESSION_FILE="), "leaked: {env}");
        assert!(!env.contains("PI_SESSION_ID="), "leaked: {env}");
        assert!(!env.contains("PANEL_SESSION_ID="), "leaked: {env}");
        assert!(!env.contains("PANEL_IPC_URL="), "leaked: {env}");
        // Unrelated variables must survive the scrub.
        assert!(env.contains("PATH="), "scrubbed too much: {env}");
    }

    #[test]
    fn scrub_process_host_pi_env_clears_host_vars() {
        let _env_guard = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::env::set_var("PI_SUBAGENT_CHILD", "1");
        std::env::set_var("PI_SESSION_FILE", "/tmp/host-session.json");

        scrub_process_host_pi_env();

        assert!(std::env::var("PI_SUBAGENT_CHILD").is_err());
        assert!(std::env::var("PI_SESSION_FILE").is_err());
    }
}
