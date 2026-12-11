//! A guest's configuration as Proxmox reports it, and the network-fence
//! check built on it.

use std::collections::BTreeMap;

use serde_json::Value;

/// `GET /nodes/{node}/{type}/{vmid}/config`, normalized to strings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GuestConfig {
    pub entries: BTreeMap<String, String>,
    /// Raw `lxc.*` keys (LXC only), in file order.
    pub raw_lxc: Vec<(String, String)>,
}

impl GuestConfig {
    pub fn from_api(object: &serde_json::Map<String, Value>) -> Self {
        let mut config = Self::default();
        for (key, value) in object {
            match (key.as_str(), value) {
                ("lxc", Value::Array(pairs)) => {
                    config.raw_lxc = pairs
                        .iter()
                        .filter_map(|pair| {
                            let pair = pair.as_array()?;
                            Some((pair.first()?.as_str()?.into(), scalar(pair.get(1)?)?))
                        })
                        .collect();
                }
                (_, value) => {
                    if let Some(text) = scalar(value) {
                        config.entries.insert(key.clone(), text);
                    }
                }
            }
        }
        config
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries.get(key).map(String::as_str)
    }

    pub fn description(&self) -> Option<&str> {
        self.get("description").filter(|text| !text.is_empty())
    }
}

fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(u8::from(*flag).to_string()),
        _ => None,
    }
}

/// Why a guest fails the network fence.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FenceViolation {
    #[error("network device {0} is configured")]
    NetworkDevice(String),
    #[error("raw LXC network setting {0} is configured")]
    RawLxcNetwork(String),
    #[error("QEMU arguments differ from what the driver set")]
    UnexpectedArgs,
}

/// Check that a guest has no way onto a network except its supervisor.
///
/// `expected_args` is the exact QEMU `args` the driver set (VMs), or `None`
/// for LXC, where any `args` would be ignored anyway.
pub fn check_fence(
    config: &GuestConfig,
    expected_args: Option<&str>,
) -> Result<(), FenceViolation> {
    if let Some(key) = config.entries.keys().find(|key| is_network_key(key)) {
        return Err(FenceViolation::NetworkDevice(key.clone()));
    }
    if let Some((key, _)) = config
        .raw_lxc
        .iter()
        .find(|(key, _)| key.starts_with("lxc.net"))
    {
        return Err(FenceViolation::RawLxcNetwork(key.clone()));
    }
    if let Some(expected) = expected_args
        && config.get("args") != Some(expected)
    {
        return Err(FenceViolation::UnexpectedArgs);
    }
    Ok(())
}

/// `net0`, `net1`, ... (both guest kinds).
fn is_network_key(key: &str) -> bool {
    key.strip_prefix("net")
        .is_some_and(|index| !index.is_empty() && index.chars().all(|c| c.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(json: Value) -> GuestConfig {
        GuestConfig::from_api(json.as_object().unwrap())
    }

    #[test]
    fn normalizes_api_values() {
        let config = config(serde_json::json!({
            "cores": 2, "memory": "4096", "unprivileged": 1, "description": "hi",
            "lxc": [["lxc.environment.runtime", "PATH=/bin"], ["lxc.signal.halt", "SIGTERM"]]
        }));
        assert_eq!(config.get("cores"), Some("2"));
        assert_eq!(config.get("memory"), Some("4096"));
        assert_eq!(config.description(), Some("hi"));
        assert_eq!(config.raw_lxc.len(), 2);
        assert_eq!(config.raw_lxc[1].0, "lxc.signal.halt");
    }

    #[test]
    fn a_guest_without_devices_passes() {
        let lxc =
            config(serde_json::json!({"rootfs": "local-lvm:vm-9000-disk-0", "mp0": "/x,mp=/y"}));
        assert_eq!(check_fence(&lxc, None), Ok(()));

        let vm =
            config(serde_json::json!({"virtio0": "local-lvm:vm-9001-disk-0", "args": "-kernel k"}));
        assert_eq!(check_fence(&vm, Some("-kernel k")), Ok(()));
    }

    #[test]
    fn network_devices_fail_closed() {
        let nic = config(serde_json::json!({"net0": "virtio=AA:BB:CC:DD:EE:FF,bridge=vmbr0"}));
        assert_eq!(
            check_fence(&nic, None),
            Err(FenceViolation::NetworkDevice("net0".into()))
        );

        let raw = config(serde_json::json!({"lxc": [["lxc.net.0.type", "veth"]]}));
        assert!(matches!(
            check_fence(&raw, None),
            Err(FenceViolation::RawLxcNetwork(_))
        ));

        let changed = config(serde_json::json!({"args": "-kernel k -netdev user,id=n"}));
        assert_eq!(
            check_fence(&changed, Some("-kernel k")),
            Err(FenceViolation::UnexpectedArgs)
        );
        let missing = config(serde_json::json!({}));
        assert_eq!(
            check_fence(&missing, Some("-kernel k")),
            Err(FenceViolation::UnexpectedArgs)
        );
    }

    #[test]
    fn only_numbered_net_keys_are_devices() {
        assert!(is_network_key("net0"));
        assert!(is_network_key("net12"));
        assert!(!is_network_key("net"));
        assert!(!is_network_key("nameserver"));
        assert!(!is_network_key("netx"));
    }
}
