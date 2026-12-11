//! PID 1 for OpenShell sandboxes on Proxmox, plus the contract the driver
//! uses to configure it.
//!
//! The init prepares the guest the way OpenShell's sandbox runtime needs it,
//! starts `openshell-sandbox` with the workload
//! identity, and stays PID 1: it reaps orphans, forwards stop requests and
//! shuts the guest down when the runtime exits.

pub mod paths;
pub mod plan;

#[cfg(target_os = "linux")]
pub mod netlink;
#[cfg(target_os = "linux")]
pub mod setup;
#[cfg(target_os = "linux")]
pub mod supervise;
#[cfg(target_os = "linux")]
pub mod vm;
