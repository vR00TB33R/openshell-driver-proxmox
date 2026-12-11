//! Polling view of the guests this driver owns.
//!
//! Proxmox has no event stream, so the driver polls the cluster resource
//! list (one cheap API call), keeps the owned guests, and turns differences
//! between two polls into watch events, like OpenShell's Docker driver.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use openshell_core::proto::compute::v1::{
    WatchSandboxesDeletedEvent, WatchSandboxesEvent, WatchSandboxesSandboxEvent,
    watch_sandboxes_event,
};

use crate::config::DriverConfig;
use crate::driver::lifecycle::unix_now;
use crate::ownership::{self, Marker};
use crate::pve::{GuestSummary, PowerState, Pve, PveError};
use crate::staging::{self, SandboxPaths};
use crate::status::{GuestState, Observation, StopReason};

/// How long after a launch a "stopped" status is treated as stale.
const LAUNCH_GRACE_SECS: u64 = 60;

/// Owned sandboxes keyed by sandbox id.
pub type Inventory = BTreeMap<String, Observation>;

/// Reads the owned guests from Proxmox.
pub struct Scanner {
    config: Arc<DriverConfig>,
    pve: Arc<dyn Pve>,
    /// Markers never change after creation, so each guest's description is
    /// fetched once. `None` means the guest is not ours.
    markers: Mutex<HashMap<u32, Option<Marker>>>,
}

impl Scanner {
    pub fn new(config: Arc<DriverConfig>, pve: Arc<dyn Pve>) -> Self {
        Self {
            config,
            pve,
            markers: Mutex::new(HashMap::new()),
        }
    }

    pub async fn scan(&self) -> Result<Inventory, PveError> {
        let guests = self.pve.list_guests().await?;
        self.markers()
            .retain(|vmid, _| guests.iter().any(|guest| guest.vmid == *vmid));

        let mut inventory = Inventory::new();
        for guest in guests {
            // Templates hold images, not sandboxes.
            if guest.template || ownership::check_summary(&self.config, &guest).is_err() {
                continue;
            }
            let Some(marker) = self.marker(&guest).await? else {
                continue;
            };
            let state = self.state_of(&guest, &marker);
            inventory.insert(
                marker.sandbox_id.clone(),
                Observation {
                    vmid: guest.vmid,
                    guest_name: guest.name.clone(),
                    marker,
                    state,
                },
            );
        }
        Ok(inventory)
    }

    /// A guest's state. A stopped guest says why it stopped, from the
    /// driver's host record and the supervisor's main-exit marker.
    fn state_of(&self, guest: &GuestSummary, marker: &Marker) -> GuestState {
        if guest.power == PowerState::Running {
            return GuestState::Power(PowerState::Running);
        }
        let paths = SandboxPaths::new(&self.config.state_dir, &marker.sandbox_id);
        let record = staging::read_record(&paths).ok().flatten();
        let exited = paths.main_exit_marker().exists();
        // Proxmox refreshes guest status every few seconds: a guest the
        // driver just started may still show as stopped or "unknown".
        let just_launched = record.as_ref().is_some_and(|record| {
            !record.stopped && unix_now().saturating_sub(record.launched_at) < LAUNCH_GRACE_SECS
        });
        if just_launched && !exited {
            return GuestState::Provisioning;
        }
        match &guest.power {
            PowerState::Stopped => GuestState::Stopped(match record {
                Some(record) if record.stopped => StopReason::Requested,
                _ if exited => StopReason::Exited,
                _ => StopReason::Unexpected,
            }),
            other => GuestState::Power(other.clone()),
        }
    }

    async fn marker(&self, guest: &GuestSummary) -> Result<Option<Marker>, PveError> {
        if let Some(cached) = self.markers().get(&guest.vmid) {
            return Ok(cached.clone());
        }
        let description = match self
            .pve
            .guest_config(&guest.node, guest.kind, guest.vmid)
            .await
        {
            Ok(config) => config.description().unwrap_or_default().to_string(),
            // Deleted between the listing and this call.
            Err(PveError::NotFound(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        let marker = ownership::check(&self.config, guest, &description).ok();
        self.markers().insert(guest.vmid, marker.clone());
        Ok(marker)
    }

    fn markers(&self) -> std::sync::MutexGuard<'_, HashMap<u32, Option<Marker>>> {
        self.markers.lock().expect("marker cache lock")
    }
}

/// Events that turn `old` into `new`: a snapshot for each new or changed
/// sandbox, then a deletion for each one that disappeared.
pub fn diff(old: &Inventory, new: &Inventory) -> Vec<WatchSandboxesEvent> {
    let changed = new
        .iter()
        .filter(|(id, observation)| old.get(*id) != Some(*observation))
        .map(|(_, observation)| snapshot_event(observation));
    let deleted = old
        .keys()
        .filter(|id| !new.contains_key(*id))
        .map(|id| deleted_event(id));
    changed.chain(deleted).collect()
}

pub fn snapshot_event(observation: &Observation) -> WatchSandboxesEvent {
    WatchSandboxesEvent {
        payload: Some(watch_sandboxes_event::Payload::Sandbox(
            WatchSandboxesSandboxEvent {
                sandbox: Some(observation.to_driver_sandbox()),
            },
        )),
    }
}

fn deleted_event(sandbox_id: &str) -> WatchSandboxesEvent {
    WatchSandboxesEvent {
        payload: Some(watch_sandboxes_event::Payload::Deleted(
            WatchSandboxesDeletedEvent {
                sandbox_id: sandbox_id.to_string(),
            },
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::GuestKind;
    use crate::ownership::TAG;
    use crate::pve::fake::FakePve;
    use crate::testing::owned_guest;

    fn production_guest(fake: &FakePve, vmid: u32) {
        fake.insert(
            GuestSummary {
                vmid,
                kind: GuestKind::Lxc,
                node: "pve".to_string(),
                name: "homepage".to_string(),
                power: PowerState::Running,
                pool: None,
                tags: Vec::new(),
                template: false,
            },
            None,
        );
    }

    fn scanner(fake: &Arc<FakePve>) -> Scanner {
        Scanner::new(Arc::new(DriverConfig::default()), fake.clone())
    }

    #[tokio::test]
    async fn scan_keeps_only_owned_guests() {
        let fake = Arc::new(FakePve::new());
        production_guest(&fake, 100);
        owned_guest(&fake, 9000, "sbx-a", PowerState::Running);
        // Right pool and tag, but someone else's marker: not ours.
        fake.insert(
            GuestSummary {
                vmid: 9001,
                kind: GuestKind::Vm,
                node: "pve".into(),
                name: "foreign".into(),
                power: PowerState::Running,
                pool: Some("openshell".into()),
                tags: vec![TAG.into()],
                template: false,
            },
            Some("not a marker".into()),
        );

        let inventory = scanner(&fake).scan().await.unwrap();
        assert_eq!(inventory.keys().collect::<Vec<_>>(), ["sbx-a"]);
        assert_eq!(inventory["sbx-a"].vmid, 9000);
    }

    #[tokio::test]
    async fn diff_emits_changes_and_deletions() {
        let fake = Arc::new(FakePve::new());
        let scanner = scanner(&fake);
        owned_guest(&fake, 9000, "sbx-a", PowerState::Stopped);
        owned_guest(&fake, 9001, "sbx-b", PowerState::Running);
        let first = scanner.scan().await.unwrap();
        assert_eq!(diff(&Inventory::new(), &first).len(), 2);
        assert!(diff(&first, &first).is_empty());

        fake.update(9000, |guest| guest.summary.power = PowerState::Running);
        fake.remove(9001);
        let second = scanner.scan().await.unwrap();
        let events = diff(&first, &second);
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0].payload,
            Some(watch_sandboxes_event::Payload::Sandbox(event))
                if event.sandbox.as_ref().unwrap().id == "sbx-a"
        ));
        assert!(matches!(
            &events[1].payload,
            Some(watch_sandboxes_event::Payload::Deleted(event)) if event.sandbox_id == "sbx-b"
        ));
    }

    #[tokio::test]
    async fn scan_errors_propagate() {
        let fake = Arc::new(FakePve::new());
        fake.set_listing_fails(true);
        assert!(scanner(&fake).scan().await.is_err());
    }
}
