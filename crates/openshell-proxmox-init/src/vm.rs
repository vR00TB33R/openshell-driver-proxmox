//! VM-only boot stage: from the initramfs into the sandbox's root disk.
//!
//! The kernel is the Proxmox host's own, so the vsock and fw_cfg
//! drivers arrive as modules in the initramfs.

use std::fs::File;
use std::os::unix::fs::{PermissionsExt, chown};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use nix::kmod::{ModuleInitFlags, finit_module};
use nix::mount::{MsFlags, mount};

use crate::paths::{
    CHANNEL_DIR, FW_CFG_PREFIX, FW_CFG_SYSFS, MODULE_DIR, MODULE_ORDER_FILE, RUNTIME_DIR,
    SANDBOX_DIR, VM_ROOT_DEVICE,
};
use crate::plan::InitPlan;
use crate::setup::{Context, InitError, mount_tmpfs};

const NEW_ROOT: &str = "/newroot";
/// Size of the root disk in 512-byte sectors, whatever its block size.
const VM_ROOT_SECTORS: &str = "/sys/class/block/vda/size";

/// Mount the root disk, fill the channel directory and switch into it.
pub fn enter_root() -> Result<(), InitError> {
    mount_fs("proc", "/proc", "proc", "")?;
    mount_fs("sysfs", "/sys", "sysfs", "")?;
    mount_fs("devtmpfs", "/dev", "devtmpfs", "mode=0755")?;
    load_modules()?;

    wait_for(Path::new(VM_ROOT_DEVICE), Duration::from_secs(10))?;
    std::fs::create_dir_all(NEW_ROOT).context("create /newroot")?;
    mount(
        Some(VM_ROOT_DEVICE),
        NEW_ROOT,
        Some("ext4"),
        MsFlags::empty(),
        None::<&str>,
    )
    .context("mount root disk")?;
    // A smaller root filesystem still boots, as before this step existed.
    if let Err(error) = grow_root_fs() {
        eprintln!("openshell-proxmox-init: could not grow root filesystem: {error}");
    }

    let channel = format!("{NEW_ROOT}{CHANNEL_DIR}");
    mount_tmpfs(
        &channel,
        "mode=0755",
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
    )?;
    copy_fw_cfg_tree(
        &Path::new(FW_CFG_SYSFS).join(FW_CFG_PREFIX),
        Path::new(&channel),
    )?;

    // The runtime binaries come from the initramfs, read-only.
    let runtime = format!("{NEW_ROOT}{RUNTIME_DIR}");
    std::fs::create_dir_all(&runtime).context("create runtime directory")?;
    mount(
        Some(RUNTIME_DIR),
        runtime.as_str(),
        None::<&str>,
        MsFlags::MS_BIND,
        None::<&str>,
    )
    .context("bind runtime")?;
    mount(
        None::<&str>,
        runtime.as_str(),
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY,
        None::<&str>,
    )
    .context("make runtime read-only")?;

    for dir in ["/dev", "/proc", "/sys"] {
        let target = format!("{NEW_ROOT}{dir}");
        std::fs::create_dir_all(&target).context(format!("create {target}"))?;
        mount(
            Some(dir),
            target.as_str(),
            None::<&str>,
            MsFlags::MS_MOVE,
            None::<&str>,
        )
        .context(format!("move {dir}"))?;
    }
    std::env::set_current_dir(NEW_ROOT).context("enter new root")?;
    mount(Some("."), "/", None::<&str>, MsFlags::MS_MOVE, None::<&str>).context("move root")?;
    nix::unistd::chroot(".").context("chroot")?;
    std::env::set_current_dir("/").context("chdir /")?;

    std::fs::create_dir_all("/dev/pts").context("create /dev/pts")?;
    mount_fs(
        "devpts",
        "/dev/pts",
        "devpts",
        "newinstance,ptmxmode=0666,mode=0620",
    )?;
    mount_tmpfs(
        "/dev/shm",
        "mode=1777",
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
    )?;
    Ok(())
}

/// Grow the root filesystem to fill its disk.
///
/// The driver grows the disk (`qm resize`) but the template's filesystem
/// keeps the size it was built with. ext4 grows while mounted and ignores a
/// request for its current size, so this costs nothing on later boots.
fn grow_root_fs() -> Result<(), InitError> {
    let sectors = std::fs::read_to_string(VM_ROOT_SECTORS).context("read root disk size")?;
    let sectors: u64 = sectors.trim().parse().context("parse root disk size")?;
    let block_size = nix::sys::statvfs::statvfs(NEW_ROOT)
        .context("statvfs root filesystem")?
        .block_size();
    let blocks = filesystem_blocks(sectors, block_size)
        .ok_or_else(|| InitError(format!("unexpected block size {block_size}")))?;
    let root = File::open(NEW_ROOT).context("open root filesystem")?;
    ext4::resize(&root, blocks).context("resize root filesystem")
}

/// Whole filesystem blocks that fit on a disk of `sectors` 512-byte sectors.
fn filesystem_blocks(sectors: u64, block_size: u64) -> Option<u64> {
    if block_size < 512 || !block_size.is_power_of_two() {
        return None;
    }
    Some(sectors / (block_size / 512))
}

/// The one ioctl the init needs; there is no safe interface for it.
#[allow(unsafe_code)]
mod ext4 {
    use std::fs::File;
    use std::os::fd::AsRawFd;

    // EXT4_IOC_RESIZE_FS = _IOW('f', 16, __u64): the new block count.
    nix::ioctl_write_ptr!(resize_fs, b'f', 16, u64);

    pub fn resize(root: &File, blocks: u64) -> nix::Result<()> {
        // SAFETY: the kernel reads one u64 through the pointer, which points
        // at a local that outlives the call; `root` is an open descriptor.
        unsafe { resize_fs(root.as_raw_fd(), &raw const blocks) }.map(drop)
    }
}

/// Give the sandbox directory to the workload identity; the runtime reads
/// and then deletes its bootstrap file.
pub fn own_sandbox_dir(plan: &InitPlan) -> Result<(), InitError> {
    let dir = Path::new(SANDBOX_DIR);
    chown(dir, Some(plan.uid), Some(plan.gid)).context("chown sandbox directory")?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .context("chmod sandbox directory")?;
    for entry in std::fs::read_dir(dir).context("read sandbox directory")? {
        let path = entry.context("read sandbox directory")?.path();
        chown(&path, Some(plan.uid), Some(plan.gid))
            .context(format!("chown {}", path.display()))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .context(format!("chmod {}", path.display()))?;
    }
    Ok(())
}

/// The ACPI power button, so `qm shutdown` stops the sandbox gracefully.
pub fn open_power_button() -> Option<File> {
    let entries = std::fs::read_dir("/sys/class/input").ok()?;
    entries.filter_map(Result::ok).find_map(|entry| {
        let name = entry.file_name().to_string_lossy().into_owned();
        let label = std::fs::read_to_string(entry.path().join("device/name")).ok()?;
        (name.starts_with("event") && label.trim() == "Power Button")
            .then(|| File::open(format!("/dev/input/{name}")).ok())
            .flatten()
    })
}

fn mount_fs(source: &str, target: &str, fstype: &str, options: &str) -> Result<(), InitError> {
    std::fs::create_dir_all(target).context(format!("create {target}"))?;
    let data = (!options.is_empty()).then_some(options);
    mount(Some(source), target, Some(fstype), MsFlags::empty(), data)
        .context(format!("mount {fstype} on {target}"))
}

fn load_modules() -> Result<(), InitError> {
    let order = std::fs::read_to_string(MODULE_ORDER_FILE).context("read module list")?;
    for name in order.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let file = File::open(Path::new(MODULE_DIR).join(name)).context(format!("open {name}"))?;
        match finit_module(&file, c"", ModuleInitFlags::empty()) {
            Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
            Err(error) => return Err(InitError(format!("load {name}: {error}"))),
        }
    }
    Ok(())
}

fn wait_for(path: &Path, timeout: Duration) -> Result<(), InitError> {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        if Instant::now() >= deadline {
            return Err(InitError(format!("{} did not appear", path.display())));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// Copy every fw_cfg file under `source` into `target`.
///
/// Relative paths are kept. The kernel shows each fw_cfg file `a/b` as
/// `by_name/a/b`, a symlink to a `by_key/<n>` directory holding `raw`.
pub fn copy_fw_cfg_tree(source: &Path, target: &Path) -> Result<(), InitError> {
    for (relative, raw) in fw_cfg_files(source)? {
        let destination = safe_join(target, &relative)?;
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).context(format!("create {}", parent.display()))?;
        }
        std::fs::copy(&raw, &destination).context(format!("copy {}", relative.display()))?;
        std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(0o600))
            .context(format!("chmod {}", destination.display()))?;
    }
    Ok(())
}

fn fw_cfg_files(root: &Path) -> Result<Vec<(PathBuf, PathBuf)>, InitError> {
    let mut found = Vec::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        let dir = root.join(&relative);
        let raw = dir.join("raw");
        if raw.is_file() {
            found.push((relative, raw));
            continue;
        }
        for entry in std::fs::read_dir(&dir).context(format!("read {}", dir.display()))? {
            let entry = entry.context(format!("read {}", dir.display()))?;
            // Each file in `by_name` is a symlink to its `by_key/<n>`
            // directory, so follow links (the kernel builds this tree).
            if entry.path().is_dir() {
                pending.push(relative.join(entry.file_name()));
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Join without letting `relative` escape `base`.
fn safe_join(base: &Path, relative: &Path) -> Result<PathBuf, InitError> {
    let clean = relative
        .components()
        .all(|component| matches!(component, Component::Normal(_)));
    if clean && relative.components().next().is_some() {
        Ok(base.join(relative))
    } else {
        Err(InitError(format!(
            "unsafe fw_cfg path {}",
            relative.display()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fw_cfg_entry(root: &Path, name: &str, contents: &str) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("raw"), contents).unwrap();
        std::fs::write(dir.join("size"), contents.len().to_string()).unwrap();
    }

    #[test]
    fn copies_nested_fw_cfg_files() {
        let fw = tempfile::tempdir().unwrap();
        fw_cfg_entry(fw.path(), "init.json", "{}");
        fw_cfg_entry(fw.path(), "sandbox/bootstrap.json", "boot");
        fw_cfg_entry(fw.path(), "sandbox/server.key", "key");
        let target = tempfile::tempdir().unwrap();

        copy_fw_cfg_tree(fw.path(), target.path()).unwrap();

        assert_eq!(
            std::fs::read_to_string(target.path().join("init.json")).unwrap(),
            "{}"
        );
        let key = target.path().join("sandbox/server.key");
        assert_eq!(std::fs::read_to_string(&key).unwrap(), "key");
        assert_eq!(
            std::fs::metadata(&key).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!target.path().join("sandbox/server.key/size").exists());
    }

    /// The real sysfs layout: `by_name` leaves are symlinks into `by_key`.
    #[test]
    fn follows_by_name_symlinks() {
        let fw = tempfile::tempdir().unwrap();
        for (key, contents) in [("1", "{}"), ("2", "boot")] {
            let dir = fw.path().join("by_key").join(key);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("raw"), contents).unwrap();
        }
        let channel = fw.path().join("by_name/opt/openshell/channel");
        std::fs::create_dir_all(channel.join("sandbox")).unwrap();
        std::os::unix::fs::symlink(fw.path().join("by_key/1"), channel.join("init.json")).unwrap();
        std::os::unix::fs::symlink(
            fw.path().join("by_key/2"),
            channel.join("sandbox/bootstrap.json"),
        )
        .unwrap();
        let target = tempfile::tempdir().unwrap();

        copy_fw_cfg_tree(&channel, target.path()).unwrap();

        assert_eq!(
            std::fs::read_to_string(target.path().join("init.json")).unwrap(),
            "{}"
        );
        assert_eq!(
            std::fs::read_to_string(target.path().join("sandbox/bootstrap.json")).unwrap(),
            "boot"
        );
    }

    #[test]
    fn filesystem_blocks_fill_the_disk() {
        // 16 GiB disk, 4 KiB blocks.
        assert_eq!(filesystem_blocks(33_554_432, 4096), Some(4_194_304));
        // A partial block at the end is left unused.
        assert_eq!(filesystem_blocks(33_554_439, 4096), Some(4_194_304));
        assert_eq!(filesystem_blocks(2048, 1024), Some(1024));
        for odd in [0, 256, 3000] {
            assert_eq!(filesystem_blocks(2048, odd), None, "{odd}");
        }
    }

    #[test]
    fn safe_join_rejects_escapes() {
        let base = Path::new("/base");
        assert_eq!(
            safe_join(base, Path::new("a/b")).unwrap(),
            Path::new("/base/a/b")
        );
        for bad in ["../x", "/abs", "a/../../x", ""] {
            assert!(safe_join(base, Path::new(bad)).is_err(), "{bad}");
        }
    }
}
