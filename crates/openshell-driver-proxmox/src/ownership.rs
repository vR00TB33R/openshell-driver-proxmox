//! Which Proxmox guests belong to this driver.
//!
//! The Proxmox node may also run guests the driver must never touch. A guest
//! counts as ours only if all of these hold:
//!
//! 1. its VMID is inside the configured range,
//! 2. it is in the configured pool,
//! 3. it carries the [`TAG`],
//! 4. its description holds a [`Marker`] naming the same pool,
//! 5. the driver has a host record for it (checked by the caller).
//!
//! Every destructive operation checks this first.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::config::{DriverConfig, GuestKind, VmidRange};
use crate::pve::GuestSummary;

/// Proxmox tag on every guest the driver creates.
pub const TAG: &str = "openshell";

/// Prefix of the description line that carries the marker JSON.
const MARKER_PREFIX: &str = "openshell-marker: ";

/// Ownership record stored in the guest description.
///
/// It only holds identifiers, never secrets: the description is readable by
/// any Proxmox user with audit rights on the guest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Marker {
    /// Format version.
    pub v: u32,
    pub pool: String,
    pub sandbox_id: String,
    pub sandbox_name: String,
    pub namespace: String,
    pub workspace: String,
    pub kind: MarkerKind,
}

/// Serializable mirror of [`GuestKind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MarkerKind {
    Vm,
    Lxc,
}

impl From<GuestKind> for MarkerKind {
    fn from(kind: GuestKind) -> Self {
        match kind {
            GuestKind::Vm => Self::Vm,
            GuestKind::Lxc => Self::Lxc,
        }
    }
}

impl Marker {
    pub const VERSION: u32 = 1;

    /// Guest description text: a human note plus the machine-readable line.
    pub fn to_description(&self) -> String {
        let json = serde_json::to_string(self).expect("marker is always serializable");
        format!("Managed by OpenShell. Do not edit.\n\n{MARKER_PREFIX}{json}\n")
    }

    /// Find and parse the marker in a guest description.
    pub fn from_description(description: &str) -> Option<Self> {
        let json = description
            .lines()
            .find_map(|line| line.trim().strip_prefix(MARKER_PREFIX))?;
        let marker: Self = serde_json::from_str(json).ok()?;
        (marker.v == Self::VERSION).then_some(marker)
    }
}

/// Proxmox tag on the templates the driver builds from images.
pub const TEMPLATE_TAG: &str = "openshell-template";

/// Prefix of the description line that carries a template marker.
const TEMPLATE_PREFIX: &str = "openshell-template: ";

/// Ownership record of an image template: which image, which guest kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemplateMarker {
    pub v: u32,
    pub pool: String,
    /// Digest of the original image manifest.
    pub image: String,
    pub kind: MarkerKind,
}

impl TemplateMarker {
    pub const VERSION: u32 = 1;

    pub fn to_description(&self) -> String {
        let json = serde_json::to_string(self).expect("marker is always serializable");
        format!(
            "OpenShell image template, shared by sandboxes. Do not edit.\n\n{TEMPLATE_PREFIX}{json}\n"
        )
    }

    pub fn from_description(description: &str) -> Option<Self> {
        let json = description
            .lines()
            .find_map(|line| line.trim().strip_prefix(TEMPLATE_PREFIX))?;
        let marker: Self = serde_json::from_str(json).ok()?;
        (marker.v == Self::VERSION).then_some(marker)
    }
}

/// Reserves VMIDs so concurrent creates never pick the same one.
#[derive(Debug, Default)]
pub struct VmidAllocator {
    reserved: tokio::sync::Mutex<BTreeSet<u32>>,
}

impl VmidAllocator {
    /// Pick the lowest VMID in `range` that is neither used nor reserved,
    /// and reserve it. Release it with [`Self::release`] once the guest
    /// exists (or creating it failed).
    pub async fn reserve(&self, range: VmidRange, used: &BTreeSet<u32>) -> Option<u32> {
        let mut reserved = self.reserved.lock().await;
        let taken: BTreeSet<u32> = used.union(&reserved).copied().collect();
        let vmid = allocate_vmid(range, &taken)?;
        reserved.insert(vmid);
        Some(vmid)
    }

    pub async fn release(&self, vmid: u32) {
        self.reserved.lock().await.remove(&vmid);
    }
}

/// Why a guest is not ours. The driver refuses to act on it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NotOwned {
    #[error("VMID {0} is outside the driver's range")]
    OutsideRange(u32),
    #[error("guest {0} is not in the driver's pool")]
    WrongPool(u32),
    #[error("guest {0} is missing the {TAG} tag")]
    MissingTag(u32),
    #[error("guest {0} has no matching ownership marker")]
    MissingMarker(u32),
}

/// Checks 1-3: the cheap facts visible in a cluster resource listing.
pub fn check_summary(config: &DriverConfig, guest: &GuestSummary) -> Result<(), NotOwned> {
    if !config.vmid_range.contains(guest.vmid) {
        return Err(NotOwned::OutsideRange(guest.vmid));
    }
    if guest.pool.as_deref() != Some(config.pool.as_str()) {
        return Err(NotOwned::WrongPool(guest.vmid));
    }
    if !guest.tags.iter().any(|tag| tag == TAG) {
        return Err(NotOwned::MissingTag(guest.vmid));
    }
    Ok(())
}

/// Checks 1-4. Returns the marker on success.
pub fn check(
    config: &DriverConfig,
    guest: &GuestSummary,
    description: &str,
) -> Result<Marker, NotOwned> {
    check_summary(config, guest)?;
    Marker::from_description(description)
        .filter(|marker| marker.pool == config.pool)
        .ok_or(NotOwned::MissingMarker(guest.vmid))
}

/// Lowest VMID in `range` that no guest on the cluster uses.
pub fn allocate_vmid(range: VmidRange, used: &BTreeSet<u32>) -> Option<u32> {
    (range.start..=range.end).find(|vmid| !used.contains(vmid))
}

/// Sandbox ids end up in host paths and unit names. Accept the same set as
/// OpenShell's VM driver: `[A-Za-z0-9._-]{1,128}`, not `.` or `..`.
pub fn is_valid_sandbox_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id != "."
        && id != ".."
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// A DNS-safe guest name derived from the sandbox name, for display in
/// Proxmox. Identity always comes from the marker, never from this name.
pub fn guest_name(sandbox_name: &str, vmid: u32) -> String {
    let mut name: String = sandbox_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    name.truncate(40);
    let name = name.trim_matches('-');
    if name.is_empty() {
        format!("openshell-{vmid}")
    } else {
        format!("os-{name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pve::PowerState;

    fn config() -> DriverConfig {
        DriverConfig::default()
    }

    fn guest(vmid: u32, pool: Option<&str>, tags: &[&str]) -> GuestSummary {
        GuestSummary {
            vmid,
            kind: GuestKind::Vm,
            node: "pve".to_string(),
            name: "x".to_string(),
            power: PowerState::Running,
            pool: pool.map(str::to_string),
            tags: tags.iter().map(|tag| (*tag).to_string()).collect(),
            template: false,
        }
    }

    fn marker(pool: &str) -> Marker {
        Marker {
            v: Marker::VERSION,
            pool: pool.to_string(),
            sandbox_id: "sbx-1".to_string(),
            sandbox_name: "demo".to_string(),
            namespace: String::new(),
            workspace: "default".to_string(),
            kind: MarkerKind::Vm,
        }
    }

    #[test]
    fn marker_round_trips_through_description() {
        let marker = marker("openshell");
        let description = marker.to_description();
        assert!(description.starts_with("Managed by OpenShell"));
        assert_eq!(Marker::from_description(&description), Some(marker));
    }

    #[test]
    fn marker_parsing_rejects_garbage_and_other_versions() {
        assert_eq!(Marker::from_description(""), None);
        assert_eq!(
            Marker::from_description("openshell-marker: {not json"),
            None
        );
        let mut future = marker("openshell");
        future.v = 2;
        assert_eq!(Marker::from_description(&future.to_description()), None);
    }

    #[test]
    fn only_fully_marked_guests_are_owned() {
        let config = config();
        let ours = marker("openshell").to_description();

        let owned = guest(9000, Some("openshell"), &["openshell"]);
        assert_eq!(check(&config, &owned, &ours).unwrap().sandbox_id, "sbx-1");

        // A production guest outside the range is never ours, even if it
        // looks right otherwise.
        let prod = guest(102, Some("openshell"), &["openshell"]);
        assert_eq!(
            check(&config, &prod, &ours),
            Err(NotOwned::OutsideRange(102))
        );

        let no_pool = guest(9001, None, &["openshell"]);
        assert_eq!(
            check(&config, &no_pool, &ours),
            Err(NotOwned::WrongPool(9001))
        );

        let no_tag = guest(9002, Some("openshell"), &["other"]);
        assert_eq!(
            check(&config, &no_tag, &ours),
            Err(NotOwned::MissingTag(9002))
        );

        let other_marker = marker("someone-else").to_description();
        assert_eq!(
            check(&config, &owned, &other_marker),
            Err(NotOwned::MissingMarker(9000))
        );
        assert_eq!(
            check(&config, &owned, "hand written notes"),
            Err(NotOwned::MissingMarker(9000))
        );
    }

    #[test]
    fn allocates_lowest_free_vmid() {
        let range = VmidRange {
            start: 9000,
            end: 9002,
        };
        assert_eq!(allocate_vmid(range, &BTreeSet::new()), Some(9000));
        assert_eq!(
            allocate_vmid(range, &BTreeSet::from([9000, 9002])),
            Some(9001)
        );
        assert_eq!(
            allocate_vmid(range, &BTreeSet::from([9000, 9001, 9002])),
            None
        );
    }

    #[test]
    fn sandbox_ids() {
        for ok in ["abc", "a.b_c-1", &"x".repeat(128)] {
            assert!(is_valid_sandbox_id(ok), "{ok}");
        }
        for bad in ["", ".", "..", "a/b", "a b", "a;b", &"x".repeat(129)] {
            assert!(!is_valid_sandbox_id(bad), "{bad}");
        }
    }

    #[test]
    fn guest_names_are_dns_safe() {
        assert_eq!(guest_name("My Agent_1", 9000), "os-my-agent-1");
        assert_eq!(guest_name("---", 9000), "openshell-9000");
        assert_eq!(guest_name(&"a".repeat(100), 9000).len(), 43);
    }
}
