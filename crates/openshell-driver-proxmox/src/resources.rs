//! Sandbox sizing: OpenShell's Kubernetes-style quantities to Proxmox values.
//!
//! Only limits are honored; requests are ignored, as in the Podman driver.

use openshell_core::proto::compute::v1::DriverResourceRequirements;

use crate::config::{GuestDefaults, GuestLimits};

/// Resolved size of one guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestResources {
    /// Whole vCPUs given to the guest (`cores`).
    pub cores: u32,
    /// CPU cap in thousandths of a core (`cpulimit`), when it is not whole.
    pub cpu_limit_millis: Option<u32>,
    pub memory_mib: u64,
    pub disk_gib: u32,
}

impl GuestResources {
    /// `cpulimit` value for Proxmox, e.g. `1.5`.
    pub fn cpulimit(&self) -> Option<String> {
        self.cpu_limit_millis.map(|millis| {
            let text = format!("{}.{:03}", millis / 1000, millis % 1000);
            text.trim_end_matches('0').to_string()
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResourceError {
    #[error("invalid {field} quantity {value:?}")]
    Invalid { field: &'static str, value: String },
    #[error("{field} {requested} exceeds the limit of {limit}")]
    OverLimit {
        field: &'static str,
        requested: u64,
        limit: u64,
    },
}

/// Size a guest from the request, falling back to the configured defaults.
pub fn resolve(
    requested: Option<&DriverResourceRequirements>,
    defaults: GuestDefaults,
    limits: GuestLimits,
) -> Result<GuestResources, ResourceError> {
    let cpu_limit = requested.map_or("", |r| r.cpu_limit.as_str());
    let memory_limit = requested.map_or("", |r| r.memory_limit.as_str());

    let (cores, cpu_limit_millis) = if cpu_limit.is_empty() {
        (defaults.cores, None)
    } else {
        let millis = parse_cpu_millis(cpu_limit).ok_or_else(|| ResourceError::Invalid {
            field: "cpu_limit",
            value: cpu_limit.to_string(),
        })?;
        let cores = millis.div_ceil(1000);
        (cores, (millis % 1000 != 0).then_some(millis))
    };
    check_limit(
        "cpu_limit cores",
        u64::from(cores),
        u64::from(limits.max_cores),
    )?;

    let memory_mib = if memory_limit.is_empty() {
        defaults.memory_mib
    } else {
        let bytes = parse_memory_bytes(memory_limit).ok_or_else(|| ResourceError::Invalid {
            field: "memory_limit",
            value: memory_limit.to_string(),
        })?;
        bytes.div_ceil(1024 * 1024)
    };
    check_limit("memory_limit MiB", memory_mib, limits.max_memory_mib)?;

    Ok(GuestResources {
        cores,
        cpu_limit_millis,
        memory_mib,
        disk_gib: defaults.disk_gib,
    })
}

fn check_limit(field: &'static str, requested: u64, limit: u64) -> Result<(), ResourceError> {
    if requested == 0 {
        return Err(ResourceError::Invalid {
            field,
            value: "0".to_string(),
        });
    }
    if requested > limit {
        return Err(ResourceError::OverLimit {
            field,
            requested,
            limit,
        });
    }
    Ok(())
}

/// `"2"`, `"1.5"` or `"500m"` to thousandths of a core.
fn parse_cpu_millis(value: &str) -> Option<u32> {
    if let Some(millis) = value.strip_suffix('m') {
        return millis.parse().ok();
    }
    let millis = parse_decimal(value, 3)?;
    u32::try_from(millis).ok()
}

/// `"4Gi"`, `"512Mi"`, `"1G"` or plain bytes to bytes.
fn parse_memory_bytes(value: &str) -> Option<u64> {
    const UNITS: [(&str, u64); 8] = [
        ("Ki", 1 << 10),
        ("Mi", 1 << 20),
        ("Gi", 1 << 30),
        ("Ti", 1 << 40),
        ("k", 1_000),
        ("M", 1_000_000),
        ("G", 1_000_000_000),
        ("T", 1_000_000_000_000),
    ];
    let (number, multiplier) = UNITS
        .iter()
        .find_map(|(suffix, multiplier)| Some((value.strip_suffix(suffix)?, *multiplier)))
        .unwrap_or((value, 1));
    // Up to three decimal places, e.g. "1.5Gi".
    let thousandths = parse_decimal(number, 3)?;
    thousandths
        .checked_mul(multiplier)
        .map(|bytes| bytes / 1000)
}

/// Parse a non-negative decimal into an integer scaled by `10^places`.
fn parse_decimal(value: &str, places: u32) -> Option<u64> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    let digits_only = |s: &str| s.chars().all(|c| c.is_ascii_digit());
    if whole.is_empty() || !digits_only(whole) || !digits_only(fraction) {
        return None;
    }
    if fraction.len() > places as usize {
        return None;
    }
    let scale = 10_u64.pow(places);
    let fraction_scaled = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<u64>().ok()? * 10_u64.pow(places - u32::try_from(fraction.len()).ok()?)
    };
    whole
        .parse::<u64>()
        .ok()?
        .checked_mul(scale)?
        .checked_add(fraction_scaled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(cpu: &str, memory: &str) -> DriverResourceRequirements {
        DriverResourceRequirements {
            cpu_limit: cpu.to_string(),
            memory_limit: memory.to_string(),
            ..Default::default()
        }
    }

    fn size(cpu: &str, memory: &str) -> Result<GuestResources, ResourceError> {
        resolve(
            Some(&request(cpu, memory)),
            GuestDefaults::default(),
            GuestLimits::default(),
        )
    }

    #[test]
    fn defaults_apply_when_nothing_is_requested() {
        let resources = resolve(None, GuestDefaults::default(), GuestLimits::default()).unwrap();
        assert_eq!(resources.cores, 2);
        assert_eq!(resources.cpulimit(), None);
        assert_eq!(resources.memory_mib, 4096);
        assert_eq!(resources.disk_gib, 16);
    }

    #[test]
    fn cpu_quantities() {
        let whole = size("4", "").unwrap();
        assert_eq!((whole.cores, whole.cpulimit()), (4, None));

        let half = size("500m", "").unwrap();
        assert_eq!((half.cores, half.cpulimit().as_deref()), (1, Some("0.5")));

        let fractional = size("1.25", "").unwrap();
        assert_eq!(
            (fractional.cores, fractional.cpulimit().as_deref()),
            (2, Some("1.25"))
        );
    }

    #[test]
    fn memory_quantities() {
        assert_eq!(size("", "512Mi").unwrap().memory_mib, 512);
        assert_eq!(size("", "1.5Gi").unwrap().memory_mib, 1536);
        assert_eq!(size("", "1G").unwrap().memory_mib, 954); // rounded up
        assert_eq!(size("", "1048576").unwrap().memory_mib, 1);
    }

    #[test]
    fn rejects_bad_and_oversized_requests() {
        for (cpu, memory) in [("abc", ""), ("-1", ""), ("1.2345", ""), ("", "1Xi")] {
            assert!(
                matches!(size(cpu, memory), Err(ResourceError::Invalid { .. })),
                "{cpu:?} {memory:?}"
            );
        }
        assert!(matches!(size("0", ""), Err(ResourceError::Invalid { .. })));
        assert!(matches!(
            size("64", ""),
            Err(ResourceError::OverLimit { .. })
        ));
        assert!(matches!(
            size("", "1Ti"),
            Err(ResourceError::OverLimit { .. })
        ));
    }
}
