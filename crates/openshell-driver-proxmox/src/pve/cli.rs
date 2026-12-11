//! Argument vectors for `pct` and `qm`, the root-only half of [`super::Pve`].
//!
//! Builders here are pure so every command the driver can run is pinned by
//! a test. [`super::node::NodePve`] runs them.

use std::time::Duration;

use crate::argv;
use crate::config::GuestKind;

use super::{BindMount, GuestSettings};

/// `pct` for containers, `qm` for VMs.
pub const fn tool(kind: GuestKind) -> &'static str {
    match kind {
        GuestKind::Lxc => "pct",
        GuestKind::Vm => "qm",
    }
}

/// The guest's root disk key.
pub const fn root_disk(kind: GuestKind) -> &'static str {
    match kind {
        GuestKind::Lxc => "rootfs",
        GuestKind::Vm => "virtio0",
    }
}

/// Proxmox options for `settings`, as (key, value) pairs.
pub fn settings_options(kind: GuestKind, settings: &GuestSettings) -> Vec<(String, String)> {
    let resources = settings.resources;
    let mut options = vec![
        ("cores".to_string(), resources.cores.to_string()),
        ("memory".to_string(), resources.memory_mib.to_string()),
        ("onboot".to_string(), "0".to_string()),
        ("tags".to_string(), settings.tags.join(";")),
    ];
    if let Some(limit) = resources.cpulimit() {
        options.push(("cpulimit".to_string(), limit));
    }
    match kind {
        GuestKind::Lxc => {
            options.push(("swap".to_string(), "0".to_string()));
            for (index, mount) in settings.mounts.iter().enumerate() {
                options.push((format!("mp{index}"), mount_option(mount)));
            }
        }
        GuestKind::Vm => {
            options.push(("balloon".to_string(), "0".to_string()));
            // QEMU's default CPU model lacks SSE4.2 and AVX, which common agent
            // runtimes (Bun, recent Node builds) require. Sandboxes are not
            // live-migrated, so the host model costs nothing.
            options.push(("cpu".to_string(), "host".to_string()));
            if let Some(args) = &settings.qemu_args {
                options.push(("args".to_string(), args.clone()));
            }
        }
    }
    options
}

/// `mpN` value: `<host>,mp=<guest>[,ro=1]`.
pub fn mount_option(mount: &BindMount) -> String {
    let mut value = format!("{},mp={}", mount.host.display(), mount.guest);
    if mount.read_only {
        value.push_str(",ro=1");
    }
    value
}

pub fn clone_args(
    kind: GuestKind,
    template: u32,
    vmid: u32,
    name: &str,
    description: &str,
    pool: &str,
    full: bool,
) -> Vec<String> {
    let name_flag = match kind {
        GuestKind::Lxc => "--hostname",
        GuestKind::Vm => "--name",
    };
    let mut args = argv![
        "clone",
        template,
        vmid,
        name_flag,
        name,
        "--description",
        description,
        "--pool",
        pool
    ];
    if full {
        args.extend(argv!["--full", 1]);
    }
    args
}

pub fn set_args(vmid: u32, options: &[(String, String)]) -> Vec<String> {
    let mut args = argv!["set", vmid];
    for (key, value) in options {
        args.push(format!("--{key}"));
        args.push(value.clone());
    }
    args
}

pub fn resize_args(kind: GuestKind, vmid: u32, gib: u32) -> Vec<String> {
    argv!["resize", vmid, root_disk(kind), format!("{gib}G")]
}

pub fn start_args(vmid: u32) -> Vec<String> {
    argv!["start", vmid]
}

pub fn shutdown_args(vmid: u32, timeout: Duration) -> Vec<String> {
    argv![
        "shutdown",
        vmid,
        "--timeout",
        timeout.as_secs().max(1),
        "--forceStop",
        1
    ]
}

pub fn stop_args(vmid: u32) -> Vec<String> {
    argv!["stop", vmid]
}

/// `pct shutdown` fails on a stopped container (`qm shutdown` succeeds).
pub fn not_running(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        let line = line.trim();
        (line.starts_with("CT ") || line.starts_with("VM ")) && line.ends_with(" not running")
    })
}

pub fn destroy_args(vmid: u32) -> Vec<String> {
    argv![
        "destroy",
        vmid,
        "--purge",
        1,
        "--destroy-unreferenced-disks",
        1
    ]
}

/// Size in GiB from a disk spec like `local-lvm:vm-9000-disk-0,size=8G`.
pub fn disk_size_gib(spec: &str) -> Option<u32> {
    let size = spec
        .split(',')
        .find_map(|part| part.strip_prefix("size="))?;
    let split = size
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(size.len());
    let (number, unit) = size.split_at(split);
    let number: u64 = number.parse().ok()?;
    let gib = match unit {
        "T" => number.checked_mul(1024)?,
        "G" => number,
        "M" => number.div_ceil(1024),
        "K" => number.div_ceil(1024 * 1024),
        _ => return None,
    };
    u32::try_from(gib).ok()
}

/// Whether a failed linked clone should be retried as a full clone.
pub fn linked_clone_unsupported(stderr: &str) -> bool {
    let stderr = stderr.to_ascii_lowercase();
    stderr.contains("linked clone") && (stderr.contains("not support") || stderr.contains("unable"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resources::GuestResources;
    use std::path::PathBuf;

    #[test]
    fn recognizes_stopped_guests() {
        assert!(not_running("CT 9000 not running\n"));
        assert!(not_running("VM 9001 not running"));
        assert!(!not_running("VM 9001 is running - destroy failed"));
        assert!(!not_running("unable to shut down: not running out of time"));
    }

    fn settings(cpu_limit_millis: Option<u32>) -> GuestSettings {
        GuestSettings {
            resources: GuestResources {
                cores: 2,
                cpu_limit_millis,
                memory_mib: 4096,
                disk_gib: 16,
            },
            tags: vec!["openshell".into()],
            mounts: vec![
                BindMount {
                    host: PathBuf::from("/var/lib/openshell-proxmox/runtime/0.1.12"),
                    guest: "/opt/openshell/bin".into(),
                    read_only: true,
                },
                BindMount {
                    host: PathBuf::from("/var/lib/openshell-proxmox/sandboxes/s/channel"),
                    guest: "/.openshell/channel".into(),
                    read_only: false,
                },
            ],
            qemu_args: Some("-kernel /k".into()),
            pids_max: Some(4096),
        }
    }

    fn options(kind: GuestKind, settings: &GuestSettings) -> Vec<String> {
        settings_options(kind, settings)
            .into_iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect()
    }

    #[test]
    fn lxc_options() {
        assert_eq!(
            options(GuestKind::Lxc, &settings(Some(1500))),
            [
                "cores=2",
                "memory=4096",
                "onboot=0",
                "tags=openshell",
                "cpulimit=1.5",
                "swap=0",
                "mp0=/var/lib/openshell-proxmox/runtime/0.1.12,mp=/opt/openshell/bin,ro=1",
                "mp1=/var/lib/openshell-proxmox/sandboxes/s/channel,mp=/.openshell/channel",
            ]
        );
    }

    #[test]
    fn vm_options_ignore_mounts_and_set_args() {
        assert_eq!(
            options(GuestKind::Vm, &settings(None)),
            [
                "cores=2",
                "memory=4096",
                "onboot=0",
                "tags=openshell",
                "balloon=0",
                "cpu=host",
                "args=-kernel /k"
            ]
        );
    }

    #[test]
    fn command_lines() {
        assert_eq!(
            clone_args(
                GuestKind::Lxc,
                9100,
                9000,
                "os-a",
                "desc",
                "openshell",
                false
            )
            .join(" "),
            "clone 9100 9000 --hostname os-a --description desc --pool openshell"
        );
        assert_eq!(
            clone_args(GuestKind::Vm, 9100, 9000, "os-a", "d", "p", true).join(" "),
            "clone 9100 9000 --name os-a --description d --pool p --full 1"
        );
        assert_eq!(
            set_args(9000, &[("cores".into(), "2".into())]).join(" "),
            "set 9000 --cores 2"
        );
        assert_eq!(
            resize_args(GuestKind::Vm, 9000, 16).join(" "),
            "resize 9000 virtio0 16G"
        );
        assert_eq!(
            shutdown_args(9000, Duration::from_secs(30)).join(" "),
            "shutdown 9000 --timeout 30 --forceStop 1"
        );
        assert_eq!(
            destroy_args(9000).join(" "),
            "destroy 9000 --purge 1 --destroy-unreferenced-disks 1"
        );
        assert_eq!(tool(GuestKind::Lxc), "pct");
        assert_eq!(tool(GuestKind::Vm), "qm");
    }

    #[test]
    fn disk_sizes() {
        assert_eq!(disk_size_gib("local-lvm:vm-9000-disk-0,size=8G"), Some(8));
        assert_eq!(disk_size_gib("local-lvm:base-1,size=2048M"), Some(2));
        assert_eq!(disk_size_gib("x,size=1T"), Some(1024));
        assert_eq!(disk_size_gib("x,size=1500M"), Some(2));
        assert_eq!(disk_size_gib("x,cache=none"), None);
        assert_eq!(disk_size_gib("x,size=3Q"), None);
    }

    #[test]
    fn detects_missing_linked_clone_support() {
        assert!(linked_clone_unsupported(
            "Linked clone feature is not supported for drive 'rootfs'"
        ));
        assert!(!linked_clone_unsupported("VM 9000 already exists"));
    }
}
