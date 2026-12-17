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

use tokio::process::Command;

/// Whether `key` is a host `pi` variable that must never reach a spawned `pi` under test:
/// the subagent marker and the host session pointers (`PI_SESSION_*`, incl. `PI_SESSION_FILE`).
fn is_host_pi_env_key(key: &str) -> bool {
    key == "PI_SUBAGENT_CHILD" || key.starts_with("PI_SESSION_")
}

/// Removes every host `PI_*` variable and every `PANEL_*` session-injection variable from
/// `command`, so the spawned `pi` starts fresh — for scenario12, as an unmanaged session
/// regardless of what the test shell exports.
pub fn scrub_host_pi_env(command: &mut Command) {
    for (key, _) in std::env::vars_os() {
        let key = key.to_string_lossy();
        if is_host_pi_env_key(&key) || key.starts_with("PANEL_") {
            command.env_remove(key.into_owned());
        }
    }
}

/// Removes the host `PI_*` variables from **this test process's** environment.
///
/// Scenarios 13/14 never build the `pi` command themselves — the in-process Worker's
/// `PiDriver` does, and that command inherits this process's environment. Scrubbing here is
/// therefore the only test-side seam, and it is sound for the same reason one [`crate::support::stack::Stack`]
/// per test binary is: each scenario is its own binary with exactly one test.
pub fn scrub_process_host_pi_env() {
    for (key, _) in std::env::vars_os() {
        let key = key.to_string_lossy();
        if is_host_pi_env_key(&key) {
            std::env::remove_var(key.into_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scrub_host_pi_env_removes_host_and_panel_vars_from_command() {
        std::env::set_var("PI_SUBAGENT_CHILD", "1");
        std::env::set_var("PI_SESSION_FILE", "/tmp/host-session.json");
        std::env::set_var("PI_SESSION_ID", "host-session");
        std::env::set_var("PANEL_SESSION_ID", "host-panel-session");
        std::env::set_var("PANEL_IPC_URL", "http://127.0.0.1:1");

        let mut command = Command::new("env");
        scrub_host_pi_env(&mut command);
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
        std::env::set_var("PI_SUBAGENT_CHILD", "1");
        std::env::set_var("PI_SESSION_FILE", "/tmp/host-session.json");

        scrub_process_host_pi_env();

        assert!(std::env::var("PI_SUBAGENT_CHILD").is_err());
        assert!(std::env::var("PI_SESSION_FILE").is_err());
    }
}
