//! The only boundary between the driver and Proxmox VE.
//!
//! The driver talks to Proxmox through the [`Pve`] trait. The production
//! implementation is [`node::NodePve`]: it reads through the local HTTP API
//! (cheap, safe to poll) and node-local files, and mutates through the root
//! CLIs, because some settings are root-only. Tests use [`fake::FakePve`].

pub mod api;
pub mod cli;
pub mod conf;
pub mod fake;
pub mod lxc_raw;
pub mod node;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;

use crate::config::GuestKind;
use crate::resources::GuestResources;
pub use conf::GuestConfig;

/// Power state as Proxmox reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PowerState {
    Running,
    Stopped,
    /// Anything else Proxmox reports (`paused`, `suspended`, ...).
    Other(String),
}

impl PowerState {
    pub fn parse(status: &str) -> Self {
        match status {
            "running" => Self::Running,
            "stopped" => Self::Stopped,
            other => Self::Other(other.to_string()),
        }
    }
}

/// One guest from the cluster resource listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestSummary {
    pub vmid: u32,
    pub kind: GuestKind,
    pub node: String,
    pub name: String,
    pub power: PowerState,
    pub pool: Option<String>,
    pub tags: Vec<String>,
    pub template: bool,
}

/// Raw row of `GET /cluster/resources?type=vm`.
///
/// Proxmox omits fields freely, so everything but the id is optional.
#[derive(Debug, Deserialize)]
pub struct ClusterResource {
    pub vmid: Option<u32>,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub node: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub status: String,
    pub pool: Option<String>,
    /// Semicolon-separated tag list.
    pub tags: Option<String>,
    #[serde(default)]
    pub template: u8,
}

impl ClusterResource {
    /// Convert to a [`GuestSummary`]; `None` for non-guest rows.
    pub fn into_summary(self) -> Option<GuestSummary> {
        let kind = match self.kind.as_str() {
            "qemu" => GuestKind::Vm,
            "lxc" => GuestKind::Lxc,
            _ => return None,
        };
        Some(GuestSummary {
            vmid: self.vmid?,
            kind,
            node: self.node,
            name: self.name,
            power: PowerState::parse(&self.status),
            pool: self.pool.filter(|pool| !pool.is_empty()),
            tags: split_tags(self.tags.as_deref().unwrap_or_default()),
            template: self.template == 1,
        })
    }
}

/// Proxmox stores tags as one string separated by `;` (older: `,` or spaces).
pub fn split_tags(tags: &str) -> Vec<String> {
    tags.split([';', ',', ' '])
        .filter(|tag| !tag.is_empty())
        .map(str::to_string)
        .collect()
}

#[derive(Debug, thiserror::Error)]
pub enum PveError {
    #[error("guest {0} does not exist")]
    NotFound(u32),
    #[error("Proxmox API request failed: {0}")]
    Api(String),
    #[error("Proxmox API returned HTTP {status} for {path}")]
    Status { path: String, status: u16 },
    #[error("Proxmox command failed: {0}")]
    Command(String),
}

/// A host directory bind-mounted into an LXC guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindMount {
    pub host: PathBuf,
    pub guest: String,
    pub read_only: bool,
}

/// What the driver sets on a sandbox guest after cloning it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestSettings {
    pub resources: GuestResources,
    pub tags: Vec<String>,
    /// LXC only: bind mounts, in `mp0`, `mp1`, ... order.
    pub mounts: Vec<BindMount>,
    /// VM only: the exact QEMU arguments (kernel, vsock, fw_cfg, console).
    pub qemu_args: Option<String>,
    /// LXC only: the container's process limit (`lxc.cgroup2.pids.max`).
    pub pids_max: Option<u32>,
}

/// Everything the driver needs from Proxmox.
#[async_trait]
pub trait Pve: Send + Sync + 'static {
    /// Guests in the driver's pool. Ownership is still checked per guest.
    async fn list_guests(&self) -> Result<Vec<GuestSummary>, PveError>;

    /// Every VMID in use on the cluster, ours or not, for allocation.
    async fn used_vmids(&self) -> Result<BTreeSet<u32>, PveError>;

    /// The guest's configuration, including its description.
    async fn guest_config(
        &self,
        node: &str,
        kind: GuestKind,
        vmid: u32,
    ) -> Result<GuestConfig, PveError>;

    /// Create guest `vmid` as a linked clone of `template` (a full clone when
    /// the storage cannot link), in the driver's pool.
    async fn clone_template(
        &self,
        kind: GuestKind,
        template: u32,
        vmid: u32,
        name: &str,
        description: &str,
    ) -> Result<(), PveError>;

    async fn configure(
        &self,
        kind: GuestKind,
        vmid: u32,
        settings: &GuestSettings,
    ) -> Result<(), PveError>;

    /// Replace a VM's QEMU arguments (root-only setting).
    async fn set_qemu_args(&self, vmid: u32, args: &str) -> Result<(), PveError>;

    /// Replace one LXC bind mount (`mp<index>`, a root-only setting).
    async fn set_bind_mount(
        &self,
        vmid: u32,
        index: u32,
        mount: &BindMount,
    ) -> Result<(), PveError>;

    /// Grow the root disk to `gib` (never shrinks).
    async fn grow_root_disk(&self, kind: GuestKind, vmid: u32, gib: u32) -> Result<(), PveError>;

    async fn start(&self, kind: GuestKind, vmid: u32) -> Result<(), PveError>;

    /// Ask the guest to stop, forcing it off after `timeout`.
    async fn shutdown(&self, kind: GuestKind, vmid: u32, timeout: Duration)
    -> Result<(), PveError>;

    /// Power the guest off at once, without asking it. Succeeds if it is
    /// already off.
    async fn stop(&self, kind: GuestKind, vmid: u32) -> Result<(), PveError>;

    /// Destroy the guest and every disk it owns.
    async fn destroy(&self, kind: GuestKind, vmid: u32) -> Result<(), PveError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cluster_resources() {
        let rows: Vec<ClusterResource> = serde_json::from_str(
            r#"[
              {"id":"qemu/9000","type":"qemu","vmid":9000,"node":"pve","name":"os-a",
               "status":"running","pool":"openshell","tags":"openshell;x","template":0},
              {"id":"lxc/100","type":"lxc","vmid":100,"node":"pve","name":"homepage",
               "status":"stopped"},
              {"id":"storage/pve/local","type":"storage","node":"pve"}
            ]"#,
        )
        .unwrap();
        let guests: Vec<_> = rows
            .into_iter()
            .filter_map(ClusterResource::into_summary)
            .collect();
        assert_eq!(guests.len(), 2);
        assert_eq!(guests[0].kind, GuestKind::Vm);
        assert_eq!(guests[0].power, PowerState::Running);
        assert_eq!(guests[0].pool.as_deref(), Some("openshell"));
        assert_eq!(guests[0].tags, ["openshell", "x"]);
        assert_eq!(guests[1].kind, GuestKind::Lxc);
        assert_eq!(guests[1].power, PowerState::Stopped);
        assert_eq!(guests[1].pool, None);
        assert!(guests[1].tags.is_empty());
    }

    #[test]
    fn splits_all_tag_separators() {
        assert_eq!(split_tags("a;b,c d;;"), ["a", "b", "c", "d"]);
        assert!(split_tags("").is_empty());
    }
}
