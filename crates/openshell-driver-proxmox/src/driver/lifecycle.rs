//! Create, start, stop and delete sandboxes.
//!
//! Create returns at once and provisions in the background, like OpenShell's
//! Docker driver: pulling an image can take minutes. Meanwhile the sandbox
//! reports `Starting`, and a failure becomes a terminal condition. Every
//! operation on one sandbox holds that sandbox's lock, and every destructive
//! one first proves the guest is the driver's own.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use openshell_core::ComputeDriverError;
use openshell_core::jwt::SandboxLaunchAuthentication;
use openshell_core::proto::compute::v1::{DriverSandbox, StartSandboxRequest};
use openshell_core::sandbox_env::{self, MainProcessConfig};
use openshell_isolation_interface::contract::ResolvedWorkloadIdentity;
use openshell_proxmox_init::plan::InitPlan;

use super::ProxmoxDriver;
use super::validate::{self, SandboxRequest};
use crate::boundary::{self, BoundaryInput, Channel};
use crate::config::GuestKind;
use crate::identity;
use crate::image::store::Template;
use crate::ownership::{Marker, MarkerKind, TAG, guest_name};
use crate::pve::conf::check_fence;
use crate::pve::{BindMount, GuestSettings, PowerState};
use crate::resources::GuestResources;
use crate::staging::{self, HostRecord, SandboxPaths};
use crate::status::{GuestState, Observation};
use crate::supervisor::SupervisorEnv;
use crate::vm;

/// Guest paths of the LXC bind mounts.
const GUEST_RUNTIME_DIR: &str = "/opt/openshell/bin";
const GUEST_CHANNEL_DIR: &str = "/.openshell/channel";
/// The agent's workspace inside every guest.
const WORKSPACE: &str = "/sandbox";
/// How long the guest's init waits for the runtime on shutdown. The
/// supervisor has already ended the workload by then, and the runtime does
/// not act on signals, so waiting longer gains nothing (the init still
/// syncs the disk before powering off). OpenShell's VM driver allows 5 s.
const RUNTIME_STOP_GRACE_SECS: u64 = 5;

fn internal(error: impl std::fmt::Display) -> ComputeDriverError {
    ComputeDriverError::Message(error.to_string())
}

fn precondition(error: impl std::fmt::Display) -> ComputeDriverError {
    ComputeDriverError::Precondition(error.to_string())
}

impl ProxmoxDriver {
    /// Validate the request and start provisioning in the background.
    pub fn create_sandbox(&self, sandbox: &DriverSandbox) -> Result<(), ComputeDriverError> {
        let request = validate::validate(self.config(), sandbox)?;
        let spec = sandbox.spec.clone().unwrap_or_default();
        let launch = boundary::decode_launch_authentication(&spec.launch_authentication)
            .map_err(precondition)?;
        let paths = SandboxPaths::new(&self.config().state_dir, &request.sandbox_id);
        let known = self.get_sandbox(&request.sandbox_id).is_some()
            || staging::read_record(&paths).map_err(internal)?.is_some();
        if known {
            return Err(ComputeDriverError::AlreadyExists);
        }

        self.set_provisioning(pending(&request, GuestState::Provisioning));
        let driver = self.clone();
        let sandbox = sandbox.clone();
        tokio::spawn(async move {
            let id = request.sandbox_id.clone();
            match driver.provision(&request, &sandbox, &launch).await {
                Ok(()) => {
                    // Let the scan show the running guest before dropping
                    // the "Starting" overlay.
                    let _ = driver.refresh().await;
                    driver.clear_provisioning(&id);
                }
                Err(error) => {
                    tracing::warn!(sandbox_id = %id, %error, "sandbox provisioning failed");
                    driver
                        .set_provisioning(pending(&request, GuestState::Failed(error.to_string())));
                }
            }
        });
        Ok(())
    }

    async fn provision(
        &self,
        request: &SandboxRequest,
        sandbox: &DriverSandbox,
        launch: &SandboxLaunchAuthentication,
    ) -> Result<(), ComputeDriverError> {
        let lock = self.lock_for(&request.sandbox_id);
        let _guard = lock.lock().await;
        let parts = self.parts();

        let template = parts
            .images
            .template(&request.image, request.guest)
            .await
            .map_err(internal)?;
        let requested = sandbox
            .spec
            .as_ref()
            .and_then(|spec| spec.workload_identity.clone())
            .unwrap_or_default();
        let identity = identity::resolve(
            &requested.user,
            &requested.group,
            &template.record.metadata.user,
            &template.record.accounts.clone().unwrap_or_default(),
            &template.record.digest,
        )
        .map_err(ComputeDriverError::InvalidArgument)?;

        let used = parts.pve.used_vmids().await.map_err(internal)?;
        let vmid = parts
            .vmids
            .reserve(self.config().vmid_range, &used)
            .await
            .ok_or_else(|| precondition("no free VMID in the driver's vmid_range"))?;
        let result = self
            .provision_guest(request, sandbox, launch, &identity, &template, vmid)
            .await;
        parts.vmids.release(vmid).await;
        result
    }

    async fn provision_guest(
        &self,
        request: &SandboxRequest,
        sandbox: &DriverSandbox,
        launch: &SandboxLaunchAuthentication,
        identity: &ResolvedWorkloadIdentity,
        template: &Template,
        vmid: u32,
    ) -> Result<(), ComputeDriverError> {
        let parts = self.parts();
        let paths = SandboxPaths::new(&self.config().state_dir, &request.sandbox_id);
        let record = HostRecord {
            v: HostRecord::VERSION,
            sandbox_id: request.sandbox_id.clone(),
            vmid,
            kind: MarkerKind::from(request.guest),
            image_digest: template.record.digest.clone(),
            uid: identity.uid,
            gid: identity.gid,
            sandbox_name: request.sandbox_name.clone(),
            guest_name: guest_name(&request.sandbox_name, vmid),
            log_level: openshell_core::driver_utils::sandbox_log_level(
                sandbox,
                &self.config().sandbox_log_level,
            ),
            main_process_spec: MainProcessConfig::encode_driver_spec_base64url(
                sandbox.spec.as_ref(),
            )
            .map_err(internal)?,
            child_env: agent_environment(sandbox),
            stopped: false,
            launched_at: 0,
        };
        staging::write_record(&paths, &record, &parts.owners).map_err(internal)?;

        let marker = Marker {
            v: Marker::VERSION,
            pool: self.config().pool.clone(),
            sandbox_id: request.sandbox_id.clone(),
            sandbox_name: request.sandbox_name.clone(),
            namespace: request.namespace.clone(),
            workspace: request.workspace.clone(),
            kind: MarkerKind::from(request.guest),
        };
        if let Err(error) = parts
            .pve
            .clone_template(
                request.guest,
                template.vmid,
                vmid,
                &record.guest_name,
                &marker.to_description(),
            )
            .await
        {
            let _ = staging::remove_all(&paths);
            return Err(internal(error));
        }

        let built = async {
            let settings = self.guest_settings(&record, &paths, request.resources)?;
            parts
                .pve
                .configure(request.guest, vmid, &settings)
                .await
                .map_err(internal)?;
            parts
                .pve
                .grow_root_disk(request.guest, vmid, request.resources.disk_gib)
                .await
                .map_err(internal)?;
            self.launch(&record, launch).await
        }
        .await;
        if let Err(error) = built {
            // Leave nothing half-built behind.
            let _ = parts.pve.stop(request.guest, vmid).await;
            let _ = parts.supervisors.kill(&request.sandbox_id).await;
            let _ = parts.pve.destroy(request.guest, vmid).await;
            let _ = staging::remove_all(&paths);
            return Err(error);
        }
        Ok(())
    }

    /// Settings the guest must have after cloning.
    fn guest_settings(
        &self,
        record: &HostRecord,
        paths: &SandboxPaths,
        resources: GuestResources,
    ) -> Result<GuestSettings, ComputeDriverError> {
        let mut settings = GuestSettings {
            resources,
            tags: vec![TAG.to_string()],
            mounts: Vec::new(),
            qemu_args: None,
            pids_max: None,
        };
        match record.guest_kind() {
            GuestKind::Lxc => {
                settings.pids_max = Some(self.config().defaults.lxc_pids_max);
                settings.mounts = vec![
                    self.runtime_mount()?,
                    BindMount {
                        host: paths.channel.clone(),
                        guest: GUEST_CHANNEL_DIR.into(),
                        read_only: false,
                    },
                ];
            }
            GuestKind::Vm => settings.qemu_args = Some(self.vm_args(record, paths)?),
        }
        Ok(settings)
    }

    /// The read-only runtime mount of an LXC sandbox. Proxmox refuses
    /// symlinks in bind-mount sources, so this resolves `runtime_dir` (often
    /// a `current` link) to the versioned directory.
    fn runtime_mount(&self) -> Result<BindMount, ComputeDriverError> {
        let host = std::fs::canonicalize(&self.config().runtime_dir).map_err(|error| {
            internal(format!(
                "runtime directory {}: {error}",
                self.config().runtime_dir.display()
            ))
        })?;
        Ok(BindMount {
            host,
            guest: GUEST_RUNTIME_DIR.into(),
            read_only: true,
        })
    }

    /// The exact QEMU arguments of a VM sandbox. They change only when the
    /// host kernel or the runtime is upgraded.
    fn vm_args(
        &self,
        record: &HostRecord,
        paths: &SandboxPaths,
    ) -> Result<String, ComputeDriverError> {
        let boot = self.parts().boot.files().map_err(internal)?;
        let (cid, _) = vm::vsock_addresses(record.vmid)
            .ok_or_else(|| internal("VMID too large for a vsock CID"))?;
        Ok(vm::qemu_args(
            &boot,
            cid,
            &staging::fw_cfg_entries(paths),
            &paths.console_log(),
        ))
    }

    /// Start a new generation: fresh credentials, supervisor, then guest.
    async fn launch(
        &self,
        record: &HostRecord,
        launch: &SandboxLaunchAuthentication,
    ) -> Result<(), ComputeDriverError> {
        let parts = self.parts();
        let kind = record.guest_kind();
        let paths = SandboxPaths::new(&self.config().state_dir, &record.sandbox_id);

        // Guests pick up the current kernel (VM) or runtime (LXC) on start.
        let expected_args = match kind {
            GuestKind::Vm => {
                let args = self.vm_args(record, &paths)?;
                parts
                    .pve
                    .set_qemu_args(record.vmid, &args)
                    .await
                    .map_err(internal)?;
                Some(args)
            }
            // LXC guests mount the current runtime release.
            GuestKind::Lxc => {
                parts
                    .pve
                    .set_bind_mount(record.vmid, 0, &self.runtime_mount()?)
                    .await
                    .map_err(internal)?;
                None
            }
        };
        // The fence: re-read the guest just before starting it.
        let config = parts
            .pve
            .guest_config(&parts.node, kind, record.vmid)
            .await
            .map_err(internal)?;
        check_fence(&config, expected_args.as_deref()).map_err(precondition)?;

        let identity = ResolvedWorkloadIdentity::new(
            record.uid,
            record.gid,
            Vec::new(),
            "proxmox".into(),
            record.image_digest.clone(),
        )
        .map_err(internal)?;
        let channel = match kind {
            GuestKind::Lxc => Channel::Unix {
                host_socket: paths.control_socket(),
            },
            GuestKind::Vm => {
                let (guest_cid, port) = vm::vsock_addresses(record.vmid)
                    .ok_or_else(|| internal("VMID too large for a vsock CID"))?;
                Channel::Vsock { guest_cid, port }
            }
        };
        let material = boundary::provision(BoundaryInput {
            sandbox_id: &record.sandbox_id,
            vmid: record.vmid,
            kind,
            image_digest: &record.image_digest,
            identity: &identity,
            network_device_count: 0,
            child_env: record
                .child_env
                .clone()
                .into_iter()
                .collect::<HashMap<_, _>>(),
            launch,
            channel,
        })
        .map_err(internal)?;

        let plan = InitPlan {
            v: InitPlan::VERSION,
            uid: record.uid,
            gid: record.gid,
            workspace: Some(WORKSPACE.into()),
            hostname: (kind == GuestKind::Vm).then(|| record.guest_name.clone()),
            env: runtime_environment(record),
            stop_grace_secs: RUNTIME_STOP_GRACE_SECS,
        };
        match kind {
            GuestKind::Lxc => staging::stage_lxc_channel(&paths, &material, &plan, &parts.owners),
            GuestKind::Vm => {
                staging::stage_vm_fwcfg(&paths, &material, &plan, &parts.owners).map(drop)
            }
        }
        .map_err(internal)?;

        let ca = parts.gateway_ca.as_ref().map(|_| paths.gateway_ca());
        let env = SupervisorEnv {
            sandbox_id: &record.sandbox_id,
            sandbox_name: &record.sandbox_name,
            gateway_endpoint: &self.config().grpc_endpoint,
            gateway_ca: ca.as_deref(),
            main_process_spec: &record.main_process_spec,
            uid: record.uid,
            gid: record.gid,
            log_level: &record.log_level,
            state_dir: &paths.state,
        }
        .render();
        staging::stage_supervisor(
            &paths,
            &material,
            &env,
            parts.gateway_ca.as_deref(),
            &parts.owners,
        )
        .map_err(internal)?;

        parts.supervisors.reset(&record.sandbox_id).await;
        parts
            .supervisors
            .start(&record.sandbox_id)
            .await
            .map_err(internal)?;
        let running = HostRecord {
            stopped: false,
            launched_at: unix_now(),
            ..record.clone()
        };
        staging::write_record(&paths, &running, &parts.owners).map_err(internal)?;
        if let Err(error) = parts.pve.start(kind, record.vmid).await {
            let _ = parts.supervisors.stop(&record.sandbox_id).await;
            return Err(internal(format!("{error}{}", console_tail(&paths, kind))));
        }
        Ok(())
    }

    /// Start a stopped sandbox with the gateway's fresh credentials.
    pub async fn start_sandbox(
        &self,
        request: &StartSandboxRequest,
    ) -> Result<(), ComputeDriverError> {
        let launch = boundary::decode_launch_authentication(&request.launch_authentication)
            .map_err(precondition)?;
        let lock = self.lock_for(&request.sandbox_id);
        let _guard = lock.lock().await;
        let (mut record, observed) = self.owned(&request.sandbox_id).await?;
        if matches!(observed.state, GuestState::Power(PowerState::Running)) {
            // A new generation needs a fresh supervisor and guest boot.
            self.stop_guest(&record).await?;
        }
        if let Some(sandbox) = &request.sandbox {
            record.child_env = agent_environment(sandbox);
            record.main_process_spec =
                MainProcessConfig::encode_driver_spec_base64url(sandbox.spec.as_ref())
                    .map_err(internal)?;
        }
        self.launch(&record, &launch).await?;
        let _ = self.refresh().await;
        Ok(())
    }

    /// Stop a sandbox, keeping its disk.
    pub async fn stop_sandbox(&self, sandbox_id: &str) -> Result<(), ComputeDriverError> {
        let lock = self.lock_for(sandbox_id);
        let _guard = lock.lock().await;
        let (record, _) = self.owned(sandbox_id).await?;
        self.stop_guest(&record).await?;
        let _ = self.refresh().await;
        Ok(())
    }

    async fn stop_guest(&self, record: &HostRecord) -> Result<(), ComputeDriverError> {
        let parts = self.parts();
        let paths = SandboxPaths::new(&self.config().state_dir, &record.sandbox_id);
        // Record intent first, so the stop is reported as requested.
        let stopped = HostRecord {
            stopped: true,
            ..record.clone()
        };
        staging::write_record(&paths, &stopped, &parts.owners).map_err(internal)?;
        // The supervisor ends the workload gracefully over the sandbox
        // protocol (the runtime does not act on signals); then the guest,
        // whose init powers off once the runtime is gone.
        parts
            .supervisors
            .stop(&record.sandbox_id)
            .await
            .map_err(internal)?;
        let timeout = Duration::from_secs(self.config().stop_timeout_secs);
        parts
            .pve
            .shutdown(record.guest_kind(), record.vmid, timeout)
            .await
            .map_err(internal)
    }

    /// Delete a sandbox's guest and files. Returns `false` when there was
    /// nothing to delete: the gateway also calls this to clean up after a
    /// failed create, so deleting an unknown sandbox must succeed.
    pub async fn delete_sandbox(&self, sandbox_id: &str) -> Result<bool, ComputeDriverError> {
        let lock = self.lock_for(sandbox_id);
        let _guard = lock.lock().await;
        let parts = self.parts();
        self.refresh().await.map_err(internal)?;
        let paths = SandboxPaths::new(&self.config().state_dir, sandbox_id);
        let record = staging::read_record(&paths).map_err(internal)?;
        let observed = self.observed(sandbox_id);
        self.clear_provisioning(sandbox_id);

        match (record, observed) {
            (None, None) => Ok(false),
            (record, Some(observed)) => {
                if record
                    .as_ref()
                    .is_some_and(|record| record.vmid != observed.vmid)
                {
                    return Err(precondition(format!(
                        "sandbox {sandbox_id}: host record and guest {} disagree; refusing to delete",
                        observed.vmid
                    )));
                }
                let kind = guest_kind(observed.marker.kind);
                // Power off at once: the guest and its disks are destroyed
                // next, so a graceful shutdown only delays the delete by the
                // workload's TERM handling and the runtime's grace period.
                // Always, even if it looks stopped: Proxmox's status cache can
                // show a guest that just started as stopped, and it cannot be
                // destroyed while running. Stopping the guest first also ends
                // the workload, so the supervisor has nothing left to wait
                // for and is killed rather than stopped.
                parts
                    .pve
                    .stop(kind, observed.vmid)
                    .await
                    .map_err(internal)?;
                let _ = parts.supervisors.kill(sandbox_id).await;
                parts
                    .pve
                    .destroy(kind, observed.vmid)
                    .await
                    .map_err(internal)?;
                staging::remove_all(&paths).map_err(internal)?;
                let _ = self.refresh().await;
                Ok(true)
            }
            // The guest is gone (or no longer ours): only our files remain.
            (Some(_), None) => {
                let _ = parts.supervisors.kill(sandbox_id).await;
                staging::remove_all(&paths).map_err(internal)?;
                Ok(true)
            }
        }
    }

    /// The host record and observed guest of a sandbox, both required to
    /// agree before the driver acts on it.
    async fn owned(
        &self,
        sandbox_id: &str,
    ) -> Result<(HostRecord, Observation), ComputeDriverError> {
        self.refresh().await.map_err(internal)?;
        let paths = SandboxPaths::new(&self.config().state_dir, sandbox_id);
        let record = staging::read_record(&paths)
            .map_err(internal)?
            .ok_or(ComputeDriverError::NotFound)?;
        let observed = self
            .observed(sandbox_id)
            .ok_or(ComputeDriverError::NotFound)?;
        if observed.vmid != record.vmid {
            return Err(precondition(format!(
                "sandbox {sandbox_id}: host record and guest {} disagree",
                observed.vmid
            )));
        }
        Ok((record, observed))
    }

    /// The scanned (ownership-checked) guest of a sandbox.
    fn observed(&self, sandbox_id: &str) -> Option<Observation> {
        self.inner
            .last_scan
            .read()
            .expect("scan lock")
            .get(sandbox_id)
            .cloned()
    }
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// The last lines of the guest's console, to explain a failed start.
/// LXC: written by our init. VM: QEMU's serial console file.
fn console_tail(paths: &SandboxPaths, kind: GuestKind) -> String {
    const LINES: usize = 15;
    let file = match kind {
        GuestKind::Lxc => paths.channel.join("console.log"),
        GuestKind::Vm => paths.console_log(),
    };
    let Ok(text) = std::fs::read_to_string(&file) else {
        return String::new();
    };
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    let tail = lines[lines.len().saturating_sub(LINES)..].join("\n");
    format!("\nguest console ({}):\n{tail}", file.display())
}

const fn guest_kind(kind: MarkerKind) -> GuestKind {
    match kind {
        MarkerKind::Vm => GuestKind::Vm,
        MarkerKind::Lxc => GuestKind::Lxc,
    }
}

/// The overlay shown while a sandbox is created (or after that failed).
fn pending(request: &SandboxRequest, state: GuestState) -> Observation {
    Observation {
        vmid: 0,
        guest_name: String::new(),
        marker: Marker {
            v: Marker::VERSION,
            pool: String::new(),
            sandbox_id: request.sandbox_id.clone(),
            sandbox_name: request.sandbox_name.clone(),
            namespace: request.namespace.clone(),
            workspace: request.workspace.clone(),
            kind: MarkerKind::from(request.guest),
        },
        state,
    }
}

/// The agent's environment: template, then spec (later wins). It travels
/// inside the authenticated bootstrap, never through Proxmox config.
fn agent_environment(sandbox: &DriverSandbox) -> BTreeMap<String, String> {
    let mut environment = BTreeMap::new();
    if let Some(spec) = &sandbox.spec {
        if let Some(template) = &spec.template {
            environment.extend(template.environment.clone());
        }
        environment.extend(spec.environment.clone());
    }
    environment
}

/// Non-secret settings for `openshell-sandbox` itself (as in the VM driver).
fn runtime_environment(record: &HostRecord) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("HOME".into(), "/root".into()),
        (
            "PATH".into(),
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
        ),
        ("TERM".into(), "xterm".into()),
        (sandbox_env::SANDBOX_ID.into(), record.sandbox_id.clone()),
        (sandbox_env::SANDBOX.into(), record.sandbox_name.clone()),
        (sandbox_env::LOG_LEVEL.into(), record.log_level.clone()),
        (sandbox_env::TELEMETRY_ENABLED.into(), "false".into()),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DriverConfig;
    use crate::status::StopReason;
    use crate::testing::{TestDriver, launch_authentication, test_driver};
    use openshell_core::proto::compute::v1::{DriverSandboxSpec, DriverSandboxTemplate};

    fn sandbox(id: &str, image: &str, guest: &str) -> DriverSandbox {
        let driver_config = openshell_core::proto_struct::json_object_to_struct(
            serde_json::json!({ "guest": guest })
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
        DriverSandbox {
            id: id.into(),
            name: format!("name-{id}"),
            workspace: "default".into(),
            spec: Some(DriverSandboxSpec {
                launch_authentication: serde_json::to_vec(&launch_authentication("generation-1"))
                    .unwrap(),
                environment: [("API_KEY".to_string(), "secret".to_string())].into(),
                template: Some(DriverSandboxTemplate {
                    image: image.into(),
                    driver_config: Some(driver_config),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn driver() -> TestDriver {
        test_driver(DriverConfig {
            allow_driver_config: true,
            ..DriverConfig::default()
        })
    }

    /// Wait for background provisioning to settle.
    async fn settled(test: &TestDriver, id: &str) -> GuestState {
        for _ in 0..200 {
            if let Some(observation) = test.driver.inner.published.read().unwrap().get(id)
                && observation.state != GuestState::Provisioning
            {
                return observation.state.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{id} never settled");
    }

    fn paths(test: &TestDriver, id: &str) -> SandboxPaths {
        SandboxPaths::new(test.state.path(), id)
    }

    #[tokio::test]
    async fn lxc_sandbox_gets_runtime_and_channel_mounts() {
        let test = driver();
        test.driver
            .create_sandbox(&sandbox("a", "img", "lxc"))
            .unwrap();
        assert_eq!(
            settled(&test, "a").await,
            GuestState::Power(PowerState::Running)
        );

        let guest = test.pve.guest(9000).unwrap();
        let runtime = std::fs::canonicalize(test.state.path().join("runtime")).unwrap();
        assert_eq!(
            guest.config.get("mp0").unwrap(),
            &format!("{},mp=/opt/openshell/bin,ro=1", runtime.display())
        );
        let channel = paths(&test, "a").channel;
        assert_eq!(
            guest.config.get("mp1").unwrap(),
            &format!("{},mp=/.openshell/channel", channel.display())
        );
        assert!(guest.config.get("args").is_none());
        assert_eq!(
            guest.config.raw_lxc,
            [("lxc.cgroup2.pids.max".to_string(), "4096".to_string())]
        );
        assert!(channel.join("sandbox/bootstrap.json").exists());
        assert_eq!(test.supervisors.log(), ["start a"]);

        // The agent's env lives only in the root-only host record.
        let record = staging::read_record(&paths(&test, "a")).unwrap().unwrap();
        assert_eq!(record.child_env["API_KEY"], "secret");
        assert!(!guest.config.description().unwrap().contains("secret"));
    }

    #[tokio::test]
    async fn images_of_existing_sandboxes_are_kept() {
        let test = driver();
        test.driver
            .create_sandbox(&sandbox("a", "img", "vm"))
            .unwrap();
        settled(&test, "a").await;

        test.driver.prune_images().await.unwrap();
        let digest = format!("sha256:{}", "0".repeat(64));
        assert_eq!(
            test.images.prune_calls.lock().unwrap().clone(),
            [Some([digest].into())]
        );
    }

    #[tokio::test]
    async fn images_are_not_pruned_while_a_sandbox_is_created() {
        let test = driver();
        let request = validate::validate(test.driver.config(), &sandbox("b", "img", "vm")).unwrap();
        test.driver
            .set_provisioning(pending(&request, GuestState::Provisioning));

        test.driver.prune_images().await.unwrap();
        assert_eq!(test.images.prune_calls.lock().unwrap().clone(), [None]);
    }

    #[tokio::test]
    async fn duplicate_create_is_rejected() {
        let test = driver();
        test.driver
            .create_sandbox(&sandbox("a", "img", "vm"))
            .unwrap();
        let again = test.driver.create_sandbox(&sandbox("a", "img", "vm"));
        assert!(matches!(again, Err(ComputeDriverError::AlreadyExists)));
    }

    #[tokio::test]
    async fn failed_provisioning_leaves_nothing_behind() {
        let test = driver();
        test.pve.fail_next("start");
        test.driver
            .create_sandbox(&sandbox("a", "img", "vm"))
            .unwrap();

        assert!(
            matches!(settled(&test, "a").await, GuestState::Failed(message) if message.contains("start"))
        );
        assert!(test.pve.guest(9000).is_none(), "half-built guest destroyed");
        assert!(!paths(&test, "a").root.exists(), "host files removed");

        // The gateway's cleanup delete then succeeds and clears the failure.
        assert!(!test.driver.delete_sandbox("a").await.unwrap());
        assert!(test.driver.get_sandbox("a").is_none());
    }

    #[tokio::test]
    async fn unpullable_images_fail_cleanly() {
        let test = driver();
        test.driver
            .create_sandbox(&sandbox("a", "missing/img", "vm"))
            .unwrap();
        assert!(matches!(settled(&test, "a").await, GuestState::Failed(_)));
        assert!(test.pve.guest(9000).is_none());
    }

    #[tokio::test]
    async fn stop_then_start_runs_a_new_generation() {
        let test = driver();
        test.driver
            .create_sandbox(&sandbox("a", "img", "vm"))
            .unwrap();
        settled(&test, "a").await;

        test.driver.stop_sandbox("a").await.unwrap();
        assert_eq!(
            test.driver.inner.published.read().unwrap()["a"].state,
            GuestState::Stopped(StopReason::Requested)
        );

        let start = StartSandboxRequest {
            sandbox_id: "a".into(),
            launch_authentication: serde_json::to_vec(&launch_authentication("generation-2"))
                .unwrap(),
            ..Default::default()
        };
        test.driver.start_sandbox(&start).await.unwrap();
        assert_eq!(
            test.pve.guest(9000).unwrap().summary.power,
            PowerState::Running
        );
        assert_eq!(test.supervisors.log(), ["start a", "stop a", "start a"]);
        let log = test.pve.log();
        let shutdown = log.iter().position(|op| op == "shutdown 9000").unwrap();
        assert!(log[shutdown..].contains(&"start 9000".to_string()));
        let record = staging::read_record(&paths(&test, "a")).unwrap().unwrap();
        assert!(!record.stopped);
    }

    #[tokio::test]
    async fn delete_removes_guest_and_host_files() {
        let test = driver();
        test.driver
            .create_sandbox(&sandbox("a", "img", "lxc"))
            .unwrap();
        settled(&test, "a").await;

        assert!(test.driver.delete_sandbox("a").await.unwrap());
        assert!(test.pve.guest(9000).is_none());
        assert!(!paths(&test, "a").root.exists());
        assert!(test.driver.get_sandbox("a").is_none());
        assert!(test.pve.log().contains(&"destroy 9000".to_string()));
    }

    /// OpenShell's conformance suite requires a delete to finish within 10 s
    /// even when the workload is slow to handle TERM, so a delete powers the
    /// guest off instead of shutting it down gracefully.
    #[tokio::test]
    async fn delete_powers_the_guest_off_without_a_graceful_shutdown() {
        let test = driver();
        test.driver
            .create_sandbox(&sandbox("a", "img", "vm"))
            .unwrap();
        settled(&test, "a").await;

        assert!(test.driver.delete_sandbox("a").await.unwrap());
        let log = test.pve.log();
        assert!(!log.contains(&"shutdown 9000".to_string()));
        let stop = log.iter().position(|op| op == "stop 9000").unwrap();
        let destroy = log.iter().position(|op| op == "destroy 9000").unwrap();
        assert!(stop < destroy);
        // The supervisor is killed, not stopped gracefully.
        let supervisors = test.supervisors.log();
        assert_eq!(supervisors.last().map(String::as_str), Some("kill a"));
        assert!(!supervisors.contains(&"stop a".to_string()));
    }

    #[tokio::test]
    async fn refuses_to_act_when_records_disagree() {
        let test = driver();
        test.driver
            .create_sandbox(&sandbox("a", "img", "vm"))
            .unwrap();
        settled(&test, "a").await;

        // Someone points our record at a different guest.
        let mut record = staging::read_record(&paths(&test, "a")).unwrap().unwrap();
        record.vmid = 102;
        let owners = test.driver.parts().owners;
        staging::write_record(&paths(&test, "a"), &record, &owners).unwrap();

        assert!(matches!(
            test.driver.stop_sandbox("a").await,
            Err(ComputeDriverError::Precondition(_))
        ));
        assert!(test.driver.delete_sandbox("a").await.is_err());
        assert!(test.pve.guest(9000).is_some(), "nothing destroyed");
    }

    #[tokio::test]
    async fn stop_and_start_unknown_sandboxes_are_not_found() {
        let test = driver();
        assert!(matches!(
            test.driver.stop_sandbox("ghost").await,
            Err(ComputeDriverError::NotFound)
        ));
        let start = StartSandboxRequest {
            sandbox_id: "ghost".into(),
            launch_authentication: serde_json::to_vec(&launch_authentication("generation-1"))
                .unwrap(),
            ..Default::default()
        };
        assert!(matches!(
            test.driver.start_sandbox(&start).await,
            Err(ComputeDriverError::NotFound)
        ));
    }
}
