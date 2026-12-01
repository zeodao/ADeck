//! Process liveness probes that give the same answer on a bare-metal host and in a container.
//!
//! A supervisor asserts "the process is gone" after it terminates a group, and the obvious probe —
//! "does `/proc/{pid}` exist?" — is wrong in exactly the environment panel's tests run in. On a
//! bare-metal Linux host PID 1 is `systemd`, which reaps every orphan, so a killed descendant's
//! `/proc` entry disappears within milliseconds. Inside a container or sandbox PID namespace PID 1 is
//! usually a shell or a supervisor that never calls `wait`, so the same descendant is killed but
//! stays a **zombie**: the process is dead, yet `/proc/{pid}` lives on until someone reaps it.
//! Asserting on the bare-metal behaviour alone makes a whole suite pass locally and hang for its
//! full timeout in CI.
//!
//! [`is_process_alive`] therefore reads the process *state*, not the directory: a zombie (`Z`) or a
//! dead (`X`) process has already stopped running, so it is reported dead. Every `panel` supervisor
//! and every process-group test uses this one probe instead of its own `/proc` check.

use std::time::{Duration, Instant};

/// How long [`wait_until_process_dead`] sleeps between probes.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// True while `pid` is a process that can still run code.
///
/// Returns `false` when the pid does not exist, and — the part a plain `/proc/{pid}` existence check
/// gets wrong — when the pid exists only as a zombie (`Z`) or dead (`X`/`x`) entry, which is how a
/// killed descendant looks under a container's PID 1.
///
/// On Linux the state is the token following the **final** `')'` of `/proc/{pid}/stat`: the process
/// name in front of it is user-controlled and may itself contain spaces and parentheses, so the
/// first `')'` is not a safe delimiter.
pub fn is_process_alive(pid: u32) -> bool {
    platform::is_alive(pid)
}

/// True once `pid` is no longer alive, polling until `timeout` elapses.
///
/// `timeout` is a deadline, not a sleep: a process that is already gone (or that dies immediately)
/// returns `true` without waiting. Returns `false` when the process is still alive at the deadline,
/// so a caller can tell "terminated in time" from "still there, escalate".
pub fn wait_until_process_dead(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !is_process_alive(pid) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep(POLL_INTERVAL.min(deadline - now));
    }
}

/// The Linux probe: the state byte of `/proc/{pid}/stat`.
#[cfg(target_os = "linux")]
mod platform {
    use std::io::ErrorKind;

    /// A pid whose `/proc/{pid}/stat` cannot be read but *exists* is still a live pid: the kernel
    /// only hides an entry for a pid that is gone, so any error other than "not found" (a hardened
    /// `hidepid` mount, a permission race) is treated as alive rather than as evidence of death.
    pub(super) fn is_alive(pid: u32) -> bool {
        let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat,
            Err(error) => return error.kind() != ErrorKind::NotFound,
        };
        is_live_state(state_token(&stat))
    }

    /// The state token of a `/proc/{pid}/stat` line: everything after the final `')'`, whose first
    /// character is the state (`R`, `S`, `D`, `Z`, `X`, …) and whose remainder holds the counters.
    ///
    /// `comm` is the process name wrapped in parentheses and may contain `)` itself, so the *last*
    /// `')'` is the only reliable delimiter. A line without a `')'` is not a stat line at all.
    pub(super) fn state_token(stat: &str) -> Option<char> {
        let comm_end = stat.rfind(')')?;
        stat[comm_end + 1..].trim_start().chars().next()
    }

    /// `Z` (zombie: killed, waiting to be reaped) and `X`/`x` (dead) have stopped executing; every
    /// other state, including `D`/`T`, still describes a loaded process.
    fn is_live_state(state: Option<char>) -> bool {
        match state {
            Some('Z' | 'X' | 'x') => false,
            Some(_) => true,
            // No parseable state means no evidence of a running process.
            None => false,
        }
    }
}

/// A Unix without `/proc`: signal 0 probes existence without delivering anything. It cannot see a
/// zombie, which stays visible to `kill` until its parent reaps it, so callers on those platforms
/// must rely on the timeout in [`super::wait_until_process_dead`].
#[cfg(all(unix, not(target_os = "linux")))]
mod platform {
    use nix::errno::Errno;
    use nix::sys::signal::kill;
    use nix::unistd::Pid;

    pub(super) fn is_alive(pid: u32) -> bool {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        match kill(Pid::from_raw(pid), None) {
            Ok(()) => true,
            // `ESRCH`: no such process. `EPERM`: it exists, it just is not ours to signal.
            Err(Errno::ESRCH) => false,
            Err(_) => true,
        }
    }
}

/// Non-Unix platforms have no portable, `unsafe`-free liveness probe; like
/// [`crate::process_group::terminate_process_group`], they report "not alive" so the caller falls
/// back to `kill_on_drop` instead of waiting on a probe that cannot answer.
#[cfg(not(unix))]
mod platform {
    pub(super) fn is_alive(_pid: u32) -> bool {
        false
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::path::Path;
    use std::process::{Command, Stdio};

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(5);

    #[test]
    fn the_running_process_is_alive() {
        assert!(is_process_alive(std::process::id()));
    }

    #[test]
    fn a_nonexistent_pid_is_not_alive() {
        assert!(!is_process_alive(u32::MAX));
    }

    /// The kernel keeps `/proc/{pid}/stat` for a killed child until its parent reaps it, and under a
    /// container's PID 1 that is forever. The zombie is dead even though its entry is not.
    #[test]
    fn a_killed_child_is_dead_while_it_waits_to_be_reaped() {
        let mut child = Command::new("sleep")
            .arg("120")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleeper");
        let pid = child.id();
        assert!(is_process_alive(pid), "the child starts out alive");

        child.kill().expect("kill the child");
        let stat = wait_for_stat(pid, |stat| platform::state_token(stat) == Some('Z'));
        assert!(
            Path::new(&format!("/proc/{pid}/stat")).exists(),
            "the zombie's /proc entry outlives the process: {stat}"
        );
        assert!(!is_process_alive(pid), "a zombie cannot run: {stat}");
        assert!(wait_until_process_dead(pid, TIMEOUT));

        child.wait().expect("reap the child");
        assert!(!is_process_alive(pid), "a reaped child is gone");
    }

    /// `comm` is user-controlled and may contain `)`; only the final `')'` delimits it. A process
    /// named `x)Z` would look like a zombie to a parser that stops at the first `')'`.
    #[test]
    fn a_process_name_that_imitates_a_zombie_is_still_alive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("x)Z");
        std::fs::write(&script, "#!/bin/sh\nwhile :; do sleep 1; done\n").expect("write script");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("make the script executable");
        }
        let mut child = {
            let mut attempts = 0;
            loop {
                match Command::new(&script)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    Ok(child) => break child,
                    // Under parallel `cargo test`, another test thread can `fork()` while
                    // `std::fs::write` still holds the script's write fd, causing a brief
                    // Linux `ETXTBSY` until that sibling `exec`s.
                    Err(err)
                        if err.kind() == std::io::ErrorKind::ExecutableFileBusy
                            && attempts < 10 =>
                    {
                        attempts += 1;
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) => panic!("spawn the oddly named process: {err:?}"),
                }
            }
        };
        let pid = child.id();

        let stat = wait_for_stat(pid, |stat| stat.contains("(x)Z)"));
        assert!(
            stat.contains("(x)Z)"),
            "the kernel reports the name verbatim: {stat}"
        );
        assert!(
            is_process_alive(pid),
            "the state token follows the *final* ')': {stat}"
        );

        child.kill().expect("kill the process");
        child.wait().expect("reap the process");
    }

    #[test]
    fn waiting_on_a_live_process_gives_up_at_the_deadline() {
        assert!(
            !wait_until_process_dead(std::process::id(), Duration::from_millis(100)),
            "the current process is alive right now"
        );
    }

    #[test]
    fn waiting_on_a_missing_process_returns_immediately() {
        let started = Instant::now();
        assert!(wait_until_process_dead(u32::MAX, TIMEOUT));
        assert!(
            started.elapsed() < TIMEOUT,
            "a missing pid must not burn the timeout"
        );
    }

    /// Poll `/proc/{pid}/stat` until `ready` accepts it, panicking with the last line it saw.
    fn wait_for_stat(pid: u32, ready: impl Fn(&str) -> bool) -> String {
        let path = format!("/proc/{pid}/stat");
        let deadline = Instant::now() + TIMEOUT;
        let mut last = String::from("<unreadable>");
        while Instant::now() < deadline {
            if let Ok(stat) = std::fs::read_to_string(&path) {
                if ready(&stat) {
                    return stat;
                }
                last = stat;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        panic!("pid {pid}'s /proc stat never settled; last line: {last}");
    }
}
