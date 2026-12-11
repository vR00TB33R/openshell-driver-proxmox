//! In-memory [`Pve`] used by the test suites. The driver never uses it at
//! runtime; it models only what tests need.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;

use super::{BindMount, GuestConfig, GuestSettings, GuestSummary, PowerState, Pve, PveError, cli};
use crate::config::GuestKind;

/// A guest plus its configuration.
#[derive(Debug, Clone)]
pub struct FakeGuest {
    pub summary: GuestSummary,
    pub config: GuestConfig,
}

#[derive(Debug, Default)]
pub struct FakePve {
    guests: Mutex<BTreeMap<u32, FakeGuest>>,
    /// Operations that fail the next time they run, e.g. `"start"`.
    failures: Mutex<BTreeSet<String>>,
    fail_listing: Mutex<bool>,
    log: Mutex<Vec<String>>,
}

impl FakePve {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a guest with an optional description.
    pub fn insert(&self, summary: GuestSummary, description: Option<String>) {
        let mut config = GuestConfig::default();
        if let Some(description) = description {
            config.entries.insert("description".into(), description);
        }
        self.guests()
            .insert(summary.vmid, FakeGuest { summary, config });
    }

    /// Add a template the driver may clone.
    pub fn insert_template(&self, kind: GuestKind, vmid: u32) {
        self.insert(
            GuestSummary {
                vmid,
                kind,
                node: "pve".into(),
                name: format!("template-{vmid}"),
                power: PowerState::Stopped,
                pool: Some("openshell".into()),
                tags: vec!["openshell-template".into()],
                template: true,
            },
            None,
        );
    }

    pub fn guest(&self, vmid: u32) -> Option<FakeGuest> {
        self.guests().get(&vmid).cloned()
    }

    pub fn remove(&self, vmid: u32) {
        self.guests().remove(&vmid);
    }

    /// Change a guest in place, e.g. to flip its power state.
    pub fn update(&self, vmid: u32, change: impl FnOnce(&mut FakeGuest)) {
        if let Some(guest) = self.guests().get_mut(&vmid) {
            change(guest);
        }
    }

    /// Make the next `operation` fail (`clone`, `configure`, `start`, ...).
    pub fn fail_next(&self, operation: &str) {
        self.failures
            .lock()
            .expect("fake lock")
            .insert(operation.into());
    }

    /// Make `list_guests` fail until called again with `false`.
    pub fn set_listing_fails(&self, fails: bool) {
        *self.fail_listing.lock().expect("fake lock") = fails;
    }

    /// Every mutating operation so far, e.g. `start 9000`.
    pub fn log(&self) -> Vec<String> {
        self.log.lock().expect("fake lock").clone()
    }

    fn guests(&self) -> std::sync::MutexGuard<'_, BTreeMap<u32, FakeGuest>> {
        self.guests.lock().expect("fake lock")
    }

    fn record(&self, operation: &str, vmid: u32) -> Result<(), PveError> {
        self.log
            .lock()
            .expect("fake lock")
            .push(format!("{operation} {vmid}"));
        if self.failures.lock().expect("fake lock").remove(operation) {
            return Err(PveError::Command(format!("injected {operation} failure")));
        }
        Ok(())
    }

    fn with_guest<T>(
        &self,
        vmid: u32,
        change: impl FnOnce(&mut FakeGuest) -> T,
    ) -> Result<T, PveError> {
        self.guests()
            .get_mut(&vmid)
            .map(change)
            .ok_or(PveError::NotFound(vmid))
    }
}

#[async_trait]
impl Pve for FakePve {
    async fn list_guests(&self) -> Result<Vec<GuestSummary>, PveError> {
        if *self.fail_listing.lock().expect("fake lock") {
            return Err(PveError::Api("injected failure".to_string()));
        }
        Ok(self.guests().values().map(|g| g.summary.clone()).collect())
    }

    async fn used_vmids(&self) -> Result<BTreeSet<u32>, PveError> {
        Ok(self.guests().keys().copied().collect())
    }

    async fn guest_config(
        &self,
        _node: &str,
        kind: GuestKind,
        vmid: u32,
    ) -> Result<GuestConfig, PveError> {
        let guests = self.guests();
        let guest = guests
            .get(&vmid)
            .filter(|guest| guest.summary.kind == kind)
            .ok_or(PveError::NotFound(vmid))?;
        Ok(guest.config.clone())
    }

    async fn clone_template(
        &self,
        kind: GuestKind,
        template: u32,
        vmid: u32,
        name: &str,
        description: &str,
    ) -> Result<(), PveError> {
        self.record("clone", vmid)?;
        let mut guests = self.guests();
        let source = guests
            .get(&template)
            .filter(|guest| guest.summary.template && guest.summary.kind == kind)
            .ok_or(PveError::NotFound(template))?
            .clone();
        if guests.contains_key(&vmid) {
            return Err(PveError::Command(format!("guest {vmid} already exists")));
        }
        let mut config = source.config;
        config
            .entries
            .insert("description".into(), description.into());
        guests.insert(
            vmid,
            FakeGuest {
                summary: GuestSummary {
                    vmid,
                    kind,
                    node: "pve".into(),
                    name: name.into(),
                    power: PowerState::Stopped,
                    pool: source.summary.pool,
                    tags: Vec::new(),
                    template: false,
                },
                config,
            },
        );
        Ok(())
    }

    async fn configure(
        &self,
        kind: GuestKind,
        vmid: u32,
        settings: &GuestSettings,
    ) -> Result<(), PveError> {
        self.record("configure", vmid)?;
        self.with_guest(vmid, |guest| {
            for (key, value) in cli::settings_options(kind, settings) {
                guest.config.entries.insert(key, value);
            }
            if let (GuestKind::Lxc, Some(limit)) = (kind, settings.pids_max) {
                guest
                    .config
                    .raw_lxc
                    .retain(|(key, _)| key != super::lxc_raw::PIDS_MAX_KEY);
                guest
                    .config
                    .raw_lxc
                    .push((super::lxc_raw::PIDS_MAX_KEY.into(), limit.to_string()));
            }
            guest.summary.tags.clone_from(&settings.tags);
        })
    }

    async fn set_qemu_args(&self, vmid: u32, args: &str) -> Result<(), PveError> {
        self.record("set-args", vmid)?;
        self.with_guest(vmid, |guest| {
            guest.config.entries.insert("args".into(), args.into());
        })
    }

    async fn set_bind_mount(
        &self,
        vmid: u32,
        index: u32,
        mount: &BindMount,
    ) -> Result<(), PveError> {
        self.record("set-mount", vmid)?;
        self.with_guest(vmid, |guest| {
            guest
                .config
                .entries
                .insert(format!("mp{index}"), cli::mount_option(mount));
        })
    }

    async fn grow_root_disk(&self, kind: GuestKind, vmid: u32, gib: u32) -> Result<(), PveError> {
        self.record("resize", vmid)?;
        self.with_guest(vmid, |guest| {
            guest.config.entries.insert(
                cli::root_disk(kind).into(),
                format!("fake:disk,size={gib}G"),
            );
        })
    }

    async fn start(&self, _kind: GuestKind, vmid: u32) -> Result<(), PveError> {
        self.record("start", vmid)?;
        self.with_guest(vmid, |guest| guest.summary.power = PowerState::Running)
    }

    async fn shutdown(
        &self,
        _kind: GuestKind,
        vmid: u32,
        _timeout: Duration,
    ) -> Result<(), PveError> {
        self.record("shutdown", vmid)?;
        self.with_guest(vmid, |guest| guest.summary.power = PowerState::Stopped)
    }

    async fn stop(&self, _kind: GuestKind, vmid: u32) -> Result<(), PveError> {
        self.record("stop", vmid)?;
        self.with_guest(vmid, |guest| guest.summary.power = PowerState::Stopped)
    }

    async fn destroy(&self, _kind: GuestKind, vmid: u32) -> Result<(), PveError> {
        self.record("destroy", vmid)?;
        self.guests()
            .remove(&vmid)
            .map(drop)
            .ok_or(PveError::NotFound(vmid))
    }
}
