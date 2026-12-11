//! What the driver tells the gateway during protocol negotiation.

use openshell_core::extension_protocol::{
    COMPUTE_LAUNCH_AUTHENTICATION, ExtensionFamily, extension_metadata,
};
use openshell_core::proto::compute::v1::{
    CpuResourceCapabilities, GetCapabilitiesResponse, GpuResourceCapabilities,
    MemoryResourceCapabilities, ResourceCapabilities,
};

use crate::config::DriverConfig;

/// Name the gateway uses for this driver (`compute_driver = "proxmox"`).
pub const DRIVER_NAME: &str = "proxmox";
/// Implementation name reported in extension metadata.
pub const IMPLEMENTATION_NAME: &str = "openshell-driver-proxmox";
/// This driver's own version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn capabilities(config: &DriverConfig) -> GetCapabilitiesResponse {
    let mut extension =
        extension_metadata(ExtensionFamily::Compute, IMPLEMENTATION_NAME, VERSION, []);
    // Sandboxes get per-generation credentials from the gateway, which
    // therefore must have launch signing configured.
    extension
        .required_capabilities
        .push(COMPUTE_LAUNCH_AUTHENTICATION.to_string());

    GetCapabilitiesResponse {
        driver_name: DRIVER_NAME.to_string(),
        driver_version: VERSION.to_string(),
        default_image: config.default_image.clone(),
        // The gateway stops sandboxes on shutdown and restarts them later.
        gateway_manages_lifecycle: true,
        supports_sandbox_authentication: false,
        // Ready also requires the supervisor's gateway session.
        driver_reports_runtime_readiness: false,
        resource_capabilities: Some(ResourceCapabilities {
            cpu: Some(CpuResourceCapabilities {
                limit_supported: true,
            }),
            memory: Some(MemoryResourceCapabilities {
                limit_supported: true,
            }),
            gpu: Some(GpuResourceCapabilities {
                default_selection_supported: false,
                count_selection_supported: false,
            }),
        }),
        rootfs_tar_staging_dir: String::new(),
        rootfs_tar_max_bytes: 0,
        extension: Some(extension),
        resource_admission_policy: config.admission().acknowledgement(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openshell_core::extension_protocol::{gateway_metadata, negotiate};

    #[test]
    fn negotiates_with_a_gateway() {
        let response = capabilities(&DriverConfig::default());
        let gateway = gateway_metadata(ExtensionFamily::Compute);
        let negotiated = negotiate(
            ExtensionFamily::Compute,
            DRIVER_NAME,
            &gateway,
            response.extension.clone(),
        )
        .unwrap();
        assert!(
            negotiated
                .required_capabilities
                .iter()
                .any(|capability| capability == COMPUTE_LAUNCH_AUTHENTICATION)
        );
        assert!(response.gateway_manages_lifecycle);
        assert!(!response.driver_reports_runtime_readiness);
    }

    #[test]
    fn acknowledges_the_configured_admission_policy() {
        let config = DriverConfig {
            allow_driver_config: true,
            ..DriverConfig::default()
        };
        let response = capabilities(&config);
        config
            .admission()
            .verify_acknowledgement(&response.resource_admission_policy)
            .unwrap();
        DriverConfig::default()
            .admission()
            .verify_acknowledgement(&response.resource_admission_policy)
            .unwrap_err();
    }
}
