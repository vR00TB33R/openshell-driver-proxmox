//! Prepare the guest the way `openshell-sandbox` expects.

use std::fmt::Display;
use std::path::Path;

use nix::mount::{MsFlags, mount};

use crate::netlink;
use crate::paths::SUPERVISOR_CA_DIR;
use crate::plan::InitPlan;

/// A failed init step, with what was being done.
#[derive(Debug)]
pub struct InitError(pub String);

impl Display for InitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InitError {}

/// Attach a description of the failed step to any error.
pub trait Context<T> {
    fn context(self, what: impl Display) -> Result<T, InitError>;
}

impl<T, E: Display> Context<T> for Result<T, E> {
    fn context(self, what: impl Display) -> Result<T, InitError> {
        self.map_err(|error| InitError(format!("{what}: {error}")))
    }
}

/// The sandbox's DNS relay listens here; the guest has no other resolver.
const RESOLV_CONF: &str = "nameserver 127.0.0.53\n";

pub fn prepare_guest(plan: &InitPlan, set_hostname: bool) -> Result<(), InitError> {
    netlink::set_link_up("lo").context("bring lo up")?;
    // The DNS relay binds 127.0.0.53:53 as the unprivileged workload user.
    std::fs::write("/proc/sys/net/ipv4/ip_unprivileged_port_start", "0")
        .context("allow unprivileged low ports")?;

    mount_tmpfs("/tmp", "mode=1777", MsFlags::MS_NOSUID | MsFlags::MS_NODEV)?;
    mount_tmpfs(
        SUPERVISOR_CA_DIR,
        "mode=0777",
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
    )?;
    replace_file(Path::new("/etc/resolv.conf"), RESOLV_CONF)?;
    // The runtime hands the workspace to the workload identity at launch.
    if let Some(workspace) = &plan.workspace {
        std::fs::create_dir_all(workspace).context(format!("create {workspace}"))?;
    }

    if set_hostname && let Some(hostname) = &plan.hostname {
        nix::unistd::sethostname(hostname).context("set hostname")?;
    }
    Ok(())
}

pub fn mount_tmpfs(target: &str, options: &str, flags: MsFlags) -> Result<(), InitError> {
    std::fs::create_dir_all(target).context(format!("create {target}"))?;
    mount(Some("tmpfs"), target, Some("tmpfs"), flags, Some(options))
        .context(format!("mount tmpfs on {target}"))
}

/// Write `contents` as a regular file, replacing whatever is there.
/// Images often ship `resolv.conf` as a symlink into a resolver's runtime
/// directory, which does not exist in a sandbox.
pub fn replace_file(path: &Path, contents: &str) -> Result<(), InitError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => std::fs::remove_file(path).context(format!("remove {}", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(InitError(format!("stat {}: {error}", path.display()))),
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).context(format!("create {}", parent.display()))?;
    }
    std::fs::write(path, contents).context(format!("write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_file_swaps_a_symlink_for_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("etc/resolv.conf");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("/run/systemd/resolve/stub-resolv.conf", &path).unwrap();

        replace_file(&path, RESOLV_CONF).unwrap();
        let metadata = std::fs::symlink_metadata(&path).unwrap();
        assert!(metadata.file_type().is_file());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), RESOLV_CONF);
    }

    #[test]
    fn replace_file_creates_missing_parents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("etc/resolv.conf");
        replace_file(&path, "x").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "x");
    }

    #[test]
    fn context_names_the_step() {
        let error = Err::<(), _>("boom").context("mount /tmp").unwrap_err();
        assert_eq!(error.to_string(), "mount /tmp: boom");
    }
}
