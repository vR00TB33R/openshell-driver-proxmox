//! Turn a gateway `DriverSandbox` into a checked, fully resolved request.
//!
//! Everything here is pure: no Proxmox or filesystem access. Create runs the
//! same checks before touching anything.

use openshell_core::ComputeDriverError;
use openshell_core::proto::compute::v1::DriverSandbox;
use openshell_core::proto_struct::struct_to_json_value;
use openshell_core::resource_admission::check_sandbox_driver_config;
use serde::Deserialize;

use crate::config::{DriverConfig, GuestKind};
use crate::ownership::is_valid_sandbox_id;
use crate::resources::{self, GuestResources};

/// A sandbox request after validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxRequest {
    pub sandbox_id: String,
    pub sandbox_name: String,
    pub namespace: String,
    pub workspace: String,
    pub image: String,
    pub guest: GuestKind,
    pub resources: GuestResources,
}

/// Per-sandbox settings under `driver_config.proxmox`.
///
/// Honored only when the operator sets `allow_driver_config = true`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SandboxDriverConfig {
    guest: Option<GuestKind>,
}

pub fn validate(
    config: &DriverConfig,
    sandbox: &DriverSandbox,
) -> Result<SandboxRequest, ComputeDriverError> {
    if !is_valid_sandbox_id(&sandbox.id) {
        return invalid("sandbox id must be 1-128 characters of [A-Za-z0-9._-]");
    }
    if sandbox.name.trim().is_empty() {
        return invalid("sandbox name is required");
    }
    let spec = sandbox
        .spec
        .as_ref()
        .ok_or_else(|| ComputeDriverError::InvalidArgument("sandbox spec is required".into()))?;

    if spec
        .resource_requirements
        .as_ref()
        .is_some_and(|requirements| requirements.gpu.is_some())
    {
        return invalid("the Proxmox driver does not support GPUs yet");
    }

    check_sandbox_driver_config(config.allow_driver_config, sandbox)
        .map_err(|status| ComputeDriverError::InvalidArgument(status.message().to_string()))?;
    let template = spec.template.as_ref();
    let driver_config: SandboxDriverConfig = template
        .and_then(|template| template.driver_config.as_ref())
        .map(|value| serde_json::from_value(struct_to_json_value(value)))
        .transpose()
        .map_err(|error| ComputeDriverError::InvalidArgument(format!("driver_config: {error}")))?
        .unwrap_or_default();

    let guest = driver_config.guest.unwrap_or(config.default_guest);
    if !config.allowed_guests.contains(&guest) {
        return invalid(format!(
            "guest kind {guest:?} is not enabled on this gateway"
        ));
    }

    let image = template
        .map(|template| template.image.trim())
        .filter(|image| !image.is_empty())
        .unwrap_or(&config.default_image)
        .to_string();
    if !is_plausible_image_reference(&image) {
        return invalid(format!("invalid image reference {image:?}"));
    }

    let resources = resources::resolve(
        template.and_then(|template| template.resources.as_ref()),
        config.defaults,
        config.limits,
    )
    .map_err(|error| ComputeDriverError::InvalidArgument(error.to_string()))?;

    Ok(SandboxRequest {
        sandbox_id: sandbox.id.clone(),
        sandbox_name: sandbox.name.clone(),
        namespace: sandbox.namespace.clone(),
        workspace: sandbox.workspace.clone(),
        image,
        guest,
        resources,
    })
}

fn invalid<T>(message: impl Into<String>) -> Result<T, ComputeDriverError> {
    Err(ComputeDriverError::InvalidArgument(message.into()))
}

/// Cheap syntax screen; the registry is the real authority when pulling.
/// Rejects anything that could be mistaken for a flag or a second argument.
fn is_plausible_image_reference(image: &str) -> bool {
    image.len() <= 512
        && !image.starts_with('-')
        && image
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | ':' | '@'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use openshell_core::proto::compute::v1::{
        DriverResourceRequirements, DriverSandboxSpec, DriverSandboxTemplate,
        GpuResourceRequirements, ResourceRequirements,
    };

    fn sandbox(template: DriverSandboxTemplate) -> DriverSandbox {
        DriverSandbox {
            id: "sbx-1".into(),
            name: "demo".into(),
            workspace: "default".into(),
            spec: Some(DriverSandboxSpec {
                template: Some(template),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn driver_config(json: serde_json::Value) -> prost_types::Struct {
        openshell_core::proto_struct::json_object_to_struct(json.as_object().unwrap().clone())
            .unwrap()
    }

    #[test]
    fn defaults_fill_in_missing_fields() {
        let config = DriverConfig::default();
        let request = validate(&config, &sandbox(DriverSandboxTemplate::default())).unwrap();
        assert_eq!(request.image, config.default_image);
        assert_eq!(request.guest, GuestKind::Vm);
        assert_eq!(request.resources.cores, 2);
    }

    #[test]
    fn uses_requested_image_and_resources() {
        let template = DriverSandboxTemplate {
            image: "ghcr.io/example/agent:1.0".into(),
            resources: Some(DriverResourceRequirements {
                cpu_limit: "4".into(),
                memory_limit: "8Gi".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let request = validate(&DriverConfig::default(), &sandbox(template)).unwrap();
        assert_eq!(request.image, "ghcr.io/example/agent:1.0");
        assert_eq!(
            (request.resources.cores, request.resources.memory_mib),
            (4, 8192)
        );
    }

    #[test]
    fn guest_choice_needs_operator_opt_in() {
        let template = DriverSandboxTemplate {
            driver_config: Some(driver_config(serde_json::json!({"guest": "lxc"}))),
            ..Default::default()
        };
        let mut config = DriverConfig::default();
        assert!(validate(&config, &sandbox(template.clone())).is_err());

        config.allow_driver_config = true;
        assert_eq!(
            validate(&config, &sandbox(template.clone())).unwrap().guest,
            GuestKind::Lxc
        );

        config.allowed_guests = vec![GuestKind::Vm];
        let error = validate(&config, &sandbox(template))
            .unwrap_err()
            .to_string();
        assert!(error.contains("not enabled"), "{error}");
    }

    #[test]
    fn rejects_unknown_driver_config_keys() {
        let config = DriverConfig {
            allow_driver_config: true,
            ..DriverConfig::default()
        };
        let template = DriverSandboxTemplate {
            driver_config: Some(driver_config(serde_json::json!({"mounts": []}))),
            ..Default::default()
        };
        assert!(validate(&config, &sandbox(template)).is_err());
    }

    #[test]
    fn rejects_bad_requests() {
        let config = DriverConfig::default();

        let mut bad_id = sandbox(DriverSandboxTemplate::default());
        bad_id.id = "../etc".into();
        assert!(validate(&config, &bad_id).is_err());

        let mut no_spec = sandbox(DriverSandboxTemplate::default());
        no_spec.spec = None;
        assert!(validate(&config, &no_spec).is_err());

        let mut gpu = sandbox(DriverSandboxTemplate::default());
        gpu.spec.as_mut().unwrap().resource_requirements = Some(ResourceRequirements {
            gpu: Some(GpuResourceRequirements { count: Some(1) }),
        });
        assert!(
            validate(&config, &gpu)
                .unwrap_err()
                .to_string()
                .contains("GPU")
        );

        for image in ["--privileged", "img with space", "img;rm"] {
            let template = DriverSandboxTemplate {
                image: image.into(),
                ..Default::default()
            };
            assert!(validate(&config, &sandbox(template)).is_err(), "{image}");
        }
    }
}
