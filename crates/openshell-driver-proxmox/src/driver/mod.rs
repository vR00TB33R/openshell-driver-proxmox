//! The Proxmox compute driver: the sandbox view and its lifecycle.
//!
//! This module coordinates. Proxmox access lives in [`crate::pve`], request
//! checks in [`validate`], create/start/stop/delete in [`lifecycle`], and
//! status mapping in [`crate::status`].

pub mod lifecycle;
pub mod validate;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use futures::{Stream, StreamExt};
use openshell_core::ComputeDriverError;
use openshell_core::proto::compute::v1::{
    DriverSandbox, GetCapabilitiesResponse, WatchSandboxesEvent,
};
use tokio::sync::{broadcast, watch};
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;

use crate::capabilities;
use crate::config::DriverConfig;
use crate::image::Images;
use crate::image::store::{ImageError, InUse};
use crate::ownership::VmidAllocator;
use crate::pve::Pve;
use crate::staging::{self, Owners, SandboxPaths};
use crate::status::{GuestState, Observation};
use crate::supervisor::SupervisorControl;
use crate::vm::boot::Boot;
use crate::watch::{self as poll, Inventory, Scanner};

/// How often the driver polls Proxmox while healthy.
const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Longest wait between polls while Proxmox keeps failing.
const MAX_POLL_BACKOFF: Duration = Duration::from_secs(30);
/// How often the driver removes images that have gone unused.
const IMAGE_PRUNE_INTERVAL: Duration = Duration::from_hours(1);
/// Events buffered per watcher before it must resynchronize.
const EVENT_BUFFER: usize = 256;

pub type WatchStream =
    Pin<Box<dyn Stream<Item = Result<WatchSandboxesEvent, tonic::Status>> + Send + 'static>>;

/// Everything with side effects the driver uses, so tests can swap in fakes.
pub struct Components {
    /// Name of the Proxmox node this driver manages.
    pub node: String,
    pub pve: Arc<dyn Pve>,
    pub images: Arc<dyn Images>,
    pub supervisors: Arc<dyn SupervisorControl>,
    pub boot: Arc<dyn Boot>,
    pub vmids: Arc<VmidAllocator>,
    pub owners: Owners,
    /// The gateway CA, handed to supervisors.
    pub gateway_ca: Option<Vec<u8>>,
}

#[derive(Clone)]
pub struct ProxmoxDriver {
    inner: Arc<Inner>,
}

struct Inner {
    config: Arc<DriverConfig>,
    parts: Components,
    scanner: Scanner,
    /// What the last successful poll saw.
    last_scan: RwLock<Inventory>,
    /// Sandboxes being created (or whose creation failed), shown on top of
    /// the scan until their guest is up.
    provisioning: RwLock<BTreeMap<String, Observation>>,
    /// What the gateway has been told: `last_scan` plus `provisioning`.
    published: RwLock<Inventory>,
    /// One lifecycle operation per sandbox at a time.
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    events: broadcast::Sender<WatchSandboxesEvent>,
    /// Flips to `true` when the driver shuts down, ending watch streams.
    closing: watch::Sender<bool>,
}

impl ProxmoxDriver {
    pub fn new(config: DriverConfig, parts: Components) -> Self {
        let config = Arc::new(config);
        let (events, _) = broadcast::channel(EVENT_BUFFER);
        let (closing, _) = watch::channel(false);
        Self {
            inner: Arc::new(Inner {
                scanner: Scanner::new(config.clone(), parts.pve.clone()),
                config,
                parts,
                last_scan: RwLock::new(Inventory::new()),
                provisioning: RwLock::new(BTreeMap::new()),
                published: RwLock::new(Inventory::new()),
                locks: Mutex::new(HashMap::new()),
                events,
                closing,
            }),
        }
    }

    pub fn config(&self) -> &DriverConfig {
        &self.inner.config
    }

    fn parts(&self) -> &Components {
        &self.inner.parts
    }

    pub fn capabilities(&self) -> GetCapabilitiesResponse {
        capabilities::capabilities(&self.inner.config)
    }

    pub fn validate_sandbox_create(
        &self,
        sandbox: &DriverSandbox,
    ) -> Result<(), ComputeDriverError> {
        validate::validate(&self.inner.config, sandbox).map(|_| ())
    }

    pub fn get_sandbox(&self, sandbox_id: &str) -> Option<DriverSandbox> {
        self.published()
            .get(sandbox_id)
            .map(Observation::to_driver_sandbox)
    }

    pub fn list_sandboxes(&self) -> Vec<DriverSandbox> {
        self.published()
            .values()
            .map(Observation::to_driver_sandbox)
            .collect()
    }

    /// Poll Proxmox once and publish what changed.
    pub async fn refresh(&self) -> Result<(), crate::pve::PveError> {
        let scanned = self.inner.scanner.scan().await?;
        *self.inner.last_scan.write().expect("scan lock") = scanned;
        self.publish();
        Ok(())
    }

    /// Recompute the gateway's view and send the differences.
    fn publish(&self) {
        let mut merged = self.inner.last_scan.read().expect("scan lock").clone();
        for (id, observation) in self
            .inner
            .provisioning
            .read()
            .expect("provisioning lock")
            .iter()
        {
            merged.insert(id.clone(), observation.clone());
        }
        let events = {
            let mut published = self.inner.published.write().expect("published lock");
            let events = poll::diff(&published, &merged);
            *published = merged;
            events
        };
        for event in events {
            // No receivers is fine: nobody is watching yet.
            let _ = self.inner.events.send(event);
        }
    }

    fn set_provisioning(&self, observation: Observation) {
        self.inner
            .provisioning
            .write()
            .expect("provisioning lock")
            .insert(observation.marker.sandbox_id.clone(), observation);
        self.publish();
    }

    fn clear_provisioning(&self, sandbox_id: &str) {
        self.inner
            .provisioning
            .write()
            .expect("provisioning lock")
            .remove(sandbox_id);
        self.publish();
    }

    /// The lock serializing lifecycle operations on one sandbox.
    fn lock_for(&self, sandbox_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.inner
            .locks
            .lock()
            .expect("locks")
            .entry(sandbox_id.to_string())
            .or_default()
            .clone()
    }

    /// Keep the view fresh until `shutdown` flips to `true`.
    pub async fn run_poller(&self, mut shutdown: watch::Receiver<bool>) {
        let mut delay = POLL_INTERVAL;
        loop {
            match self.refresh().await {
                Ok(()) => delay = POLL_INTERVAL,
                Err(error) => {
                    delay = (delay * 2).min(MAX_POLL_BACKOFF);
                    tracing::warn!(%error, retry_in = ?delay, "Proxmox poll failed");
                }
            }
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                _ = shutdown.changed() => return,
            }
        }
    }

    /// Prune unused images every hour until `shutdown` flips to `true`.
    pub async fn run_image_pruner(&self, mut shutdown: watch::Receiver<bool>) {
        loop {
            tokio::select! {
                () = tokio::time::sleep(IMAGE_PRUNE_INTERVAL) => {}
                _ = shutdown.changed() => return,
            }
            match self.prune_images().await {
                Ok(pruned) if !pruned.is_empty() => {
                    tracing::info!(count = pruned.len(), "removed unused images");
                }
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "image pruning failed"),
            }
        }
    }

    /// Remove images no sandbox uses that have been idle for
    /// `unused_image_days`. Skipped while a sandbox is being created.
    pub async fn prune_images(&self) -> Result<Vec<String>, ImageError> {
        let driver = self.clone();
        let in_use: InUse = Box::new(move || driver.images_in_use());
        let unused_for = Duration::from_hours(u64::from(self.config().unused_image_days) * 24);
        self.parts().images.prune(in_use, unused_for).await
    }

    /// The image digests of all sandboxes, from their host records. `None`
    /// while a sandbox is being created, or when a record cannot be read.
    fn images_in_use(&self) -> Option<BTreeSet<String>> {
        let creating = self
            .inner
            .provisioning
            .read()
            .expect("provisioning lock")
            .values()
            .any(|observation| observation.state == GuestState::Provisioning);
        if creating {
            return None;
        }
        let dir = self.config().state_dir.join("sandboxes");
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Some(BTreeSet::new());
            }
            Err(error) => {
                tracing::warn!(%error, "cannot list sandboxes; not pruning images");
                return None;
            }
        };
        let mut digests = BTreeSet::new();
        for entry in entries {
            let id = entry.ok()?.file_name().into_string().ok()?;
            let paths = SandboxPaths::new(&self.config().state_dir, &id);
            match staging::read_record(&paths) {
                Ok(Some(record)) => {
                    digests.insert(record.image_digest);
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(sandbox_id = %id, %error, "cannot read record; not pruning images");
                    return None;
                }
            }
        }
        Some(digests)
    }

    /// End all watch streams. A graceful server shutdown waits for every
    /// open request, and a watch never finishes on its own.
    pub fn close(&self) {
        self.inner.closing.send_replace(true);
    }

    /// A watch stream: the full current view first, then changes, until
    /// [`Self::close`].
    ///
    /// A watcher that falls too far behind gets an error and the gateway
    /// reconnects, which resends the full view.
    pub fn watch(&self) -> WatchStream {
        let mut closing = self.inner.closing.subscribe();
        let closed = async move {
            let _ = closing.wait_for(|closing| *closing).await;
        };
        let receiver = self.inner.events.subscribe();
        let initial: Vec<_> = self
            .published()
            .values()
            .map(poll::snapshot_event)
            .map(Ok)
            .collect();
        let changes = BroadcastStream::new(receiver).map(|item| {
            item.map_err(|BroadcastStreamRecvError::Lagged(missed)| {
                tonic::Status::aborted(format!("watch fell behind by {missed} events; reconnect"))
            })
        });
        Box::pin(
            futures::stream::iter(initial)
                .chain(changes)
                .take_until(closed),
        )
    }

    fn published(&self) -> std::sync::RwLockReadGuard<'_, Inventory> {
        self.inner.published.read().expect("published lock")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pve::PowerState;
    use crate::testing::{owned_guest, test_driver};
    use openshell_core::proto::compute::v1::watch_sandboxes_event::Payload;

    #[tokio::test]
    async fn get_and_list_reflect_the_last_poll() {
        let test = test_driver(DriverConfig::default());
        owned_guest(&test.pve, 9000, "sbx-a", PowerState::Running);
        assert!(test.driver.list_sandboxes().is_empty());

        test.driver.refresh().await.unwrap();
        assert_eq!(test.driver.list_sandboxes().len(), 1);
        assert_eq!(test.driver.get_sandbox("sbx-a").unwrap().id, "sbx-a");
        assert!(test.driver.get_sandbox("missing").is_none());
    }

    #[tokio::test]
    async fn failed_poll_keeps_the_previous_view() {
        let test = test_driver(DriverConfig::default());
        owned_guest(&test.pve, 9000, "sbx-a", PowerState::Running);
        test.driver.refresh().await.unwrap();

        test.pve.set_listing_fails(true);
        assert!(test.driver.refresh().await.is_err());
        assert_eq!(test.driver.list_sandboxes().len(), 1);
    }

    #[tokio::test]
    async fn watch_sends_current_view_then_changes() {
        let test = test_driver(DriverConfig::default());
        owned_guest(&test.pve, 9000, "sbx-a", PowerState::Running);
        test.driver.refresh().await.unwrap();

        let mut stream = test.driver.watch();
        let first = stream.next().await.unwrap().unwrap();
        assert!(matches!(first.payload, Some(Payload::Sandbox(_))));

        test.pve.remove(9000);
        test.driver.refresh().await.unwrap();
        let second = stream.next().await.unwrap().unwrap();
        assert!(matches!(
            second.payload,
            Some(Payload::Deleted(event)) if event.sandbox_id == "sbx-a"
        ));
    }

    #[tokio::test]
    async fn watch_ends_when_the_driver_closes() {
        let test = test_driver(DriverConfig::default());
        let mut stream = test.driver.watch();
        test.driver.close();
        let end = tokio::time::timeout(Duration::from_secs(1), stream.next()).await;
        assert!(matches!(end, Ok(None)), "stream must end");
        // Watches opened during shutdown end at once too.
        assert!(test.driver.watch().next().await.is_none());
    }

    #[tokio::test]
    async fn poller_stops_on_shutdown() {
        let test = test_driver(DriverConfig::default());
        let (stop, shutdown) = watch::channel(false);
        let task = tokio::spawn({
            let driver = test.driver.clone();
            async move { driver.run_poller(shutdown).await }
        });
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("poller should stop")
            .unwrap();
    }
}
