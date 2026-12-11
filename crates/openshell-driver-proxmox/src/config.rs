//! Driver configuration, loaded from a TOML file owned by the host operator.
//!
//! Every value here ends up in Proxmox CLI arguments or host paths, so each
//! one is validated before the driver starts.

use std::path::{Path, PathBuf};

use openshell_core::resource_admission::{DriverAdmissionConfig, ResourceAdmissionConfig};
use serde::Deserialize;

/// Default location of the driver configuration file.
pub const DEFAULT_CONFIG_PATH: &str = "/etc/openshell-proxmox/driver.toml";

/// Which kind of Proxmox guest backs a sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GuestKind {
    /// A QEMU/KVM virtual machine. Hardware isolation; the default.
    Vm,
    /// An unprivileged LXC container. Shares the host kernel.
    Lxc,
}

impl GuestKind {
    /// Proxmox's name for the guest type, as used in API paths.
    pub const fn pve_type(self) -> &'static str {
        match self {
            Self::Vm => "qemu",
            Self::Lxc => "lxc",
        }
    }
}

/// Inclusive range of VMIDs the driver may allocate and manage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VmidRange {
    pub start: u32,
    pub end: u32,
}

impl VmidRange {
    pub const fn contains(self, vmid: u32) -> bool {
        vmid >= self.start && vmid <= self.end
    }
}

/// Where and how the driver reads from the Proxmox HTTP API.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApiConfig {
    pub url: String,
    /// CA that signed the node's API certificate.
    pub ca_file: PathBuf,
    /// File holding `user@realm!tokenid=secret` for a read-only API token.
    pub token_file: PathBuf,
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            url: "https://127.0.0.1:8006".to_string(),
            ca_file: PathBuf::from("/etc/pve/pve-root-ca.pem"),
            token_file: PathBuf::from("/etc/openshell-proxmox/pve-token"),
        }
    }
}

/// Size of a sandbox when the request does not say otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GuestDefaults {
    pub cores: u32,
    pub memory_mib: u64,
    pub disk_gib: u32,
    /// Process limit of an LXC sandbox (a VM has a kernel of its own).
    pub lxc_pids_max: u32,
}

impl Default for GuestDefaults {
    fn default() -> Self {
        Self {
            cores: 2,
            memory_mib: 4096,
            disk_gib: 16,
            lxc_pids_max: 4096,
        }
    }
}

/// Upper bounds a sandbox request may not exceed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GuestLimits {
    pub max_cores: u32,
    pub max_memory_mib: u64,
    pub max_disk_gib: u32,
}

impl Default for GuestLimits {
    fn default() -> Self {
        Self {
            max_cores: 8,
            max_memory_mib: 16384,
            max_disk_gib: 64,
        }
    }
}

/// The whole driver configuration file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DriverConfig {
    /// Proxmox node the driver manages. Defaults to this host's name.
    pub node: Option<String>,
    /// Resource pool that holds every guest the driver owns.
    pub pool: String,
    pub vmid_range: VmidRange,
    /// Guest kind used when a sandbox does not ask for one.
    pub default_guest: GuestKind,
    /// Guest kinds sandboxes may use. Choosing a kind per sandbox also needs
    /// `allow_driver_config`, because LXC is a weaker boundary than a VM.
    pub allowed_guests: Vec<GuestKind>,
    /// Storage for guest root disks.
    pub rootfs_storage: String,
    /// Directory storage for OCI archives (`vztmpl` content).
    pub template_storage: String,
    pub default_image: String,
    /// Gateway gRPC endpoint that sandbox supervisors connect to.
    pub grpc_endpoint: String,
    /// Driver-owned state: per-sandbox files, image cache, kernels.
    pub state_dir: PathBuf,
    /// Unix user id of the gateway, the only peer allowed on the driver socket.
    pub gateway_uid: u32,
    /// CA that signed the gateway's TLS certificate, for supervisors.
    /// Required when `grpc_endpoint` is `https://`.
    pub gateway_ca_file: Option<PathBuf>,
    /// Unprivileged host user the per-sandbox supervisors run as.
    pub supervisor_user: String,
    /// Directory holding `openshell-sandbox`, `openshell-supervisor` and
    /// `openshell-proxmox-init` for the pinned OpenShell release.
    pub runtime_dir: PathBuf,
    /// Log level for sandboxes that do not request one.
    pub sandbox_log_level: String,
    /// Seconds a sandbox gets to stop before it is forced off.
    pub stop_timeout_secs: u64,
    /// Registry credentials for pulling sandbox images, in containers'
    /// `auth.json` format (passed to `skopeo --authfile`).
    pub registry_auth_file: Option<PathBuf>,
    /// Days an image no sandbox uses keeps its templates before the driver
    /// removes them (0: as soon as it is unused).
    pub unused_image_days: u32,
    pub api: ApiConfig,
    pub defaults: GuestDefaults,
    pub limits: GuestLimits,
    /// Must match `allow_driver_config` in the gateway's `[openshell.drivers.proxmox]`.
    pub allow_driver_config: bool,
    /// Must match `resource_admission` in the gateway's `[openshell.drivers.proxmox]`.
    pub resource_admission: ResourceAdmissionConfig,
}

impl Default for DriverConfig {
    fn default() -> Self {
        Self {
            node: None,
            pool: "openshell".to_string(),
            vmid_range: VmidRange {
                start: 9000,
                end: 9899,
            },
            default_guest: GuestKind::Vm,
            allowed_guests: vec![GuestKind::Vm, GuestKind::Lxc],
            rootfs_storage: "local-lvm".to_string(),
            template_storage: "local".to_string(),
            default_image: "nvcr.io/nvidia/base/ubuntu:24.04".to_string(),
            grpc_endpoint: "https://127.0.0.1:17670".to_string(),
            state_dir: PathBuf::from("/var/lib/openshell-proxmox"),
            gateway_uid: 0,
            gateway_ca_file: Some(PathBuf::from("/var/lib/openshell/tls/ca.crt")),
            supervisor_user: "openshell-supervisor".to_string(),
            runtime_dir: PathBuf::from("/var/lib/openshell-proxmox/runtime/current"),
            sandbox_log_level: "warn".to_string(),
            stop_timeout_secs: 30,
            registry_auth_file: None,
            unused_image_days: 7,
            api: ApiConfig::default(),
            defaults: GuestDefaults::default(),
            limits: GuestLimits::default(),
            allow_driver_config: false,
            resource_admission: ResourceAdmissionConfig::default(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid TOML in {path}: {source}")]
    Parse {
        path: PathBuf,
        source: Box<toml::de::Error>,
    },
    #[error("invalid configuration: {0}")]
    Invalid(String),
}

impl DriverConfig {
    /// Read, parse and validate a configuration file.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let config = Self::from_toml(&text).map_err(|error| match error {
            ConfigError::Parse { source, .. } => ConfigError::Parse {
                path: path.to_path_buf(),
                source,
            },
            other => other,
        })?;
        Ok(config)
    }

    /// Parse and validate configuration text.
    pub fn from_toml(text: &str) -> Result<Self, ConfigError> {
        let config: Self = toml::from_str(text).map_err(|source| ConfigError::Parse {
            path: PathBuf::new(),
            source: Box::new(source),
        })?;
        config.validate()?;
        Ok(config)
    }

    /// Check every value the driver later passes to Proxmox or the filesystem.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if let Some(node) = &self.node {
            check_pve_id("node", node)?;
        }
        check_pve_id("pool", &self.pool)?;
        check_pve_id("rootfs_storage", &self.rootfs_storage)?;
        check_pve_id("template_storage", &self.template_storage)?;

        // Proxmox reserves VMIDs below 100; the upper bound is its own limit.
        let range = self.vmid_range;
        if range.start < 100 || range.end > 999_999_999 || range.start > range.end {
            return invalid(format!(
                "vmid_range must satisfy 100 <= start <= end <= 999999999 (got {}..={})",
                range.start, range.end
            ));
        }
        if !self.allowed_guests.contains(&self.default_guest) {
            return invalid("allowed_guests must include default_guest");
        }
        if self.default_image.trim().is_empty() {
            return invalid("default_image must not be empty");
        }
        if !self.grpc_endpoint.starts_with("https://") && !self.grpc_endpoint.starts_with("http://")
        {
            return invalid("grpc_endpoint must be an http:// or https:// URL");
        }
        if self.grpc_endpoint.starts_with("https://") && self.gateway_ca_file.is_none() {
            return invalid("gateway_ca_file is required with an https:// grpc_endpoint");
        }
        if !self.runtime_dir.is_absolute() {
            return invalid("runtime_dir must be an absolute path");
        }
        if !matches!(
            self.sandbox_log_level.as_str(),
            "trace" | "debug" | "info" | "warn" | "error"
        ) {
            return invalid("sandbox_log_level must be trace, debug, info, warn or error");
        }
        if !(1..=600).contains(&self.stop_timeout_secs) {
            return invalid("stop_timeout_secs must be between 1 and 600");
        }
        if self
            .registry_auth_file
            .as_ref()
            .is_some_and(|path| !path.is_absolute())
        {
            return invalid("registry_auth_file must be an absolute path");
        }
        if self.supervisor_user.is_empty() {
            return invalid("supervisor_user must not be empty");
        }
        if !self.state_dir.is_absolute() {
            return invalid("state_dir must be an absolute path");
        }
        if !self.api.url.starts_with("https://") {
            return invalid("api.url must be an https:// URL");
        }

        let (defaults, limits) = (self.defaults, self.limits);
        if defaults.cores == 0 || defaults.memory_mib < 256 || defaults.disk_gib == 0 {
            return invalid("defaults need cores >= 1, memory_mib >= 256 and disk_gib >= 1");
        }
        if defaults.lxc_pids_max < 64 {
            return invalid("defaults.lxc_pids_max must be at least 64");
        }
        if defaults.cores > limits.max_cores
            || defaults.memory_mib > limits.max_memory_mib
            || defaults.disk_gib > limits.max_disk_gib
        {
            return invalid("defaults must not exceed limits");
        }

        self.admission()
            .validate()
            .map_err(|error| ConfigError::Invalid(format!("resource_admission: {error}")))
    }

    /// The admission policy the driver acknowledges to the gateway.
    pub fn admission(&self) -> DriverAdmissionConfig {
        DriverAdmissionConfig {
            allow_driver_config: self.allow_driver_config,
            resource_admission: self.resource_admission.clone(),
        }
    }
}

fn invalid(message: impl Into<String>) -> Result<(), ConfigError> {
    Err(ConfigError::Invalid(message.into()))
}

/// Proxmox identifiers (node, pool and storage names): a letter, then
/// letters, digits, `-`, `_` or `.`, at most 64 characters.
pub fn is_valid_pve_id(value: &str) -> bool {
    let mut chars = value.chars();
    let starts_with_letter = chars.next().is_some_and(|c| c.is_ascii_alphabetic());
    starts_with_letter
        && value.len() <= 64
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn check_pve_id(field: &str, value: &str) -> Result<(), ConfigError> {
    if is_valid_pve_id(value) {
        Ok(())
    } else {
        invalid(format!(
            "{field} {value:?} is not a valid Proxmox identifier"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_uses_safe_defaults() {
        let config = DriverConfig::from_toml("").unwrap();
        assert_eq!(config, DriverConfig::default());
        assert_eq!(config.default_guest, GuestKind::Vm);
        assert!(!config.allow_driver_config);
    }

    #[test]
    fn parses_a_full_file() {
        let config = DriverConfig::from_toml(
            r#"
            node = "pve"
            pool = "openshell-e2e"
            vmid_range = { start = 9900, end = 9999 }
            default_guest = "lxc"
            gateway_uid = 998

            [defaults]
            cores = 1
            memory_mib = 1024
            disk_gib = 8
            "#,
        )
        .unwrap();
        assert_eq!(config.node.as_deref(), Some("pve"));
        assert_eq!(config.pool, "openshell-e2e");
        assert!(config.vmid_range.contains(9900));
        assert!(!config.vmid_range.contains(9000));
        assert_eq!(config.default_guest, GuestKind::Lxc);
        assert_eq!(config.gateway_uid, 998);
        assert_eq!(config.defaults.memory_mib, 1024);
        assert_eq!(config.limits, GuestLimits::default());
    }

    #[test]
    fn rejects_unknown_keys() {
        let error = DriverConfig::from_toml("pol = \"typo\"").unwrap_err();
        assert!(matches!(error, ConfigError::Parse { .. }), "{error}");
    }

    #[test]
    fn rejects_invalid_values() {
        let cases = [
            ("pool = \"bad pool\"", "pool"),
            ("rootfs_storage = \"-x\"", "rootfs_storage"),
            ("node = \"pve;reboot\"", "node"),
            ("vmid_range = { start = 50, end = 60 }", "vmid_range"),
            ("vmid_range = { start = 9100, end = 9000 }", "vmid_range"),
            ("default_image = \" \"", "default_image"),
            ("allowed_guests = [\"lxc\"]", "allowed_guests"),
            ("grpc_endpoint = \"localhost:17670\"", "grpc_endpoint"),
            ("sandbox_log_level = \"loud\"", "sandbox_log_level"),
            ("stop_timeout_secs = 0", "stop_timeout_secs"),
            ("runtime_dir = \"rel\"", "runtime_dir"),
            ("state_dir = \"relative\"", "state_dir"),
            ("[defaults]\ncores = 0", "defaults"),
            ("[defaults]\ncores = 16", "limits"),
        ];
        for (text, expected) in cases {
            let error = DriverConfig::from_toml(text).unwrap_err().to_string();
            assert!(error.contains(expected), "{text:?} gave {error:?}");
        }
    }

    #[test]
    fn pve_ids() {
        for ok in ["pve", "local-lvm", "pool_1", "a.b"] {
            assert!(is_valid_pve_id(ok), "{ok}");
        }
        for bad in ["", "1abc", "a b", "a/b", "a;b", &"a".repeat(65)] {
            assert!(!is_valid_pve_id(bad), "{bad}");
        }
    }

    #[test]
    fn shipped_example_is_valid_and_matches_defaults() {
        let example = include_str!("../../../packaging/config/driver.toml.example");
        assert_eq!(
            DriverConfig::from_toml(example).unwrap(),
            DriverConfig::default()
        );
    }

    #[test]
    fn load_reports_the_path() {
        let error = DriverConfig::load(Path::new("/nonexistent/driver.toml")).unwrap_err();
        assert!(error.to_string().contains("/nonexistent/driver.toml"));
    }
}
