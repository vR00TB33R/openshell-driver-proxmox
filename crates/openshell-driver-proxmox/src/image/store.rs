//! Image templates: pull once per digest, then clone per sandbox.
//!
//! 1. `skopeo` pulls the image pinned by digest into an OCI archive.
//! 2. [`super::oci::normalize`] rewrites its config into template storage.
//! 3. Proxmox builds an unprivileged CT from it and turns it into the
//!    image's LXC template. Layers are only ever unpacked by Proxmox, inside
//!    a user namespace.
//! 4. For VMs, an ext4 disk is built from that template through an
//!    idmapped read-only view and imported as the image's VM template.
//!
//! Templates carry a [`TemplateMarker`], so they are found again after a
//! restart and never mistaken for sandboxes.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use super::oci::{self, ImageMetadata};
use super::reference;
use crate::argv;
use crate::config::{DriverConfig, GuestKind};
use crate::exec::Runner;
use crate::identity::ImageAccounts;
use crate::ownership::{MarkerKind, TEMPLATE_TAG, TemplateMarker, VmidAllocator};
use crate::pve::cli::disk_size_gib;
use crate::pve::{Pve, PveError};

/// Unprivileged containers store file ids shifted by this much (Proxmox's
/// default `root:100000:65536` mapping).
const ID_SHIFT: u32 = 100_000;
const ID_RANGE: u32 = 65_536;
const GIB: u64 = 1 << 30;

#[derive(Debug, thiserror::Error)]
pub enum ImageError {
    #[error("{0}")]
    Command(String),
    #[error(transparent)]
    Pve(#[from] PveError),
    #[error(transparent)]
    Oci(#[from] oci::OciError),
    #[error("image store I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Invalid(String),
}

/// What the driver remembers about a prepared image.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRecord {
    pub reference: String,
    pub digest: String,
    pub metadata: ImageMetadata,
    /// Read from the LXC template once it exists.
    pub accounts: Option<ImageAccounts>,
}

/// Called under the build lock: the digests that sandboxes still use, or
/// `None` to skip pruning this time (a sandbox is being created).
pub type InUse = Box<dyn FnOnce() -> Option<BTreeSet<String>> + Send>;

/// An image template the driver built, found by its marker.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OwnedTemplate {
    vmid: u32,
    kind: GuestKind,
    digest: String,
}

/// A template ready to clone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    pub vmid: u32,
    pub record: ImageRecord,
}

pub struct ImageStore {
    config: Arc<DriverConfig>,
    node: String,
    pve: Arc<dyn Pve>,
    runner: Arc<dyn Runner>,
    vmids: Arc<VmidAllocator>,
    /// Builds are rare and slow; one at a time keeps them simple and safe.
    build_lock: tokio::sync::Mutex<()>,
}

impl ImageStore {
    pub fn new(
        config: Arc<DriverConfig>,
        node: String,
        pve: Arc<dyn Pve>,
        runner: Arc<dyn Runner>,
        vmids: Arc<VmidAllocator>,
    ) -> Self {
        Self {
            config,
            node,
            pve,
            runner,
            vmids,
            build_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// The template for `reference` and `kind`, building it if needed.
    pub async fn template(&self, reference: &str, kind: GuestKind) -> Result<Template, ImageError> {
        let _build = self.build_lock.lock().await;
        let digest = self.resolve_digest(reference).await?;
        let mut record = self.ensure_archive(reference, &digest).await?;
        let lxc = match self.find_template(&digest, GuestKind::Lxc).await? {
            Some(vmid) => vmid,
            None => self.build_lxc_template(&mut record).await?,
        };
        if record.accounts.is_none() {
            record.accounts = Some(self.read_accounts(lxc).await?);
            self.save_record(&record)?;
        }
        let vmid = match kind {
            GuestKind::Lxc => lxc,
            GuestKind::Vm => match self.find_template(&digest, GuestKind::Vm).await? {
                Some(vmid) => vmid,
                None => self.build_vm_template(&record, lxc).await?,
            },
        };
        self.mark_used(&digest);
        Ok(Template { vmid, record })
    }

    /// Remove the templates, archive and record of every image with a
    /// template in this driver's pool that no sandbox uses and that has not
    /// been used for `unused_for`. Images known only to another pool (a test
    /// driver sharing this node) are left to that driver.
    ///
    /// Runs under the build lock, so no template is being built or chosen
    /// meanwhile. Returns the removed digests.
    pub async fn prune(
        &self,
        in_use: InUse,
        unused_for: Duration,
    ) -> Result<Vec<String>, ImageError> {
        let _build = self.build_lock.lock().await;
        let Some(in_use) = in_use() else {
            return Ok(Vec::new());
        };
        let templates = self.owned_templates().await?;
        let digests: BTreeSet<String> = templates.iter().map(|t| t.digest.clone()).collect();

        let mut pruned = Vec::new();
        for digest in digests.difference(&in_use) {
            let idle = SystemTime::now()
                .duration_since(self.last_used(digest))
                .unwrap_or_default();
            if idle < unused_for {
                continue;
            }
            let mut removed = true;
            for template in templates.iter().filter(|t| &t.digest == digest) {
                if let Err(error) = self.pve.destroy(template.kind, template.vmid).await {
                    tracing::warn!(%digest, vmid = template.vmid, %error, "cannot remove image template");
                    removed = false;
                }
            }
            if !removed {
                continue;
            }
            if let Some(name) = reference::archive_name(digest)
                && let Ok(archive) = self
                    .storage_path(&format!("{}:vztmpl/{name}", self.config.template_storage))
                    .await
            {
                let _ = std::fs::remove_file(archive);
            }
            if let Ok(path) = self.record_path(digest) {
                let _ = std::fs::remove_file(path);
            }
            tracing::info!(%digest, "removed unused image");
            pruned.push(digest.clone());
        }
        Ok(pruned)
    }

    async fn run(&self, program: &str, args: Vec<String>) -> Result<String, ImageError> {
        self.runner
            .run(program, args)
            .await
            .map_err(|error| ImageError::Command(error.to_string()))
    }

    async fn resolve_digest(&self, reference: &str) -> Result<String, ImageError> {
        let output = self
            .run("skopeo", self.skopeo_args(inspect_args(reference)))
            .await?;
        let digest = output.trim().to_string();
        reference::digest_hex(&digest).ok_or_else(|| {
            ImageError::Invalid(format!("unexpected digest {digest:?} for {reference}"))
        })?;
        Ok(digest)
    }

    /// Insert `--authfile` after the skopeo subcommand when the operator
    /// configured registry credentials.
    fn skopeo_args(&self, mut args: Vec<String>) -> Vec<String> {
        if let Some(auth) = &self.config.registry_auth_file {
            args.splice(1..1, argv!["--authfile", auth.display()]);
        }
        args
    }

    fn images_dir(&self) -> PathBuf {
        self.config.state_dir.join("images")
    }

    fn record_path(&self, digest: &str) -> Result<PathBuf, ImageError> {
        let hex = reference::digest_hex(digest)
            .ok_or_else(|| ImageError::Invalid(format!("bad digest {digest}")))?;
        Ok(self.images_dir().join(format!("{hex}.json")))
    }

    fn save_record(&self, record: &ImageRecord) -> Result<(), ImageError> {
        let json =
            serde_json::to_vec_pretty(record).map_err(|e| ImageError::Invalid(e.to_string()))?;
        let path = self.record_path(&record.digest)?;
        std::fs::write(path.with_extension("partial"), json)?;
        std::fs::rename(path.with_extension("partial"), path)?;
        Ok(())
    }

    /// Note that a sandbox was just created from `digest` (the record's
    /// modification time is the image's last use).
    fn mark_used(&self, digest: &str) {
        let touched = self.record_path(digest).and_then(|path| {
            std::fs::File::options()
                .write(true)
                .open(path)?
                .set_modified(SystemTime::now())
                .map_err(ImageError::from)
        });
        if let Err(error) = touched {
            tracing::debug!(%digest, %error, "cannot mark image as used");
        }
    }

    /// When `digest` was last used; long ago if it has no record.
    fn last_used(&self, digest: &str) -> SystemTime {
        self.record_path(digest)
            .ok()
            .and_then(|path| std::fs::metadata(path).ok())
            .and_then(|meta| meta.modified().ok())
            .unwrap_or(SystemTime::UNIX_EPOCH)
    }

    fn load_record(&self, digest: &str) -> Option<ImageRecord> {
        let bytes = std::fs::read(self.record_path(digest).ok()?).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Pull and normalize the image unless that already happened.
    async fn ensure_archive(
        &self,
        reference: &str,
        digest: &str,
    ) -> Result<ImageRecord, ImageError> {
        let name = reference::archive_name(digest)
            .ok_or_else(|| ImageError::Invalid(format!("bad digest {digest}")))?;
        let archive = self
            .storage_path(&format!("{}:vztmpl/{name}", self.config.template_storage))
            .await?;
        if let Some(record) = self.load_record(digest)
            && archive.exists()
        {
            return Ok(record);
        }

        std::fs::create_dir_all(self.images_dir())?;
        let download = self.images_dir().join(format!("{name}.download"));
        let _ = std::fs::remove_file(&download);
        tracing::info!(%reference, %digest, "pulling image");
        self.run(
            "skopeo",
            self.skopeo_args(copy_args(reference, digest, &download)),
        )
        .await?;

        let (source, target) = (download.clone(), archive.clone());
        let metadata = tokio::task::spawn_blocking(move || oci::normalize(&source, &target))
            .await
            .map_err(|error| ImageError::Invalid(error.to_string()))??;
        let _ = std::fs::remove_file(&download);

        let record = ImageRecord {
            reference: reference.to_string(),
            digest: digest.to_string(),
            metadata,
            accounts: None,
        };
        self.save_record(&record)?;
        Ok(record)
    }

    /// Filesystem path of a storage volume, e.g. `local:vztmpl/x.tar`.
    async fn storage_path(&self, volume: &str) -> Result<PathBuf, ImageError> {
        let output = self.run("pvesm", argv!["path", volume]).await?;
        Ok(PathBuf::from(output.trim()))
    }

    async fn find_template(
        &self,
        digest: &str,
        kind: GuestKind,
    ) -> Result<Option<u32>, ImageError> {
        Ok(self
            .owned_templates()
            .await?
            .into_iter()
            .find(|t| t.digest == digest && t.kind == kind)
            .map(|t| t.vmid))
    }

    /// Templates in range, tagged as image templates, whose marker names
    /// this pool. Nothing else is ever treated as one.
    async fn owned_templates(&self) -> Result<Vec<OwnedTemplate>, ImageError> {
        let mut owned = Vec::new();
        for guest in self.pve.list_guests().await? {
            let candidate = guest.template
                && guest.tags.iter().any(|tag| tag == TEMPLATE_TAG)
                && self.config.vmid_range.contains(guest.vmid);
            if !candidate {
                continue;
            }
            let config = self
                .pve
                .guest_config(&guest.node, guest.kind, guest.vmid)
                .await?;
            let Some(marker) = config
                .description()
                .and_then(TemplateMarker::from_description)
            else {
                continue;
            };
            if marker.pool == self.config.pool && MarkerKind::from(guest.kind) == marker.kind {
                owned.push(OwnedTemplate {
                    vmid: guest.vmid,
                    kind: guest.kind,
                    digest: marker.image,
                });
            }
        }
        Ok(owned)
    }

    fn marker(&self, digest: &str, kind: GuestKind) -> String {
        TemplateMarker {
            v: TemplateMarker::VERSION,
            pool: self.config.pool.clone(),
            image: digest.to_string(),
            kind: MarkerKind::from(kind),
        }
        .to_description()
    }

    async fn reserve_vmid(&self) -> Result<u32, ImageError> {
        let used = self.pve.used_vmids().await?;
        self.vmids
            .reserve(self.config.vmid_range, &used)
            .await
            .ok_or_else(|| ImageError::Invalid("no free VMID in vmid_range".into()))
    }

    async fn build_lxc_template(&self, record: &mut ImageRecord) -> Result<u32, ImageError> {
        let digest = record.digest.clone();
        let name = reference::archive_name(&digest).unwrap_or_default();
        let short = reference::short_id(&digest).unwrap_or_default();
        let archive = self
            .storage_path(&format!("{}:vztmpl/{name}", self.config.template_storage))
            .await?;
        let size_gib = template_size_gib(std::fs::metadata(&archive)?.len());

        let vmid = self.reserve_vmid().await?;
        tracing::info!(vmid, %digest, "building LXC image template");
        let result = async {
            self.run(
                "pct",
                argv![
                    "create",
                    vmid,
                    format!("{}:vztmpl/{name}", self.config.template_storage),
                    "--unprivileged",
                    1,
                    "--ostype",
                    "unmanaged",
                    "--hostname",
                    format!("openshell-image-{short}"),
                    "--rootfs",
                    format!("{}:{size_gib}", self.config.rootfs_storage),
                    "--memory",
                    512,
                    "--swap",
                    0,
                    "--onboot",
                    0,
                    "--pool",
                    &self.config.pool,
                    "--tags",
                    TEMPLATE_TAG,
                    "--description",
                    self.marker(&digest, GuestKind::Lxc)
                ],
            )
            .await?;
            record.accounts = Some(self.read_accounts(vmid).await?);
            self.run("pct", argv!["template", vmid]).await
        }
        .await;
        self.vmids.release(vmid).await;
        if let Err(error) = result {
            let _ = self.run("pct", argv!["destroy", vmid, "--purge", 1]).await;
            return Err(error);
        }
        self.save_record(record)?;
        Ok(vmid)
    }

    /// `/etc/passwd` and `/etc/group` of a CT, read without following
    /// symlinks: the files come from an untrusted image.
    async fn read_accounts(&self, vmid: u32) -> Result<ImageAccounts, ImageError> {
        self.run("pct", argv!["mount", vmid]).await?;
        let root = PathBuf::from(format!("/var/lib/lxc/{vmid}/rootfs"));
        let accounts = ImageAccounts {
            passwd: read_image_file(&root, "etc/passwd").unwrap_or_default(),
            group: read_image_file(&root, "etc/group").unwrap_or_default(),
        };
        self.run("pct", argv!["unmount", vmid]).await?;
        Ok(accounts)
    }

    async fn build_vm_template(&self, record: &ImageRecord, lxc: u32) -> Result<u32, ImageError> {
        let digest = &record.digest;
        let short = reference::short_id(digest).unwrap_or_default();
        let lxc_config = self
            .pve
            .guest_config(&self.node, GuestKind::Lxc, lxc)
            .await?;
        let size_gib = lxc_config
            .get("rootfs")
            .and_then(disk_size_gib)
            .unwrap_or(4);
        let disk = self.images_dir().join(format!("{short}.raw"));
        self.build_vm_disk(lxc, &disk, size_gib).await?;

        let vmid = self.reserve_vmid().await?;
        tracing::info!(vmid, %digest, "building VM image template");
        let result = async {
            self.run(
                "qm",
                argv![
                    "create",
                    vmid,
                    "--name",
                    format!("openshell-image-{short}"),
                    "--memory",
                    512,
                    "--ostype",
                    "l26",
                    "--onboot",
                    0,
                    "--pool",
                    &self.config.pool,
                    "--tags",
                    TEMPLATE_TAG,
                    "--description",
                    self.marker(digest, GuestKind::Vm)
                ],
            )
            .await?;
            let imported = self
                .run(
                    "qm",
                    argv![
                        "disk",
                        "import",
                        vmid,
                        disk.display(),
                        &self.config.rootfs_storage,
                        "--format",
                        "raw"
                    ],
                )
                .await?;
            let volume = imported_volume(&imported).ok_or_else(|| {
                ImageError::Command(format!("unexpected import output: {imported}"))
            })?;
            self.run("qm", argv!["set", vmid, "--virtio0", volume])
                .await?;
            self.run("qm", argv!["template", vmid]).await
        }
        .await;
        self.vmids.release(vmid).await;
        let _ = std::fs::remove_file(&disk);
        if let Err(error) = result {
            let _ = self.run("qm", argv!["destroy", vmid, "--purge", 1]).await;
            return Err(error);
        }
        Ok(vmid)
    }

    /// ext4 image of the LXC template's filesystem with the original
    /// ownership, through an idmapped read-only view (no copy, no unpacking).
    async fn build_vm_disk(&self, lxc: u32, disk: &Path, size_gib: u32) -> Result<(), ImageError> {
        let view = self.images_dir().join(format!("view-{lxc}"));
        std::fs::create_dir_all(&view)?;
        let rootfs = format!("/var/lib/lxc/{lxc}/rootfs");
        let lost_found = view.join("lost+found");
        let _ = std::fs::remove_file(disk);

        self.run("pct", argv!["mount", lxc]).await?;
        let built = async {
            self.run(
                "mount",
                argv![
                    "--bind",
                    "-o",
                    format!("ro,X-mount.idmap=b:{ID_SHIFT}:0:{ID_RANGE}"),
                    &rootfs,
                    view.display()
                ],
            )
            .await?;
            // The volume's own lost+found belongs to real root, outside the
            // mapped range; mke2fs makes a fresh one anyway.
            if lost_found.is_dir() {
                self.run(
                    "mount",
                    argv![
                        "-t",
                        "tmpfs",
                        "-o",
                        "ro,mode=0700",
                        "tmpfs",
                        lost_found.display()
                    ],
                )
                .await?;
            }
            self.run(
                "mke2fs",
                argv![
                    "-q",
                    "-t",
                    "ext4",
                    "-L",
                    "openshell-root",
                    "-d",
                    view.display(),
                    disk.display(),
                    format!("{size_gib}G")
                ],
            )
            .await
        }
        .await;
        // Always undo the mounts, newest first.
        let _ = self.run("umount", argv![lost_found.display()]).await;
        let _ = self.run("umount", argv![view.display()]).await;
        let _ = self.run("pct", argv!["unmount", lxc]).await;
        let _ = std::fs::remove_dir(&view);
        built.map(drop)
    }
}

fn inspect_args(reference: &str) -> Vec<String> {
    argv![
        "inspect",
        "--no-tags",
        "--format",
        "{{.Digest}}",
        format!("docker://{}", reference::for_skopeo(reference))
    ]
}

fn copy_args(reference: &str, digest: &str, target: &Path) -> Vec<String> {
    argv![
        "copy",
        "--quiet",
        reference::pinned_source(reference, digest),
        format!("oci-archive:{}", target.display())
    ]
}

/// Template root disk: room for the unpacked image plus headroom.
fn template_size_gib(archive_bytes: u64) -> u32 {
    let estimate = archive_bytes.saturating_mul(3).div_ceil(GIB) + 1;
    u32::try_from(estimate.max(2)).unwrap_or(u32::MAX)
}

/// Volume name from `qm disk import` output, e.g.
/// `unused0: successfully imported disk 'local-lvm:vm-9001-disk-0'`.
fn imported_volume(output: &str) -> Option<&str> {
    output
        .lines()
        .find(|line| line.contains("successfully imported disk"))
        .and_then(|line| line.split('\'').nth(1))
}

/// Read `relative` under `root` only if no path component is a symlink and
/// the target is a regular file.
fn read_image_file(root: &Path, relative: &str) -> Option<String> {
    let mut path = root.to_path_buf();
    for component in relative.split('/') {
        path.push(component);
        let metadata = std::fs::symlink_metadata(&path).ok()?;
        if metadata.file_type().is_symlink() {
            return None;
        }
    }
    std::fs::symlink_metadata(&path)
        .ok()
        .filter(std::fs::Metadata::is_file)?;
    std::fs::read_to_string(&path).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pve::fake::FakePve;

    fn store(config: DriverConfig) -> ImageStore {
        let fake = Arc::new(FakePve::new());
        ImageStore::new(
            Arc::new(config),
            "pve".into(),
            fake,
            Arc::new(crate::exec::FakeRunner::new()),
            Arc::new(VmidAllocator::default()),
        )
    }

    #[test]
    fn skopeo_uses_the_configured_auth_file() {
        let plain = store(DriverConfig::default());
        assert_eq!(
            plain
                .skopeo_args(inspect_args("localhost:5000/a:1"))
                .join(" "),
            "inspect --no-tags --format {{.Digest}} docker://localhost:5000/a:1"
        );

        let authed = store(DriverConfig {
            registry_auth_file: Some("/etc/openshell-proxmox/registry-auth.json".into()),
            ..DriverConfig::default()
        });
        let digest = format!("sha256:{}", "a".repeat(64));
        assert_eq!(
            authed
                .skopeo_args(copy_args(
                    "localhost:5000/a:1",
                    &digest,
                    Path::new("/x.tar")
                ))
                .join(" "),
            format!(
                "copy --authfile /etc/openshell-proxmox/registry-auth.json --quiet \
                 docker://localhost:5000/a@{digest} oci-archive:/x.tar"
            )
        );
    }

    fn digest(c: char) -> String {
        format!("sha256:{}", c.to_string().repeat(64))
    }

    fn marked_template(pve: &FakePve, kind: GuestKind, vmid: u32, image: &str) {
        pve.insert_template(kind, vmid);
        pve.update(vmid, |guest| {
            guest.config.entries.insert(
                "description".into(),
                TemplateMarker {
                    v: TemplateMarker::VERSION,
                    pool: "openshell".into(),
                    image: image.into(),
                    kind: MarkerKind::from(kind),
                }
                .to_description(),
            );
        });
    }

    fn pruning_store() -> (ImageStore, Arc<FakePve>, tempfile::TempDir) {
        let state = tempfile::tempdir().unwrap();
        let pve = Arc::new(FakePve::new());
        let store = ImageStore::new(
            Arc::new(DriverConfig {
                state_dir: state.path().to_path_buf(),
                ..DriverConfig::default()
            }),
            "pve".into(),
            pve.clone(),
            Arc::new(crate::exec::FakeRunner::new()),
            Arc::new(VmidAllocator::default()),
        );
        std::fs::create_dir_all(store.images_dir()).unwrap();
        (store, pve, state)
    }

    #[tokio::test]
    async fn prune_removes_only_unused_idle_images() {
        let (store, pve, _state) = pruning_store();
        let (used, idle, fresh) = (digest('a'), digest('b'), digest('c'));
        for (base, image) in [(9000, &used), (9002, &idle), (9004, &fresh)] {
            marked_template(&pve, GuestKind::Lxc, base, image);
            marked_template(&pve, GuestKind::Vm, base + 1, image);
            store
                .save_record(&ImageRecord {
                    digest: image.clone(),
                    ..ImageRecord::default()
                })
                .unwrap();
        }
        // Not ours: no marker, or a marker from another pool.
        pve.insert_template(GuestKind::Vm, 9006);
        let old = SystemTime::now() - Duration::from_hours(30 * 24);
        for image in [&used, &idle] {
            std::fs::File::options()
                .write(true)
                .open(store.record_path(image).unwrap())
                .unwrap()
                .set_modified(old)
                .unwrap();
        }

        let keep = BTreeSet::from([used.clone()]);
        let pruned = store
            .prune(Box::new(move || Some(keep)), Duration::from_hours(7 * 24))
            .await
            .unwrap();

        assert_eq!(pruned, std::slice::from_ref(&idle));
        let left: BTreeSet<u32> = [9000, 9001, 9004, 9005, 9006].into();
        for vmid in 9000..=9006 {
            assert_eq!(
                pve.guest(vmid).is_some(),
                left.contains(&vmid),
                "VMID {vmid}"
            );
        }
        assert!(!store.record_path(&idle).unwrap().exists());
        assert!(store.record_path(&fresh).unwrap().exists());
    }

    #[tokio::test]
    async fn prune_waits_while_sandboxes_are_created() {
        let (store, pve, _state) = pruning_store();
        marked_template(&pve, GuestKind::Lxc, 9000, &digest('a'));
        let pruned = store
            .prune(Box::new(|| None), Duration::ZERO)
            .await
            .unwrap();
        assert!(pruned.is_empty());
        assert!(pve.guest(9000).is_some());
    }

    #[tokio::test]
    async fn using_an_image_resets_its_idle_time() {
        let (store, _pve, _state) = pruning_store();
        let image = digest('d');
        store
            .save_record(&ImageRecord {
                digest: image.clone(),
                ..ImageRecord::default()
            })
            .unwrap();
        std::fs::File::options()
            .write(true)
            .open(store.record_path(&image).unwrap())
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        store.mark_used(&image);
        let idle = SystemTime::now()
            .duration_since(store.last_used(&image))
            .unwrap();
        assert!(idle < Duration::from_mins(1));
    }

    #[test]
    fn template_sizes() {
        assert_eq!(template_size_gib(0), 2);
        assert_eq!(template_size_gib(32 * 1024 * 1024), 2);
        assert_eq!(template_size_gib(2 * GIB), 7);
    }

    #[test]
    fn parses_qm_disk_import_output() {
        let output =
            "importing disk...\nunused0: successfully imported disk 'local-lvm:vm-9001-disk-0'\n";
        assert_eq!(imported_volume(output), Some("local-lvm:vm-9001-disk-0"));
        assert_eq!(imported_volume("error"), None);
    }

    #[test]
    fn image_files_never_follow_symlinks() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("etc")).unwrap();
        std::fs::write(
            root.path().join("etc/passwd"),
            "node:x:1000:1000::/:/bin/sh\n",
        )
        .unwrap();
        assert!(
            read_image_file(root.path(), "etc/passwd")
                .unwrap()
                .starts_with("node")
        );

        // A hostile image pointing at a host file gets nothing.
        std::os::unix::fs::symlink("/etc/hostname", root.path().join("etc/group")).unwrap();
        assert_eq!(read_image_file(root.path(), "etc/group"), None);

        let other = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/etc", other.path().join("etc")).unwrap();
        assert_eq!(read_image_file(other.path(), "etc/passwd"), None);
        assert_eq!(read_image_file(root.path(), "etc/missing"), None);
    }
}
