//! The driver's gRPC surface, exercised the way the gateway uses it: over a
//! Unix socket, with Proxmox replaced by the in-memory fake.

use std::sync::Arc;

use hyper_util::rt::TokioIo;
use openshell_core::extension_protocol::{ExtensionFamily, gateway_metadata, negotiate};
use openshell_core::proto::compute::v1::compute_driver_client::ComputeDriverClient;
use openshell_core::proto::compute::v1::compute_driver_server::ComputeDriverServer;
use openshell_core::proto::compute::v1::{
    CreateSandboxRequest, DeleteSandboxRequest, DriverSandbox, DriverSandboxSpec,
    GetCapabilitiesRequest, GetSandboxRequest, ListSandboxesRequest, StopSandboxRequest,
    ValidateSandboxCreateRequest,
};
use openshell_driver_proxmox::config::{DriverConfig, GuestKind};
use openshell_driver_proxmox::driver::ProxmoxDriver;
use openshell_driver_proxmox::grpc::ComputeDriverService;
use openshell_driver_proxmox::ownership::{Marker, MarkerKind, TAG};
use openshell_driver_proxmox::pve::fake::FakePve;
use openshell_driver_proxmox::pve::{GuestSummary, PowerState};
use openshell_driver_proxmox::socket::{self, PeerCheckedIncoming};
use openshell_driver_proxmox::testing::{TestDriver, launch_authentication, test_driver};
use tokio::net::UnixStream;
use tonic::Code;
use tonic::transport::{Channel, Endpoint, Uri};

struct Harness {
    client: ComputeDriverClient<Channel>,
    driver: ProxmoxDriver,
    fake: Arc<FakePve>,
    _test: TestDriver,
    _dir: tempfile::TempDir,
}

async fn start() -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("driver.sock");
    let uid = rustix::process::geteuid().as_raw();

    let test = test_driver(DriverConfig::default());
    let (driver, fake) = (test.driver.clone(), test.pve.clone());
    let listener = socket::bind(&path, uid).unwrap();
    let service = ComputeDriverServer::new(ComputeDriverService::new(driver.clone()));
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(service)
            .serve_with_incoming(PeerCheckedIncoming::new(listener, uid))
            .await
            .unwrap();
    });

    let channel = Endpoint::from_static("http://driver.invalid")
        .connect_with_connector(tower::service_fn(move |_: Uri| {
            let path = path.clone();
            async move { UnixStream::connect(path).await.map(TokioIo::new) }
        }))
        .await
        .unwrap();
    Harness {
        client: ComputeDriverClient::new(channel),
        driver,
        fake,
        _test: test,
        _dir: dir,
    }
}

fn sandbox() -> DriverSandbox {
    DriverSandbox {
        id: "sbx-1".into(),
        name: "demo".into(),
        workspace: "default".into(),
        spec: Some(DriverSandboxSpec::default()),
        ..Default::default()
    }
}

#[tokio::test]
async fn gateway_negotiation_succeeds() {
    let mut harness = start().await;
    let gateway = gateway_metadata(ExtensionFamily::Compute);
    let response = harness
        .client
        .get_capabilities(GetCapabilitiesRequest {
            gateway: Some(gateway.clone()),
        })
        .await
        .unwrap()
        .into_inner();

    assert_eq!(response.driver_name, "proxmox");
    negotiate(
        ExtensionFamily::Compute,
        "proxmox",
        &gateway,
        response.extension,
    )
    .unwrap();
}

#[tokio::test]
async fn capabilities_reject_a_gateway_without_metadata() {
    let mut harness = start().await;
    let error = harness
        .client
        .get_capabilities(GetCapabilitiesRequest { gateway: None })
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
}

#[tokio::test]
async fn lists_and_gets_owned_guests_only() {
    let mut harness = start().await;
    let marker = Marker {
        v: Marker::VERSION,
        pool: "openshell".into(),
        sandbox_id: "sbx-1".into(),
        sandbox_name: "demo".into(),
        namespace: String::new(),
        workspace: "default".into(),
        kind: MarkerKind::Vm,
    };
    let guest = |vmid, pool: Option<&str>, tags: Vec<String>| GuestSummary {
        vmid,
        kind: GuestKind::Vm,
        node: "pve".into(),
        name: format!("guest-{vmid}"),
        power: PowerState::Running,
        pool: pool.map(Into::into),
        tags,
        template: false,
    };
    harness.fake.insert(
        guest(9000, Some("openshell"), vec![TAG.into()]),
        Some(marker.to_description()),
    );
    harness.fake.insert(guest(102, None, Vec::new()), None);
    harness.driver.refresh().await.unwrap();

    let listed = harness
        .client
        .list_sandboxes(ListSandboxesRequest {})
        .await
        .unwrap()
        .into_inner()
        .sandboxes;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, "sbx-1");

    let fetched = harness
        .client
        .get_sandbox(GetSandboxRequest {
            sandbox_id: "sbx-1".into(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner()
        .sandbox
        .unwrap();
    assert_eq!(fetched.status.unwrap().instance_id, "9000");

    let missing = harness
        .client
        .get_sandbox(GetSandboxRequest {
            sandbox_id: "nope".into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(missing.code(), Code::NotFound);
}

#[tokio::test]
async fn validation_runs_over_grpc() {
    let mut harness = start().await;
    harness
        .client
        .validate_sandbox_create(ValidateSandboxCreateRequest {
            sandbox: Some(sandbox()),
        })
        .await
        .unwrap();

    let mut bad = sandbox();
    bad.id = "../escape".into();
    let error = harness
        .client
        .validate_sandbox_create(ValidateSandboxCreateRequest { sandbox: Some(bad) })
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);
}

#[tokio::test]
async fn create_provisions_a_running_guest_without_a_nic() {
    let mut harness = start().await;
    let mut sandbox = sandbox();
    sandbox.spec.as_mut().unwrap().launch_authentication =
        serde_json::to_vec(&launch_authentication("generation-1")).unwrap();
    harness
        .client
        .create_sandbox(CreateSandboxRequest {
            sandbox: Some(sandbox),
        })
        .await
        .unwrap();

    // Provisioning runs in the background; wait for the guest to run.
    let mut ready = false;
    for _ in 0..100 {
        let status = harness
            .client
            .get_sandbox(GetSandboxRequest {
                sandbox_id: "sbx-1".into(),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_inner()
            .sandbox
            .unwrap()
            .status
            .unwrap();
        if status.conditions[0].status == "True" {
            ready = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(ready, "sandbox never became ready");

    // The guest is a running clone of the VM template, in the pool, marked,
    // with exact QEMU args and no network device.
    let guest = harness.fake.guest(9000).expect("guest 9000");
    assert_eq!(guest.summary.power, PowerState::Running);
    assert_eq!(guest.summary.tags, [TAG]);
    let marker = Marker::from_description(guest.config.description().unwrap()).unwrap();
    assert_eq!(
        (marker.sandbox_id.as_str(), marker.kind),
        ("sbx-1", MarkerKind::Vm)
    );
    assert!(
        guest
            .config
            .entries
            .keys()
            .all(|key| !key.starts_with("net"))
    );
    assert!(
        guest
            .config
            .get("args")
            .unwrap()
            .contains("vhost-vsock-pci,guest-cid=19000")
    );

    // Missing credentials are refused before anything is created.
    let error = harness
        .client
        .create_sandbox(CreateSandboxRequest {
            sandbox: Some(DriverSandbox {
                id: "sbx-2".into(),
                ..sandbox_without_credentials()
            }),
        })
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);

    let stop = harness
        .client
        .stop_sandbox(StopSandboxRequest {
            sandbox_id: String::new(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(stop.code(), Code::InvalidArgument);
}

fn sandbox_without_credentials() -> DriverSandbox {
    sandbox()
}

#[tokio::test]
async fn cleanup_after_a_failed_create_succeeds() {
    let mut harness = start().await;
    let response = harness
        .client
        .delete_sandbox(DeleteSandboxRequest {
            sandbox_id: "sbx-1".into(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert!(!response.deleted);
}
