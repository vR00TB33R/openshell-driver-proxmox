//! Per-sandbox files on the Proxmox host.
//!
//! ```text
//! /var/lib/openshell-proxmox/sandboxes/<id>/  0711 root
//!   record.json        0600 root        host record (ownership check 5)
//!   supervisor/        0700 root        descriptor, auth bundle, env file
//!   state/             0700 supervisor  sockets, proxy TLS, exit marker, gateway CA
//!   channel/           0711 guest root  LXC: bind-mounted at /.openshell/channel
//!     init.json        0644 guest root  the init's plan (no secrets)
//!     sandbox/         0700 workload    bootstrap.json, server.crt, server.key
//!     control/         0711 supervisor  the supervisor's socket
//!   fwcfg/             0700 root        VM: the same files, passed through fw_cfg
//! ```
//!
//! Inside an unprivileged LXC guest, uid `n` is uid `100000 + n` on the host.

use std::io;
use std::os::unix::fs::{PermissionsExt, chown};
use std::path::{Path, PathBuf};

use openshell_proxmox_init::paths::FW_CFG_PREFIX;
use openshell_proxmox_init::plan::InitPlan;
use serde::{Deserialize, Serialize};

use crate::boundary::BoundaryMaterial;
use crate::config::GuestKind;

/// Unprivileged LXC guests see host uid `LXC_ID_SHIFT + n` as uid `n`.
pub const LXC_ID_SHIFT: u32 = 100_000;

/// A Unix owner: (uid, gid).
pub type Owner = (u32, u32);

/// Who owns what on the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Owners {
    /// Owner of driver-private files.
    pub root: Owner,
    /// The supervisor service user.
    pub supervisor: Owner,
    /// How LXC guest ids appear on the host.
    pub lxc: GuestIds,
}

impl Owners {
    pub const fn production(supervisor: Owner) -> Self {
        Self {
            root: (0, 0),
            supervisor,
            lxc: GuestIds::Shifted(LXC_ID_SHIFT),
        }
    }
}

/// How LXC guest ids map to host ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestIds {
    /// Unprivileged guests: guest id `n` is host id `shift + n`.
    Shifted(u32),
    /// Every guest id is this host owner. For tests, which run unprivileged
    /// and can only give files to themselves.
    Fixed(Owner),
}

impl GuestIds {
    /// The host owner of a guest owner.
    pub const fn host(self, (uid, gid): Owner) -> Owner {
        match self {
            Self::Shifted(shift) => (shift + uid, shift + gid),
            Self::Fixed(owner) => owner,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxPaths {
    pub root: PathBuf,
    pub record: PathBuf,
    pub supervisor: PathBuf,
    pub state: PathBuf,
    pub channel: PathBuf,
    pub fwcfg: PathBuf,
}

impl SandboxPaths {
    /// Paths for a sandbox id that already passed `is_valid_sandbox_id`.
    pub fn new(state_dir: &Path, sandbox_id: &str) -> Self {
        let root = state_dir.join("sandboxes").join(sandbox_id);
        Self {
            record: root.join("record.json"),
            supervisor: root.join("supervisor"),
            state: root.join("state"),
            channel: root.join("channel"),
            fwcfg: root.join("fwcfg"),
            root,
        }
    }

    /// Host path of the supervisor's socket for an LXC guest.
    pub fn control_socket(&self) -> PathBuf {
        self.channel.join("control").join("control.sock")
    }

    pub fn main_exit_marker(&self) -> PathBuf {
        self.state.join("main-exited")
    }

    pub fn gateway_ca(&self) -> PathBuf {
        self.state.join("gateway-ca.pem")
    }

    pub fn console_log(&self) -> PathBuf {
        self.root.join("console.log")
    }
}

/// The driver's own record of a sandbox (ownership check 5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostRecord {
    pub v: u32,
    pub sandbox_id: String,
    pub vmid: u32,
    pub kind: crate::ownership::MarkerKind,
    pub image_digest: String,
    pub uid: u32,
    pub gid: u32,
    pub sandbox_name: String,
    /// Display name of the guest in Proxmox.
    pub guest_name: String,
    pub log_level: String,
    /// `MainProcessConfig`, base64url-encoded, for relaunches without a spec.
    pub main_process_spec: String,
    /// The agent's environment (may hold user secrets; root-only file).
    pub child_env: std::collections::BTreeMap<String, String>,
    /// Set by the driver when it stops the guest on purpose.
    #[serde(default)]
    pub stopped: bool,
    /// When the current generation was launched (Unix seconds).
    #[serde(default)]
    pub launched_at: u64,
}

impl HostRecord {
    pub const VERSION: u32 = 1;

    pub fn guest_kind(&self) -> GuestKind {
        match self.kind {
            crate::ownership::MarkerKind::Vm => GuestKind::Vm,
            crate::ownership::MarkerKind::Lxc => GuestKind::Lxc,
        }
    }
}

pub fn write_record(paths: &SandboxPaths, record: &HostRecord, owners: &Owners) -> io::Result<()> {
    make_sandbox_root(paths, owners)?;
    let json = serde_json::to_vec_pretty(record).map_err(io::Error::other)?;
    write_file(&paths.record, &json, 0o600, owners.root)
}

pub fn read_record(paths: &SandboxPaths) -> io::Result<Option<HostRecord>> {
    match std::fs::read(&paths.record) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(io::Error::other),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Write the supervisor's inputs for a new generation.
pub fn stage_supervisor(
    paths: &SandboxPaths,
    material: &BoundaryMaterial,
    env_file: &str,
    gateway_ca: Option<&[u8]>,
    owners: &Owners,
) -> io::Result<()> {
    let root = owners.root;
    make_sandbox_root(paths, owners)?;
    make_dir(&paths.supervisor, 0o700, root)?;
    let supervisor_dir = &paths.supervisor;
    write_file(
        &supervisor_dir.join("runtime-descriptor.json"),
        &material.runtime_descriptor,
        0o600,
        root,
    )?;
    write_file(
        &supervisor_dir.join("auth.json"),
        &material.auth_bundle,
        0o600,
        root,
    )?;
    write_file(
        &supervisor_dir.join("env"),
        env_file.as_bytes(),
        0o600,
        root,
    )?;

    make_dir(&paths.state, 0o700, owners.supervisor)?;
    remove_if_exists(&paths.main_exit_marker())?;
    if let Some(ca) = gateway_ca {
        write_file(&paths.gateway_ca(), ca, 0o644, root)?;
    }
    Ok(())
}

/// Fill the LXC guest's channel directory for a new generation.
pub fn stage_lxc_channel(
    paths: &SandboxPaths,
    material: &BoundaryMaterial,
    plan: &InitPlan,
    owners: &Owners,
) -> io::Result<()> {
    let guest_root = owners.lxc.host((0, 0));
    let workload = owners.lxc.host((plan.uid, plan.gid));
    make_dir(&paths.channel, 0o711, guest_root)?;
    write_file(
        &paths.channel.join("init.json"),
        &encode_plan(plan)?,
        0o644,
        guest_root,
    )?;

    let sandbox = paths.channel.join("sandbox");
    remove_dir_if_exists(&sandbox)?;
    make_dir(&sandbox, 0o700, workload)?;
    for file in &material.sandbox_files {
        write_file(&sandbox.join(file.name), &file.contents, 0o600, workload)?;
    }

    let control = paths.channel.join("control");
    make_dir(&control, 0o711, owners.supervisor)?;
    remove_if_exists(&paths.control_socket())
}

/// Write the VM guest's channel files for fw_cfg. Returns `(name, file)`
/// pairs for `-fw_cfg name=<name>,file=<file>`.
pub fn stage_vm_fwcfg(
    paths: &SandboxPaths,
    material: &BoundaryMaterial,
    plan: &InitPlan,
    owners: &Owners,
) -> io::Result<Vec<(String, PathBuf)>> {
    remove_dir_if_exists(&paths.fwcfg)?;
    make_dir(&paths.fwcfg, 0o700, owners.root)?;
    make_dir(&paths.fwcfg.join("sandbox"), 0o700, owners.root)?;

    let mut entries = vec![("init.json".to_string(), encode_plan(plan)?)];
    for file in &material.sandbox_files {
        entries.push((format!("sandbox/{}", file.name), file.contents.clone()));
    }
    let mut fw_cfg = Vec::new();
    for (relative, contents) in entries {
        let path = paths.fwcfg.join(&relative);
        write_file(&path, &contents, 0o600, owners.root)?;
        fw_cfg.push((format!("{FW_CFG_PREFIX}/{relative}"), path));
    }
    Ok(fw_cfg)
}

/// The fixed fw_cfg layout of a VM sandbox: `(fw_cfg name, host file)`.
/// The same for every generation, so the guest's QEMU arguments never change.
pub fn fw_cfg_entries(paths: &SandboxPaths) -> Vec<(String, PathBuf)> {
    std::iter::once("init.json".to_string())
        .chain(
            crate::boundary::SANDBOX_FILE_NAMES
                .iter()
                .map(|name| format!("sandbox/{name}")),
        )
        .map(|relative| {
            (
                format!("{FW_CFG_PREFIX}/{relative}"),
                paths.fwcfg.join(&relative),
            )
        })
        .collect()
}

/// Remove everything the driver keeps for a sandbox.
pub fn remove_all(paths: &SandboxPaths) -> io::Result<()> {
    remove_dir_if_exists(&paths.root)
}

/// The sandbox directory and its parent, traversable but not listable:
/// guests and the supervisor reach their own subdirectories through them.
fn make_sandbox_root(paths: &SandboxPaths, owners: &Owners) -> io::Result<()> {
    if let Some(parent) = paths.root.parent() {
        make_dir(parent, 0o711, owners.root)?;
    }
    make_dir(&paths.root, 0o711, owners.root)
}

fn encode_plan(plan: &InitPlan) -> io::Result<Vec<u8>> {
    serde_json::to_vec(plan).map_err(io::Error::other)
}

fn make_dir(path: &Path, mode: u32, owner: Owner) -> io::Result<()> {
    std::fs::create_dir_all(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    set_owner(path, owner)
}

/// Write via a temporary file and rename, so readers never see half a file.
fn write_file(path: &Path, contents: &[u8], mode: u32, owner: Owner) -> io::Result<()> {
    let partial = path.with_extension("partial");
    std::fs::write(&partial, contents)?;
    std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(mode))?;
    set_owner(&partial, owner)?;
    std::fs::rename(&partial, path)
}

/// Change ownership only where it differs, so unprivileged tests can stage
/// files they already own.
fn set_owner(path: &Path, (uid, gid): Owner) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.uid() == uid && metadata.gid() == gid {
        return Ok(());
    }
    chown(path, Some(uid), Some(gid))
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn remove_dir_if_exists(path: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boundary::GuestFile;
    use std::collections::BTreeMap;
    use std::os::unix::fs::MetadataExt;

    fn me() -> Owner {
        (
            rustix::process::geteuid().as_raw(),
            rustix::process::getegid().as_raw(),
        )
    }

    fn owners() -> Owners {
        Owners {
            root: me(),
            supervisor: me(),
            lxc: GuestIds::Fixed(me()),
        }
    }

    fn material() -> BoundaryMaterial {
        BoundaryMaterial {
            sandbox_files: vec![
                GuestFile {
                    name: "bootstrap.json",
                    contents: b"{}".to_vec(),
                },
                GuestFile {
                    name: "server.key",
                    contents: b"key".to_vec(),
                },
            ],
            runtime_descriptor: b"descriptor".to_vec(),
            auth_bundle: b"secret".to_vec(),
        }
    }

    fn plan() -> InitPlan {
        InitPlan {
            v: InitPlan::VERSION,
            uid: 1000,
            gid: 1000,
            workspace: Some("/sandbox".into()),
            hostname: None,
            env: BTreeMap::new(),
            stop_grace_secs: 20,
        }
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn supervisor_inputs_are_private() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SandboxPaths::new(dir.path(), "sbx-1");
        stage_supervisor(&paths, &material(), "A=\"b\"\n", Some(b"CA"), &owners()).unwrap();

        assert_eq!(mode(&paths.root), 0o711);
        assert_eq!(mode(&paths.supervisor), 0o700);
        assert_eq!(mode(&paths.supervisor.join("auth.json")), 0o600);
        assert_eq!(
            std::fs::read(paths.supervisor.join("auth.json")).unwrap(),
            b"secret"
        );
        assert_eq!(mode(&paths.state), 0o700);
        assert_eq!(std::fs::read(paths.gateway_ca()).unwrap(), b"CA");
    }

    #[test]
    fn lxc_channel_layout() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SandboxPaths::new(dir.path(), "sbx-1");
        std::fs::create_dir_all(paths.channel.join("control")).unwrap();
        std::fs::write(paths.control_socket(), "stale").unwrap();
        stage_lxc_channel(&paths, &material(), &plan(), &owners()).unwrap();

        assert_eq!(mode(&paths.channel), 0o711);
        assert_eq!(mode(&paths.channel.join("init.json")), 0o644);
        assert_eq!(mode(&paths.channel.join("sandbox")), 0o700);
        assert_eq!(mode(&paths.channel.join("sandbox/server.key")), 0o600);
        assert_eq!(mode(&paths.channel.join("control")), 0o711);
        assert!(!paths.control_socket().exists(), "stale socket removed");
    }

    #[test]
    fn unprivileged_lxc_guest_ids_are_shifted() {
        let ids = Owners::production((999, 999)).lxc;
        assert_eq!(ids.host((0, 0)), (100_000, 100_000));
        assert_eq!(ids.host((1000, 1001)), (101_000, 101_001));
    }

    #[test]
    fn vm_fw_cfg_entries_cover_every_channel_file() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SandboxPaths::new(dir.path(), "sbx-1");
        let entries = stage_vm_fwcfg(&paths, &material(), &plan(), &owners()).unwrap();
        let names: Vec<_> = entries.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "opt/openshell/channel/init.json",
                "opt/openshell/channel/sandbox/bootstrap.json",
                "opt/openshell/channel/sandbox/server.key",
            ]
        );
        for (_, path) in &entries {
            assert_eq!(mode(path), 0o600);
        }
        let plan_json = std::fs::read(&entries[0].1).unwrap();
        assert_eq!(InitPlan::parse(&plan_json).unwrap(), plan());
    }

    #[test]
    fn records_round_trip_and_cleanup_removes_everything() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SandboxPaths::new(dir.path(), "sbx-1");
        assert_eq!(read_record(&paths).unwrap(), None);
        let record = HostRecord {
            v: HostRecord::VERSION,
            sandbox_id: "sbx-1".into(),
            vmid: 9002,
            kind: crate::ownership::MarkerKind::Lxc,
            image_digest: "sha256:x".into(),
            uid: 1000,
            gid: 1000,
            sandbox_name: "demo".into(),
            guest_name: "os-demo".into(),
            log_level: "warn".into(),
            main_process_spec: "base64url:e30".into(),
            child_env: BTreeMap::from([("API_KEY".into(), "secret".into())]),
            stopped: false,
            launched_at: 0,
        };
        write_record(&paths, &record, &owners()).unwrap();
        assert_eq!(read_record(&paths).unwrap(), Some(record));
        assert_eq!(std::fs::metadata(&paths.record).unwrap().uid(), me().0);
        assert_eq!(
            mode(&paths.record),
            0o600,
            "the record holds the agent's env"
        );

        remove_all(&paths).unwrap();
        assert!(!paths.root.exists());
        remove_all(&paths).unwrap();
    }
}
