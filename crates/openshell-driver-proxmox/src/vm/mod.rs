//! VM sandboxes: the host kernel, a driver-built initramfs, and the exact
//! QEMU arguments that connect them.

pub mod boot;
pub mod cpio;

use std::path::{Path, PathBuf};

use openshell_proxmox_init::paths::{MODULE_DIR, MODULE_ORDER_FILE};

/// Kernel modules the guest needs, in load order.
pub const GUEST_MODULES: [&str; 4] = [
    "kernel/net/vmw_vsock/vsock.ko",
    "kernel/net/vmw_vsock/vmw_vsock_virtio_transport_common.ko",
    "kernel/net/vmw_vsock/vmw_vsock_virtio_transport.ko",
    "kernel/drivers/firmware/qemu_fw_cfg.ko",
];

/// Guest kernel command line. Landlock is enabled here, independent of the
/// host's boot parameters. Arguments after `--` go to the init.
pub const KERNEL_CMDLINE: &str =
    "console=ttyS0 lsm=landlock,lockdown,yama,integrity,apparmor panic=-1 quiet -- vm";

/// Base of guest vsock CIDs: CID = base + VMID (CIDs 0-2 are reserved).
const CID_BASE: u32 = 10_000;
/// Base of the per-guest vsock port the supervisor listens on.
const PORT_BASE: u32 = 5_500;

/// The guest's vsock CID and the supervisor's port for a VMID.
pub fn vsock_addresses(vmid: u32) -> Option<(u32, u32)> {
    let cid = CID_BASE.checked_add(vmid)?;
    Some((cid, PORT_BASE.checked_add(cid)?))
}

/// Kernel and initramfs a VM boots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootFiles {
    pub kernel: PathBuf,
    pub initrd: PathBuf,
}

/// The exact `args` for a VM sandbox. The fence check later requires the
/// guest config to still hold exactly this.
pub fn qemu_args(
    boot: &BootFiles,
    guest_cid: u32,
    fw_cfg: &[(String, PathBuf)],
    console: &Path,
) -> String {
    let mut args = vec![
        format!("-kernel {}", boot.kernel.display()),
        format!("-initrd {}", boot.initrd.display()),
        format!("-append '{KERNEL_CMDLINE}'"),
        format!("-device vhost-vsock-pci,guest-cid={guest_cid}"),
    ];
    for (name, file) in fw_cfg {
        args.push(format!("-fw_cfg name={name},file={}", file.display()));
    }
    args.push(format!("-serial file:{}", console.display()));
    args.join(" ")
}

/// Build the initramfs: our init, the sandbox runtime and the modules.
pub fn build_initramfs(
    init: &[u8],
    sandbox_runtime: &[u8],
    modules: &[(String, Vec<u8>)],
) -> std::io::Result<Vec<u8>> {
    let mut archive = cpio::Cpio::new();
    for dir in [
        "dev",
        "proc",
        "sys",
        "newroot",
        "lib",
        "lib/openshell",
        "opt",
        "opt/openshell",
    ] {
        archive.directory(dir, 0o755)?;
    }
    archive.directory(MODULE_DIR.trim_start_matches('/'), 0o755)?;
    archive.directory("opt/openshell/bin", 0o755)?;
    archive.file("init", 0o755, init)?;
    archive.file(
        "opt/openshell/bin/openshell-sandbox",
        0o755,
        sandbox_runtime,
    )?;
    let mut order = String::new();
    for (name, contents) in modules {
        archive.file(
            &format!("{}/{name}", MODULE_DIR.trim_start_matches('/')),
            0o644,
            contents,
        )?;
        order.push_str(name);
        order.push('\n');
    }
    archive.file(
        MODULE_ORDER_FILE.trim_start_matches('/'),
        0o644,
        order.as_bytes(),
    )?;
    archive.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vsock_addresses_are_unique_per_vmid() {
        assert_eq!(vsock_addresses(9000), Some((19_000, 24_500)));
        assert_eq!(vsock_addresses(9001), Some((19_001, 24_501)));
        assert_eq!(vsock_addresses(u32::MAX), None);
    }

    #[test]
    fn qemu_args_are_exact() {
        let boot = BootFiles {
            kernel: "/k/vmlinuz".into(),
            initrd: "/k/initrd.img".into(),
        };
        let fw_cfg = vec![(
            "opt/openshell/channel/init.json".to_string(),
            PathBuf::from("/s/init.json"),
        )];
        assert_eq!(
            qemu_args(&boot, 19_000, &fw_cfg, Path::new("/s/console.log")),
            "-kernel /k/vmlinuz -initrd /k/initrd.img \
             -append 'console=ttyS0 lsm=landlock,lockdown,yama,integrity,apparmor panic=-1 quiet -- vm' \
             -device vhost-vsock-pci,guest-cid=19000 \
             -fw_cfg name=opt/openshell/channel/init.json,file=/s/init.json \
             -serial file:/s/console.log"
        );
    }

    #[test]
    fn initramfs_holds_init_runtime_and_modules() {
        let image =
            build_initramfs(b"init", b"runtime", &[("vsock.ko".into(), b"ko".to_vec())]).unwrap();
        let text = String::from_utf8_lossy(&image);
        for path in [
            "init\0",
            "opt/openshell/bin/openshell-sandbox\0",
            "lib/openshell/modules/vsock.ko\0",
            "lib/openshell/modules/order\0",
        ] {
            assert!(text.contains(path), "{path}");
        }
    }
}
