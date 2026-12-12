//! Test support: a driver wired to in-memory fakes.
//!
//! Used by unit tests and by the integration tests under `tests/`. Nothing
//! here runs in production.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use openshell_core::jwt::{
    CredentialEpoch, SandboxLaunchAuthentication, SecretJwt, SessionRotation,
    SessionVerificationKey, SupervisorAuthBundle,
};

use crate::config::{DriverConfig, GuestKind};
use crate::driver::{Components, ProxmoxDriver};
use crate::exec::ExecError;
use crate::image::Images;
use crate::image::store::{ImageError, ImageRecord, Template};
use crate::ownership::{Marker, MarkerKind, TAG, VmidAllocator};
use crate::pve::fake::FakePve;
use crate::pve::{GuestSummary, PowerState};
use crate::staging::{GuestIds, Owners};
use crate::supervisor::SupervisorControl;
use crate::vm::boot::FakeBoot;

/// LXC and VM templates the fake Proxmox starts with.
pub const LXC_TEMPLATE: u32 = 9800;
pub const VM_TEMPLATE: u32 = 9801;

/// Images whose templates already exist. References containing
/// `missing` fail, like an image that cannot be pulled.
#[derive(Default)]
pub struct FakeImages {
    /// What each prune call was told is in use (`None`: skipped).
    pub prune_calls: Mutex<Vec<Option<std::collections::BTreeSet<String>>>>,
}

#[async_trait]
impl Images for FakeImages {
    async fn template(&self, reference: &str, kind: GuestKind) -> Result<Template, ImageError> {
        if reference.contains("missing") {
            return Err(ImageError::Command(format!("cannot pull {reference}")));
        }
        Ok(Template {
            vmid: match kind {
                GuestKind::Lxc => LXC_TEMPLATE,
                GuestKind::Vm => VM_TEMPLATE,
            },
            record: ImageRecord {
                reference: reference.into(),
                digest: format!("sha256:{}", "0".repeat(64)),
                metadata: crate::image::oci::ImageMetadata::default(),
                accounts: Some(crate::identity::ImageAccounts::default()),
            },
        })
    }

    async fn prune(
        &self,
        in_use: crate::image::store::InUse,
        _unused_for: std::time::Duration,
    ) -> Result<Vec<String>, ImageError> {
        self.prune_calls.lock().expect("fake images").push(in_use());
        Ok(Vec::new())
    }
}

/// Records supervisor starts and stops.
#[derive(Default)]
pub struct FakeSupervisors {
    log: Mutex<Vec<String>>,
}

impl FakeSupervisors {
    pub fn log(&self) -> Vec<String> {
        self.log.lock().expect("fake supervisors").clone()
    }
}

#[async_trait]
impl SupervisorControl for FakeSupervisors {
    async fn start(&self, sandbox_id: &str) -> Result<(), ExecError> {
        self.log
            .lock()
            .expect("fake supervisors")
            .push(format!("start {sandbox_id}"));
        Ok(())
    }

    async fn stop(&self, sandbox_id: &str) -> Result<(), ExecError> {
        self.log
            .lock()
            .expect("fake supervisors")
            .push(format!("stop {sandbox_id}"));
        Ok(())
    }

    async fn kill(&self, sandbox_id: &str) -> Result<(), ExecError> {
        self.log
            .lock()
            .expect("fake supervisors")
            .push(format!("kill {sandbox_id}"));
        Ok(())
    }

    async fn reset(&self, _sandbox_id: &str) {}
}

/// The current user, so staged files need no privileges.
pub fn me() -> (u32, u32) {
    (
        rustix::process::geteuid().as_raw(),
        rustix::process::getegid().as_raw(),
    )
}

pub struct TestDriver {
    pub driver: ProxmoxDriver,
    pub pve: Arc<FakePve>,
    pub supervisors: Arc<FakeSupervisors>,
    pub images: Arc<FakeImages>,
    /// The driver's state directory; removed on drop.
    pub state: tempfile::TempDir,
}

/// A driver over fakes, with an LXC and a VM template ready to clone.
pub fn test_driver(config: DriverConfig) -> TestDriver {
    let state = tempfile::tempdir().expect("temporary state directory");
    let runtime_dir = state.path().join("runtime");
    std::fs::create_dir_all(&runtime_dir).expect("runtime directory");
    let config = DriverConfig {
        state_dir: state.path().to_path_buf(),
        runtime_dir,
        ..config
    };
    let pve = Arc::new(FakePve::new());
    pve.insert_template(GuestKind::Lxc, LXC_TEMPLATE);
    pve.insert_template(GuestKind::Vm, VM_TEMPLATE);
    let supervisors = Arc::new(FakeSupervisors::default());
    let images = Arc::new(FakeImages::default());
    let parts = Components {
        node: "pve".into(),
        pve: pve.clone(),
        images: images.clone(),
        supervisors: supervisors.clone(),
        boot: Arc::new(FakeBoot),
        vmids: Arc::new(VmidAllocator::default()),
        owners: Owners {
            root: me(),
            supervisor: me(),
            lxc: GuestIds::Fixed(me()),
        },
        gateway_ca: Some(b"CA".to_vec()),
    };
    TestDriver {
        driver: ProxmoxDriver::new(config, parts),
        pve,
        supervisors,
        images,
        state,
    }
}

/// Add a guest that passes every ownership check except the host record.
pub fn owned_guest(fake: &FakePve, vmid: u32, sandbox_id: &str, power: PowerState) {
    let marker = Marker {
        v: Marker::VERSION,
        pool: "openshell".to_string(),
        sandbox_id: sandbox_id.to_string(),
        sandbox_name: format!("name-{sandbox_id}"),
        namespace: String::new(),
        workspace: "default".to_string(),
        kind: MarkerKind::Vm,
    };
    fake.insert(
        GuestSummary {
            vmid,
            kind: GuestKind::Vm,
            node: "pve".to_string(),
            name: format!("os-{sandbox_id}"),
            power,
            pool: Some("openshell".to_string()),
            tags: vec![TAG.to_string()],
            template: false,
        },
        Some(marker.to_description()),
    );
}

/// Launch credentials like the gateway mints them.
pub fn launch_authentication(generation: &str) -> SandboxLaunchAuthentication {
    SandboxLaunchAuthentication {
        supervisor: SupervisorAuthBundle {
            session_id: openshell_core::SandboxSessionId::new(),
            runtime_generation: openshell_core::sandbox_generation::SandboxGenerationId::parse(
                generation,
            )
            .expect("valid generation"),
            session_rotation: SessionRotation::new(1).expect("valid rotation"),
            auth_epoch: CredentialEpoch::new(1).expect("valid epoch"),
            gateway_token: SecretJwt::parse("gateway.token.value").expect("valid JWT"),
            gateway_expires_at: i64::MAX,
            sandbox_token: SecretJwt::parse("sandbox.token.value").expect("valid JWT"),
            sandbox_expires_at: i64::MAX,
            ssh_host_private_key: None,
            traces_otlp_headers: None,
            ocsf_otlp_headers: None,
            agent_otlp_headers: None,
            otlp_tls: Vec::new(),
            traces_otlp_tls: None,
            ocsf_otlp_tls: None,
            agent_otlp_tls: None,
        },
        gateway_id: "gateway-test".to_string(),
        verification_keys: vec![SessionVerificationKey {
            key_id: "test-key".to_string(),
            public_key_pem: b"public-key".to_vec(),
        }],
    }
}
