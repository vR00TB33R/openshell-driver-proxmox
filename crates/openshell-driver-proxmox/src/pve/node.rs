//! [`Pve`] for the Proxmox node the driver runs on.
//!
//! Reads go through the read-only HTTP API, except the cluster's VMID list:
//! the API token cannot see guests outside the driver's pool, so VMIDs come
//! from `/etc/pve/.vmlist`, which root can read cheaply. Changes go through
//! `pct` and `qm` as root.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;

use super::api::ApiClient;
use super::cli;
use super::lxc_raw::{LxcConfigFiles, PIDS_MAX_KEY};
use super::{BindMount, GuestConfig, GuestSettings, GuestSummary, Pve, PveError};
use crate::config::{DriverConfig, GuestKind};
use crate::exec::{ExecError, Runner};

/// Cluster-wide list of guest ids maintained by `pmxcfs`.
const VMLIST_PATH: &str = "/etc/pve/.vmlist";

pub struct NodePve {
    api: ApiClient,
    runner: Arc<dyn Runner>,
    node: String,
    pool: String,
    vmlist_path: PathBuf,
    lxc_files: LxcConfigFiles,
}

impl NodePve {
    pub fn new(
        config: &DriverConfig,
        node: String,
        runner: Arc<dyn Runner>,
    ) -> Result<Self, PveError> {
        Ok(Self {
            api: ApiClient::new(&config.api)?,
            runner,
            lxc_files: LxcConfigFiles::for_node(&node),
            node,
            pool: config.pool.clone(),
            vmlist_path: PathBuf::from(VMLIST_PATH),
        })
    }

    async fn run(&self, kind: GuestKind, args: Vec<String>) -> Result<String, PveError> {
        self.runner
            .run(cli::tool(kind), args)
            .await
            .map_err(|error| PveError::Command(error.to_string()))
    }
}

#[async_trait]
impl Pve for NodePve {
    async fn list_guests(&self) -> Result<Vec<GuestSummary>, PveError> {
        self.api.list_guests().await
    }

    async fn used_vmids(&self) -> Result<BTreeSet<u32>, PveError> {
        let text = tokio::fs::read_to_string(&self.vmlist_path)
            .await
            .map_err(|error| {
                PveError::Command(format!("read {}: {error}", self.vmlist_path.display()))
            })?;
        parse_vmlist(&text)
    }

    async fn guest_config(
        &self,
        node: &str,
        kind: GuestKind,
        vmid: u32,
    ) -> Result<GuestConfig, PveError> {
        self.api.guest_config(node, kind, vmid).await
    }

    async fn clone_template(
        &self,
        kind: GuestKind,
        template: u32,
        vmid: u32,
        name: &str,
        description: &str,
    ) -> Result<(), PveError> {
        let linked = cli::clone_args(kind, template, vmid, name, description, &self.pool, false);
        match self.runner.run(cli::tool(kind), linked).await {
            Ok(_) => Ok(()),
            Err(ExecError::Failed { stderr, .. }) if cli::linked_clone_unsupported(&stderr) => {
                tracing::info!(vmid, "storage cannot link clones; making a full clone");
                let full =
                    cli::clone_args(kind, template, vmid, name, description, &self.pool, true);
                self.run(kind, full).await.map(drop)
            }
            Err(error) => Err(PveError::Command(error.to_string())),
        }
    }

    async fn configure(
        &self,
        kind: GuestKind,
        vmid: u32,
        settings: &GuestSettings,
    ) -> Result<(), PveError> {
        let options = cli::settings_options(kind, settings);
        self.run(kind, cli::set_args(vmid, &options)).await?;
        if let (GuestKind::Lxc, Some(limit)) = (kind, settings.pids_max) {
            let files = self.lxc_files.clone();
            tokio::task::spawn_blocking(move || files.set(vmid, PIDS_MAX_KEY, &limit.to_string()))
                .await
                .map_err(|error| PveError::Command(error.to_string()))?
                .map_err(|error| {
                    PveError::Command(format!("set {PIDS_MAX_KEY} of CT {vmid}: {error}"))
                })?;
        }
        Ok(())
    }

    async fn set_qemu_args(&self, vmid: u32, args: &str) -> Result<(), PveError> {
        let options = [("args".to_string(), args.to_string())];
        self.run(GuestKind::Vm, cli::set_args(vmid, &options))
            .await
            .map(drop)
    }

    async fn set_bind_mount(
        &self,
        vmid: u32,
        index: u32,
        mount: &BindMount,
    ) -> Result<(), PveError> {
        let options = [(format!("mp{index}"), cli::mount_option(mount))];
        self.run(GuestKind::Lxc, cli::set_args(vmid, &options))
            .await
            .map(drop)
    }

    async fn grow_root_disk(&self, kind: GuestKind, vmid: u32, gib: u32) -> Result<(), PveError> {
        let config = self.guest_config(&self.node, kind, vmid).await?;
        let current = config
            .get(cli::root_disk(kind))
            .and_then(cli::disk_size_gib)
            .unwrap_or(0);
        if gib <= current {
            return Ok(());
        }
        self.run(kind, cli::resize_args(kind, vmid, gib))
            .await
            .map(drop)
    }

    async fn start(&self, kind: GuestKind, vmid: u32) -> Result<(), PveError> {
        self.run(kind, cli::start_args(vmid)).await.map(drop)
    }

    async fn shutdown(
        &self,
        kind: GuestKind,
        vmid: u32,
        timeout: Duration,
    ) -> Result<(), PveError> {
        match self
            .runner
            .run(cli::tool(kind), cli::shutdown_args(vmid, timeout))
            .await
        {
            Ok(_) => Ok(()),
            // Already off: what a shutdown is for.
            Err(ExecError::Failed { stderr, .. }) if cli::not_running(&stderr) => Ok(()),
            Err(error) => Err(PveError::Command(error.to_string())),
        }
    }

    async fn stop(&self, kind: GuestKind, vmid: u32) -> Result<(), PveError> {
        match self.runner.run(cli::tool(kind), cli::stop_args(vmid)).await {
            Ok(_) => Ok(()),
            // Already off: what a stop is for (`pct stop` fails on it).
            Err(ExecError::Failed { stderr, .. }) if cli::not_running(&stderr) => Ok(()),
            Err(error) => Err(PveError::Command(error.to_string())),
        }
    }

    async fn destroy(&self, kind: GuestKind, vmid: u32) -> Result<(), PveError> {
        self.run(kind, cli::destroy_args(vmid)).await.map(drop)
    }
}

#[derive(Deserialize)]
struct VmList {
    ids: std::collections::BTreeMap<String, serde_json::Value>,
}

/// Parse `.vmlist`: `{"version": N, "ids": {"100": {...}, ...}}`.
fn parse_vmlist(text: &str) -> Result<BTreeSet<u32>, PveError> {
    let list: VmList = serde_json::from_str(text)
        .map_err(|error| PveError::Command(format!("unreadable {VMLIST_PATH}: {error}")))?;
    list.ids
        .keys()
        .map(|id| {
            id.parse()
                .map_err(|_| PveError::Command(format!("bad VMID {id:?} in {VMLIST_PATH}")))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_vmlist() {
        let ids = parse_vmlist(
            r#"{"version": 7, "ids": {
                "100": {"node": "pve", "type": "lxc", "version": 3},
                "102": {"node": "pve", "type": "qemu", "version": 5}
            }}"#,
        )
        .unwrap();
        assert_eq!(ids, BTreeSet::from([100, 102]));
    }

    #[test]
    fn rejects_malformed_vmlists() {
        assert!(parse_vmlist("not json").is_err());
        assert!(parse_vmlist(r#"{"ids": {"abc": {}}}"#).is_err());
    }
}
