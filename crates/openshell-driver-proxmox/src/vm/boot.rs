//! Kernel and initramfs for VM sandboxes, cached in driver state.
//!
//! The kernel is a copy of the host's running kernel, so removing an old
//! kernel package never breaks a stopped sandbox. The initramfs is keyed by
//! the init and runtime it contains, so upgrading either builds a new one.

use std::path::{Path, PathBuf};

use super::{BootFiles, GUEST_MODULES, build_initramfs};

/// Provides the files a VM sandbox boots.
pub trait Boot: Send + Sync + 'static {
    fn files(&self) -> std::io::Result<BootFiles>;
}

pub struct HostBoot {
    state_dir: PathBuf,
    runtime_dir: PathBuf,
}

impl HostBoot {
    pub fn new(state_dir: &Path, runtime_dir: &Path) -> Self {
        Self {
            state_dir: state_dir.to_path_buf(),
            runtime_dir: runtime_dir.to_path_buf(),
        }
    }
}

impl Boot for HostBoot {
    fn files(&self) -> std::io::Result<BootFiles> {
        let release = std::fs::read_to_string("/proc/sys/kernel/osrelease")?;
        let release = release.trim();
        if release.is_empty() || release.contains('/') || release.starts_with('.') {
            return Err(std::io::Error::other(format!(
                "odd kernel release {release:?}"
            )));
        }
        let dir = self.state_dir.join("kernels").join(release);
        std::fs::create_dir_all(&dir)?;

        let kernel = dir.join("vmlinuz");
        if !kernel.exists() {
            copy_atomic(Path::new(&format!("/boot/vmlinuz-{release}")), &kernel)?;
        }

        let init = std::fs::read(self.runtime_dir.join("openshell-proxmox-init"))?;
        let runtime = std::fs::read(self.runtime_dir.join("openshell-sandbox"))?;
        let mut fingerprint = init.clone();
        fingerprint.extend_from_slice(&runtime);
        let digest = openshell_crypto::sha256(&fingerprint).map_err(std::io::Error::other)?;
        let id = crate::image::oci::to_hex(&digest[..6]);
        let initrd = dir.join(format!("initrd-{id}.img"));
        if !initrd.exists() {
            let modules = GUEST_MODULES
                .iter()
                .map(|relative| {
                    let path = Path::new("/lib/modules").join(release).join(relative);
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    std::fs::read(&path).map(|contents| (name, contents))
                })
                .collect::<std::io::Result<Vec<_>>>()?;
            let image = build_initramfs(&init, &runtime, &modules)?;
            write_atomic(&initrd, &image)?;
        }
        Ok(BootFiles { kernel, initrd })
    }
}

fn copy_atomic(source: &Path, target: &Path) -> std::io::Result<()> {
    let partial = target.with_extension("partial");
    std::fs::copy(source, &partial)?;
    std::fs::rename(partial, target)
}

fn write_atomic(target: &Path, contents: &[u8]) -> std::io::Result<()> {
    let partial = target.with_extension("partial");
    std::fs::write(&partial, contents)?;
    std::fs::rename(partial, target)
}

/// Fixed boot files for tests.
pub struct FakeBoot;

impl Boot for FakeBoot {
    fn files(&self) -> std::io::Result<BootFiles> {
        Ok(BootFiles {
            kernel: PathBuf::from("/boot/test-vmlinuz"),
            initrd: PathBuf::from("/boot/test-initrd.img"),
        })
    }
}
