//! Translate what Proxmox reports into OpenShell sandbox snapshots.
//!
//! Drivers only report conditions; the gateway derives the public phase.
//! `Ready=False` counts as an error unless the reason is one of the gateway's
//! transient reasons, so anything still in progress must say `Starting`.

use openshell_core::driver_utils::{
    CONDITION_EXITED, CONDITION_RUNTIME_RESTART, CONDITION_STOPPED,
};
use openshell_core::proto::compute::v1::{DriverCondition, DriverSandbox, DriverSandboxStatus};

use crate::ownership::Marker;
use crate::pve::PowerState;

/// Transient reason the gateway shows as provisioning.
pub const REASON_STARTING: &str = "Starting";
pub const REASON_GUEST_RUNNING: &str = "GuestRunning";

/// What the driver currently knows about one owned guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub vmid: u32,
    pub guest_name: String,
    pub marker: Marker,
    pub state: GuestState,
}

/// Lifecycle state of a sandbox's guest, as the driver sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuestState {
    /// The driver is still creating or starting it.
    Provisioning,
    /// Creating it failed; the message is safe to show (no secrets).
    Failed(String),
    /// A stopped guest, and why it stopped.
    Stopped(StopReason),
    /// Proxmox reports the guest's power state.
    Power(PowerState),
}

/// Why a sandbox's guest is stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The driver stopped it (gateway stop or shutdown).
    Requested,
    /// The agent's main process exited, so the guest shut down.
    Exited,
    /// Stopped by something else, such as a host reboot. Recoverable.
    Unexpected,
}

impl Observation {
    /// The snapshot sent to the gateway. The gateway owns the spec, so it
    /// is left empty, as in OpenShell's other drivers.
    pub fn to_driver_sandbox(&self) -> DriverSandbox {
        let (status, reason, message) = ready_condition(&self.state);
        DriverSandbox {
            id: self.marker.sandbox_id.clone(),
            name: self.marker.sandbox_name.clone(),
            namespace: self.marker.namespace.clone(),
            spec: None,
            status: Some(DriverSandboxStatus {
                name: self.guest_name.clone(),
                instance_id: self.vmid.to_string(),
                conditions: vec![DriverCondition {
                    r#type: "Ready".to_string(),
                    status: status.to_string(),
                    reason: reason.to_string(),
                    message,
                    transition_time: None,
                }],
                ..Default::default()
            }),
            workspace: self.marker.workspace.clone(),
        }
    }
}

fn ready_condition(state: &GuestState) -> (&'static str, &'static str, String) {
    match state {
        GuestState::Provisioning => ("False", REASON_STARTING, "Guest is being prepared".into()),
        GuestState::Failed(message) => ("False", "ProvisioningFailed", message.clone()),
        GuestState::Stopped(StopReason::Requested) | GuestState::Power(PowerState::Stopped) => {
            ("False", CONDITION_STOPPED, "Guest is stopped".into())
        }
        GuestState::Stopped(StopReason::Exited) => (
            "False",
            CONDITION_EXITED,
            "The agent's main process exited".into(),
        ),
        GuestState::Stopped(StopReason::Unexpected) => (
            "False",
            CONDITION_RUNTIME_RESTART,
            "Guest stopped unexpectedly, e.g. by a host restart".into(),
        ),
        GuestState::Power(PowerState::Running) => {
            ("True", REASON_GUEST_RUNNING, "Guest is running".into())
        }
        // Paused, suspended, or a state this driver does not know: report it
        // without guessing, as a terminal condition the operator can see.
        GuestState::Power(PowerState::Other(other)) => (
            "False",
            "GuestUnavailable",
            format!("Guest is in state {other:?}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ownership::MarkerKind;

    fn observation(state: GuestState) -> Observation {
        Observation {
            vmid: 9000,
            guest_name: "os-demo".to_string(),
            marker: Marker {
                v: Marker::VERSION,
                pool: "openshell".to_string(),
                sandbox_id: "sbx-1".to_string(),
                sandbox_name: "demo".to_string(),
                namespace: "ns".to_string(),
                workspace: "default".to_string(),
                kind: MarkerKind::Vm,
            },
            state,
        }
    }

    fn ready(state: GuestState) -> DriverCondition {
        observation(state)
            .to_driver_sandbox()
            .status
            .unwrap()
            .conditions
            .remove(0)
    }

    #[test]
    fn snapshot_carries_identity_and_instance() {
        let sandbox = observation(GuestState::Provisioning).to_driver_sandbox();
        assert_eq!(sandbox.id, "sbx-1");
        assert_eq!(sandbox.name, "demo");
        assert_eq!(sandbox.namespace, "ns");
        assert_eq!(sandbox.workspace, "default");
        assert!(sandbox.spec.is_none());
        let status = sandbox.status.unwrap();
        assert_eq!(status.instance_id, "9000");
        assert_eq!(status.name, "os-demo");
    }

    #[test]
    fn conditions_follow_guest_state() {
        let provisioning = ready(GuestState::Provisioning);
        assert_eq!(
            (provisioning.status.as_str(), provisioning.reason.as_str()),
            ("False", "Starting")
        );

        let running = ready(GuestState::Power(PowerState::Running));
        assert_eq!(running.status, "True");

        let stopped = ready(GuestState::Power(PowerState::Stopped));
        assert_eq!(
            (stopped.status.as_str(), stopped.reason.as_str()),
            ("False", CONDITION_STOPPED)
        );

        let exited = ready(GuestState::Stopped(StopReason::Exited));
        assert_eq!(exited.reason, CONDITION_EXITED);
        let unexpected = ready(GuestState::Stopped(StopReason::Unexpected));
        assert_eq!(unexpected.reason, CONDITION_RUNTIME_RESTART);
        let failed = ready(GuestState::Failed("pull failed".into()));
        assert_eq!(
            (failed.reason.as_str(), failed.message.as_str()),
            ("ProvisioningFailed", "pull failed")
        );

        let paused = ready(GuestState::Power(PowerState::Other("paused".into())));
        assert_eq!(paused.reason, "GuestUnavailable");
        assert!(paused.message.contains("paused"));
    }
}
