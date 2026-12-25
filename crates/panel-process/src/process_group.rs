//! OS process-group hygiene for spawned supervised processes.
//!
//! A supervised session is not one process: a `pi` agent runs shell commands and tools as children,
//! and a Python SDK runner can shell out or fork a transport helper. Killing only the leader leaves
//! those descendants orphaned and still consuming the machine (and, for the runner, the quota the
//! timeout was meant to reclaim), so every supervisor spawns its child as the leader of a **new
//! process group** (`process_group(0)`) and terminates the whole group.
//!
//! `nix` wraps the syscall, which keeps the dependent crates free of `unsafe`.

/// Signal every process in `process_group_id` to terminate immediately.
///
/// `process_group_id` is the pid of the group leader, which is why every caller spawns its child
/// with `process_group(0)`. Returns `true` when the signal was delivered; a dead or already-reaped
/// group reports `false` and is not an error, because that is the state the caller wanted.
#[cfg(unix)]
pub fn terminate_process_group(process_group_id: u32) -> bool {
    use nix::sys::signal::{killpg, Signal};
    use nix::unistd::Pid;

    let Ok(pid) = i32::try_from(process_group_id) else {
        return false;
    };
    killpg(Pid::from_raw(pid), Signal::SIGKILL).is_ok()
}

/// Gracefully terminate `pid` and its process group (`SIGTERM` -> wait `grace` -> `SIGKILL`).
///
/// Returns `true` once `pid` is confirmed dead (or was already dead). Refuses to signal `0` or
/// the current process itself.
#[cfg(unix)]
pub fn terminate_pid_or_group_graceful(pid: u32, grace: std::time::Duration) -> bool {
    use nix::sys::signal::Signal;

    use crate::{is_process_alive, wait_until_process_dead};

    if pid == 0 || pid == std::process::id() {
        return false;
    }
    if !is_process_alive(pid) {
        return true;
    }
    signal_group_or_pid(pid, Signal::SIGTERM);
    if wait_until_process_dead(pid, grace) {
        return true;
    }
    signal_group_or_pid(pid, Signal::SIGKILL);
    wait_until_process_dead(pid, std::time::Duration::from_secs(2))
}

#[cfg(unix)]
fn signal_group_or_pid(raw_pid: u32, signal: nix::sys::signal::Signal) -> bool {
    use nix::sys::signal::{kill, killpg};
    use nix::unistd::Pid;

    let Ok(pid) = i32::try_from(raw_pid) else {
        return false;
    };
    let pg_ok = killpg(Pid::from_raw(pid), signal).is_ok();
    if pg_ok {
        return true;
    }
    kill(Pid::from_raw(pid), signal).is_ok()
}

/// Non-Unix platforms have no process groups to signal; the child is still killed through
/// `kill_on_drop`, which is the fallback every caller relies on.
#[cfg(not(unix))]
pub fn terminate_process_group(_process_group_id: u32) -> bool {
    false
}

/// Non-Unix fallback for [`terminate_process_group`].
#[cfg(not(unix))]
pub fn terminate_pid_or_group_graceful(_pid: u32, _grace: std::time::Duration) -> bool {
    false
}

/// The group assertions below assert death through [`crate::is_process_alive`], whose `/proc` state
/// probe only Linux has. Gating the tests on `unix` instead would compile them on macOS and fail
/// every assertion there, so the gate is the platform the probe actually works on.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use super::*;
    use crate::{is_process_alive, wait_until_process_dead};

    /// Long enough for the group to die, short enough that a regression fails the suite instead of
    /// hanging it.
    const TIMEOUT: Duration = Duration::from_secs(5);

    #[test]
    fn terminates_a_whole_group_including_descendants() {
        let dir = tempfile::tempdir().expect("tempdir");
        let descendant_file = dir.path().join("descendant.pid");
        let mut leader = Command::new("bash")
            .arg("-c")
            .arg(format!(
                "sleep 120 & echo $! > {} ; wait",
                descendant_file.display()
            ))
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn group leader");
        let leader_pid = leader.id();

        let deadline = Instant::now() + TIMEOUT;
        while !descendant_file.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let descendant_pid: u32 = std::fs::read_to_string(&descendant_file)
            .expect("descendant pid file")
            .trim()
            .parse()
            .expect("descendant pid");
        assert!(is_process_alive(leader_pid) && is_process_alive(descendant_pid));

        assert!(
            terminate_process_group(leader_pid),
            "the group leader's pid is the group id"
        );
        let _ = leader.wait();
        assert!(
            wait_until_process_dead(leader_pid, TIMEOUT),
            "group leader is gone"
        );
        // Under a container's PID 1 the descendant is killed but never reaped, so it stays a zombie:
        // it is dead, even though its `/proc` entry outlives it.
        assert!(
            wait_until_process_dead(descendant_pid, TIMEOUT),
            "the leader's descendants die with the group"
        );
    }

    #[test]
    fn signalling_a_dead_group_reports_false() {
        assert!(!terminate_process_group(u32::MAX));
    }

    #[test]
    fn graceful_termination_kills_live_setsid_process_group_and_ignores_invalid() {
        assert!(!terminate_pid_or_group_graceful(
            0,
            Duration::from_millis(50)
        ));
        assert!(!terminate_pid_or_group_graceful(
            std::process::id(),
            Duration::from_millis(50)
        ));
        assert!(terminate_pid_or_group_graceful(
            u32::MAX,
            Duration::from_millis(50)
        ));

        let mut child = Command::new("bash")
            .arg("-c")
            .arg("trap '' TERM; sleep 120")
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn child");
        let pid = child.id();
        assert!(is_process_alive(pid));
        assert!(terminate_pid_or_group_graceful(
            pid,
            Duration::from_millis(100)
        ));
        let _ = child.wait();
        assert!(wait_until_process_dead(pid, TIMEOUT));
    }
}
