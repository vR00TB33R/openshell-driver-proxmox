//! Per-sandbox material for OpenShell's authenticated sandbox boundary.
//!
//! For each run (generation) of a sandbox, the driver hands two parties
//! matching halves of one configuration:
//!
//! - the guest's `openshell-sandbox` gets a [`BoundaryConfig`] plus a TLS
//!   server key pair, and verifies its supervisor with the gateway's public
//!   keys;
//! - the host's `openshell-supervisor` gets the runtime descriptor and the
//!   gateway-issued credentials (auth bundle), which never enter the guest.
//!
//! This mirrors OpenShell's Podman and VM drivers. It is pure: no I/O.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use openshell_core::jwt::SandboxLaunchAuthentication;
use openshell_isolation_interface::contract::{ProvisioningEvidence, ResolvedWorkloadIdentity};
use openshell_sandbox_backend::boundary_protocol::{
    BoundaryConfig, BoundaryListener, GatewayVerificationKey, SandboxRuntimeDescriptor,
    SandboxTlsClientConfig, SandboxTlsServerConfig, SandboxTransport,
    generate_sandbox_tls_material,
};
use serde::Serialize;

use crate::config::GuestKind;

/// Where the guest finds its boundary files (both guest kinds).
pub const GUEST_SANDBOX_DIR: &str = "/.openshell/channel/sandbox";
/// Guest path of the bootstrap file `openshell-sandbox` is launched with.
pub const GUEST_BOOTSTRAP_PATH: &str = "/.openshell/channel/sandbox/bootstrap.json";
/// Names of the files in [`GUEST_SANDBOX_DIR`], in the order
/// [`provision`] returns them.
pub const SANDBOX_FILE_NAMES: [&str; 3] = ["bootstrap.json", "server.crt", "server.key"];

/// Guest path of the supervisor's Unix socket (LXC).
pub const GUEST_CONTROL_SOCKET: &str = "/.openshell/channel/control/control.sock";

/// How the guest's runtime reaches its supervisor. In both cases the runtime
/// dials out, so the guest needs no listening socket on the host side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Channel {
    /// LXC: a Unix socket in the bind-mounted channel directory. The
    /// supervisor sees it at `host_socket`, the guest at
    /// [`GUEST_CONTROL_SOCKET`].
    Unix { host_socket: PathBuf },
    /// VM: vsock to the host. The supervisor accepts only `guest_cid`.
    Vsock { guest_cid: u32, port: u32 },
}

/// Everything the boundary depends on for one generation of one sandbox.
pub struct BoundaryInput<'a> {
    pub sandbox_id: &'a str,
    pub vmid: u32,
    pub kind: GuestKind,
    /// Digest of the image the guest was built from.
    pub image_digest: &'a str,
    pub identity: &'a ResolvedWorkloadIdentity,
    /// Network devices found in the guest config just before start.
    pub network_device_count: u32,
    /// Environment for the agent and its children.
    pub child_env: HashMap<String, String>,
    pub launch: &'a SandboxLaunchAuthentication,
    pub channel: Channel,
}

/// One file for the guest's `sandbox/` directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestFile {
    pub name: &'static str,
    pub contents: Vec<u8>,
}

/// The output of [`provision`].
pub struct BoundaryMaterial {
    /// Files for [`GUEST_SANDBOX_DIR`], owned by the workload identity.
    pub sandbox_files: Vec<GuestFile>,
    /// Payload for `openshell-supervisor --backend-descriptor-file`.
    pub runtime_descriptor: Vec<u8>,
    /// Supervisor credentials for `--auth-bundle-file`. Secret.
    pub auth_bundle: Vec<u8>,
}

impl std::fmt::Debug for BoundaryMaterial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BoundaryMaterial(<secret>)")
    }
}

#[derive(Debug, thiserror::Error)]
#[error("cannot provision the sandbox boundary: {0}")]
pub struct BoundaryError(String);

fn error(cause: impl std::fmt::Display) -> BoundaryError {
    BoundaryError(cause.to_string())
}

/// What the driver proves about the outer network fence. The supervisor
/// binds this, as a digest, to the generation it launches.
#[derive(Serialize)]
struct FenceEvidence<'a> {
    driver: &'static str,
    guest: &'static str,
    vmid: u32,
    generation: &'a str,
    network_device_count: u32,
}

pub fn provision(input: BoundaryInput<'_>) -> Result<BoundaryMaterial, BoundaryError> {
    let launch = input.launch;
    launch.validate().map_err(error)?;
    if input.network_device_count != 0 {
        return Err(error(format!(
            "guest {} has {} network device(s); sandboxes must have none",
            input.vmid, input.network_device_count
        )));
    }

    let generation = launch.supervisor.runtime_generation.to_string();
    let session_id = launch.supervisor.session_id;
    let tls = generate_sandbox_tls_material(session_id).map_err(error)?;

    let guest = match input.kind {
        GuestKind::Vm => "vm",
        GuestKind::Lxc => "lxc",
    };
    let evidence = serde_json::to_vec(&FenceEvidence {
        driver: "proxmox",
        guest,
        vmid: input.vmid,
        generation: &generation,
        network_device_count: input.network_device_count,
    })
    .map_err(error)?;
    let provisioning_evidence =
        ProvisioningEvidence::from_enforcement_evidence(&generation, &evidence).map_err(error)?;
    provisioning_evidence.validate(&generation).map_err(error)?;

    let resource_claims = BTreeMap::from([
        ("proxmox.vmid".to_string(), input.vmid.to_string()),
        ("proxmox.guest".to_string(), guest.to_string()),
        (
            "proxmox.image_identity".to_string(),
            input.image_digest.to_string(),
        ),
    ]);

    let verification_keys = launch
        .verification_keys
        .iter()
        .map(|key| {
            String::from_utf8(key.public_key_pem.clone())
                .map(|public_key_pem| GatewayVerificationKey {
                    key_id: key.key_id.clone(),
                    public_key_pem,
                })
                .map_err(error)
        })
        .collect::<Result<Vec<_>, _>>()?;

    let server_tls = SandboxTlsServerConfig {
        certificate_chain_path: PathBuf::from(format!("{GUEST_SANDBOX_DIR}/server.crt")),
        private_key_path: PathBuf::from(format!("{GUEST_SANDBOX_DIR}/server.key")),
    };
    let (listener, transport) = match input.channel {
        Channel::Unix { host_socket } => (
            BoundaryListener::RuntimeInitiatedUnix {
                socket_path: PathBuf::from(GUEST_CONTROL_SOCKET),
                tls: server_tls,
            },
            SandboxTransport::RuntimeInitiatedUnix {
                socket_path: host_socket,
            },
        ),
        Channel::Vsock { guest_cid, port } => (
            BoundaryListener::RuntimeInitiatedVsock {
                host_port: port,
                tls: server_tls,
            },
            SandboxTransport::RuntimeInitiatedVsock { guest_cid, port },
        ),
    };

    let bootstrap = BoundaryConfig {
        boundary_id: input.sandbox_id.to_string(),
        generation: generation.clone(),
        session_id,
        session_rotation: launch.supervisor.session_rotation,
        auth_epoch: launch.supervisor.auth_epoch,
        gateway_id: launch.gateway_id.clone(),
        verification_keys,
        listener,
        resource_claims: resource_claims.clone(),
        resource_claim_files: BTreeMap::new(),
        workload_identity: input.identity.clone(),
        provisioning_evidence: provisioning_evidence.clone(),
        child_env: input.child_env,
    };
    let descriptor = SandboxRuntimeDescriptor {
        boundary_id: input.sandbox_id.to_string(),
        generation,
        session_id,
        transport,
        tls: SandboxTlsClientConfig {
            server_name: tls.server_name,
            trust_anchor_pem: tls.trust_anchor_pem,
        },
        // The supervisor runs on the host: guest aliases resolve to loopback.
        host_gateway_ip: Some(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
        resource_claims,
        workload_identity: input.identity.clone(),
        provisioning_evidence,
    };

    Ok(BoundaryMaterial {
        sandbox_files: vec![
            GuestFile {
                name: "bootstrap.json",
                contents: serde_json::to_vec(&bootstrap).map_err(error)?,
            },
            GuestFile {
                name: "server.crt",
                contents: tls.certificate_chain_pem.into_bytes(),
            },
            GuestFile {
                name: "server.key",
                contents: tls.private_key_pem.into_bytes(),
            },
        ],
        runtime_descriptor: descriptor.backend_descriptor().map_err(error)?.payload,
        auth_bundle: serde_json::to_vec(&launch.supervisor).map_err(error)?,
    })
}

/// Decode and check the gateway's `launch_authentication` bytes.
pub fn decode_launch_authentication(
    encoded: &[u8],
) -> Result<SandboxLaunchAuthentication, BoundaryError> {
    let launch: SandboxLaunchAuthentication = serde_json::from_slice(encoded)
        .map_err(|cause| error(format!("decode launch authentication: {cause}")))?;
    launch
        .validate()
        .map_err(|cause| error(format!("invalid launch authentication: {cause}")))?;
    Ok(launch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use openshell_sandbox_backend::boundary_protocol::{BoundaryConfig, SandboxRuntimeDescriptor};

    fn launch() -> SandboxLaunchAuthentication {
        crate::testing::launch_authentication("generation-1")
    }

    fn identity() -> ResolvedWorkloadIdentity {
        ResolvedWorkloadIdentity::new(1000, 1000, Vec::new(), "image".into(), "sha256:abc".into())
            .unwrap()
    }

    fn input<'a>(
        launch: &'a SandboxLaunchAuthentication,
        identity: &'a ResolvedWorkloadIdentity,
        channel: Channel,
    ) -> BoundaryInput<'a> {
        BoundaryInput {
            sandbox_id: "sbx-1",
            vmid: 9000,
            kind: GuestKind::Vm,
            image_digest: "sha256:abc",
            identity,
            network_device_count: 0,
            child_env: HashMap::from([("FOO".to_string(), "bar".to_string())]),
            launch,
            channel,
        }
    }

    fn file<'a>(material: &'a BoundaryMaterial, name: &str) -> &'a [u8] {
        &material
            .sandbox_files
            .iter()
            .find(|file| file.name == name)
            .unwrap()
            .contents
    }

    #[test]
    fn vsock_halves_describe_the_same_boundary() {
        let (launch, identity) = (launch(), identity());
        let material = provision(input(
            &launch,
            &identity,
            Channel::Vsock {
                guest_cid: 19000,
                port: 24500,
            },
        ))
        .unwrap();

        let bootstrap: BoundaryConfig =
            serde_json::from_slice(file(&material, "bootstrap.json")).unwrap();
        let descriptor: SandboxRuntimeDescriptor =
            serde_json::from_slice(&material.runtime_descriptor).unwrap();

        assert_eq!(bootstrap.boundary_id, "sbx-1");
        assert_eq!(bootstrap.generation, descriptor.generation);
        assert_eq!(bootstrap.session_id, descriptor.session_id);
        assert_eq!(
            bootstrap.provisioning_evidence,
            descriptor.provisioning_evidence
        );
        assert_eq!(bootstrap.resource_claims["proxmox.vmid"], "9000");
        assert_eq!(bootstrap.child_env["FOO"], "bar");
        assert!(matches!(
            bootstrap.listener,
            BoundaryListener::RuntimeInitiatedVsock {
                host_port: 24500,
                ..
            }
        ));
        assert_eq!(
            descriptor.transport,
            SandboxTransport::RuntimeInitiatedVsock {
                guest_cid: 19000,
                port: 24500
            }
        );
        assert!(String::from_utf8_lossy(file(&material, "server.key")).contains("PRIVATE KEY"));
    }

    #[test]
    fn unix_channel_uses_guest_and_host_paths() {
        let (launch, identity) = (launch(), identity());
        let host_socket = PathBuf::from(
            "/var/lib/openshell-proxmox/sandboxes/sbx-1/channel/control/control.sock",
        );
        let material = provision(input(
            &launch,
            &identity,
            Channel::Unix {
                host_socket: host_socket.clone(),
            },
        ))
        .unwrap();
        let bootstrap: BoundaryConfig =
            serde_json::from_slice(file(&material, "bootstrap.json")).unwrap();
        let descriptor: SandboxRuntimeDescriptor =
            serde_json::from_slice(&material.runtime_descriptor).unwrap();
        assert!(matches!(
            bootstrap.listener,
            BoundaryListener::RuntimeInitiatedUnix { ref socket_path, .. }
                if socket_path == std::path::Path::new(GUEST_CONTROL_SOCKET)
        ));
        assert_eq!(
            descriptor.transport,
            SandboxTransport::RuntimeInitiatedUnix {
                socket_path: host_socket
            }
        );
    }

    #[test]
    fn secrets_stay_out_of_the_guest() {
        let (launch, identity) = (launch(), identity());
        let material = provision(input(
            &launch,
            &identity,
            Channel::Vsock {
                guest_cid: 19000,
                port: 24500,
            },
        ))
        .unwrap();
        for file in &material.sandbox_files {
            let text = String::from_utf8_lossy(&file.contents);
            assert!(!text.contains("gateway.token.value"), "{} leaks", file.name);
            assert!(!text.contains("sandbox.token.value"), "{} leaks", file.name);
        }
        assert!(String::from_utf8_lossy(&material.auth_bundle).contains("gateway.token.value"));
        assert_eq!(format!("{material:?}"), "BoundaryMaterial(<secret>)");
    }

    #[test]
    fn refuses_a_guest_with_a_network_device() {
        let (launch, identity) = (launch(), identity());
        let mut request = input(
            &launch,
            &identity,
            Channel::Vsock {
                guest_cid: 19000,
                port: 24500,
            },
        );
        request.network_device_count = 1;
        let error = provision(request).unwrap_err().to_string();
        assert!(error.contains("network device"), "{error}");
    }

    #[test]
    fn decodes_and_validates_launch_authentication() {
        let encoded = serde_json::to_vec(&launch()).unwrap();
        assert!(decode_launch_authentication(&encoded).is_ok());
        assert!(decode_launch_authentication(b"{}").is_err());

        let mut no_keys = launch();
        no_keys.verification_keys.clear();
        let encoded = serde_json::to_vec(&no_keys).unwrap();
        assert!(decode_launch_authentication(&encoded).is_err());
    }
}
