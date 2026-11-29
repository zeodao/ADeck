//! `panel-worker` daemon entry point.
//!
//! The daemon is assembled ticket by ticket: `M4-T1` ships the three-layer outbound
//! [`panel_worker::Sanitizer`] and the project [`panel_worker::BaselineScanner`]; `M4-T2` adds the
//! enterprise-proxy `hub_link` and the loopback-only `local_ipc` server, which is when this binary
//! grows its real command surface (bind, poll, serve, reconcile).

fn main() {
    println!(
        "panel-worker {} — sanitizer + baseline scanner loaded (hub_link/local_ipc land in M4-T2)",
        env!("CARGO_PKG_VERSION")
    );
}
