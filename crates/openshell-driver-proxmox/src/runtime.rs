//! The OpenShell runtime binaries that sandboxes run, pinned to the OpenShell
//! release this driver is built against.
//!
//! `openshell-sandbox` and `openshell-supervisor` come from that release on
//! GitHub, verified by SHA-256 (archive and binary). `openshell-proxmox-init`
//! is built with the driver and installed by its package. Each release gets
//! its own directory under `<state_dir>/runtime/`, and `current` points at
//! the one in use.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::argv;
use crate::exec::Runner;

/// The OpenShell release the driver is built against.
///
/// It is also the driver's own version, and must equal the OpenShell crates'
/// tag in `Cargo.toml`: the binaries and the driver share wire types that
/// reject unknown fields.
pub const OPENSHELL_VERSION: &str = env!("CARGO_PKG_VERSION");
const RELEASE_URL: &str = "https://github.com/ai-openshell/openshell/releases/download";
const DOWNLOAD_TIMEOUT: Duration = Duration::from_mins(10);

/// Where the Debian package installs the guest init.
pub const PACKAGED_INIT: &str = "/usr/lib/openshell-driver-proxmox/openshell-proxmox-init";
pub const INIT_BINARY: &str = "openshell-proxmox-init";

/// One binary from the OpenShell release.
#[derive(Debug, Clone, Copy)]
pub struct Asset {
    pub binary: &'static str,
    archive: &'static str,
    archive_sha256: &'static str,
    pub binary_sha256: &'static str,
}

/// `x86_64` binaries of `OPENSHELL_VERSION`. Bump all of these together with
/// the OpenShell tag, from the release's `*-checksums-sha256.txt` files.
pub const ASSETS: [Asset; 2] = [
    Asset {
        binary: "openshell-sandbox",
        archive: "openshell-sandbox-x86_64-unknown-linux-musl.tar.gz",
        archive_sha256: "7e6c96f67a13edbbc6f2c7e15ba449301e8279757e22c9c0bc8c94735d3a994e",
        binary_sha256: "4f32694142b07b8e99fbe7825acb1690da14a1d388d5e945ea89259bfcfff47f",
    },
    Asset {
        binary: "openshell-supervisor",
        archive: "openshell-supervisor-x86_64-unknown-linux-gnu.tar.gz",
        archive_sha256: "a1030aa09f95ef680d671233cf2d7e5e5288eccdde06230855b047de270c095e",
        binary_sha256: "825e45efa4716d70b6277fd9e265d4f994dff42d5c553fe6a7844d6ad8741792",
    },
];

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("download {url}: {message}")]
    Download { url: String, message: String },
    #[error("{path}: SHA-256 is {actual}, expected {expected}")]
    Checksum {
        path: PathBuf,
        expected: String,
        actual: String,
    },
    #[error("{0}")]
    Command(String),
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("SHA-256: {0}")]
    Crypto(String),
}

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> RuntimeError + '_ {
    move |source| RuntimeError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// `<state_dir>/runtime/<version>`.
pub fn version_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("runtime").join(OPENSHELL_VERSION)
}

/// `<state_dir>/runtime/current`, the default `runtime_dir`.
pub fn current_link(state_dir: &Path) -> PathBuf {
    state_dir.join("runtime").join("current")
}

/// What is wrong with a runtime directory; empty when it is complete.
pub fn problems(dir: &Path, init: &Path) -> Vec<String> {
    let mut problems = Vec::new();
    for asset in ASSETS {
        let path = dir.join(asset.binary);
        match sha256_file(&path) {
            Ok(actual) if actual == asset.binary_sha256 => {}
            Ok(_) => problems.push(format!(
                "{} is not the OpenShell {OPENSHELL_VERSION} build",
                path.display()
            )),
            Err(error) => problems.push(error.to_string()),
        }
    }
    let installed = dir.join(INIT_BINARY);
    match (fs::read(&installed), fs::read(init)) {
        (Ok(have), Ok(want)) if have == want => {}
        (Ok(_), Ok(_)) => problems.push(format!(
            "{} differs from {}",
            installed.display(),
            init.display()
        )),
        (Err(error), _) => problems.push(format!("{}: {error}", installed.display())),
        // Without a reference copy (a source install), presence is enough.
        (Ok(_), Err(_)) => {}
    }
    problems
}

/// Install the pinned runtime for this driver and point `current` at it.
///
/// Does nothing but repoint `current` when the version directory is already
/// complete. Running LXC sandboxes bind-mount the version directory, so a
/// damaged one is moved aside rather than changed in place.
pub async fn install(
    state_dir: &Path,
    init: &Path,
    runner: &dyn Runner,
) -> Result<PathBuf, RuntimeError> {
    let dir = version_dir(state_dir);
    if dir.exists() && problems(&dir, init).is_empty() {
        point_current(state_dir)?;
        return Ok(dir);
    }

    let parent = dir
        .parent()
        .expect("version dir has a parent")
        .to_path_buf();
    let staging = parent.join(format!(".{OPENSHELL_VERSION}.partial"));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).map_err(io(&staging))?;
    set_mode(&parent, 0o755)?;

    for asset in ASSETS {
        let archive = staging.join(asset.archive);
        let url = format!("{RELEASE_URL}/v{OPENSHELL_VERSION}/{}", asset.archive);
        download(&url, &archive).await?;
        expect_sha256(&archive, asset.archive_sha256)?;
        runner
            .run(
                "tar",
                argv![
                    "-xzf",
                    archive.display(),
                    "-C",
                    staging.display(),
                    "--no-same-owner",
                    asset.binary
                ],
            )
            .await
            .map_err(|error| RuntimeError::Command(error.to_string()))?;
        fs::remove_file(&archive).map_err(io(&archive))?;
        let binary = staging.join(asset.binary);
        expect_sha256(&binary, asset.binary_sha256)?;
        set_mode(&binary, 0o755)?;
    }
    let installed_init = staging.join(INIT_BINARY);
    fs::copy(init, &installed_init).map_err(io(init))?;
    set_mode(&installed_init, 0o755)?;
    set_mode(&staging, 0o755)?;

    if dir.exists() {
        let aside = parent.join(format!(
            "{OPENSHELL_VERSION}.replaced-{}",
            std::process::id()
        ));
        fs::rename(&dir, &aside).map_err(io(&dir))?;
        tracing::warn!(old = %aside.display(), "replaced an incomplete runtime directory");
    }
    fs::rename(&staging, &dir).map_err(io(&staging))?;
    point_current(state_dir)?;
    Ok(dir)
}

/// Atomically point `current` at the pinned version.
fn point_current(state_dir: &Path) -> Result<(), RuntimeError> {
    let link = current_link(state_dir);
    if fs::read_link(&link).is_ok_and(|target| target == Path::new(OPENSHELL_VERSION)) {
        return Ok(());
    }
    let temp = link.with_extension("new");
    let _ = fs::remove_file(&temp);
    std::os::unix::fs::symlink(OPENSHELL_VERSION, &temp).map_err(io(&temp))?;
    fs::rename(&temp, &link).map_err(io(&link))
}

async fn download(url: &str, target: &Path) -> Result<(), RuntimeError> {
    let failed = |message: String| RuntimeError::Download {
        url: url.to_string(),
        message,
    };
    openshell_crypto::tls::ensure_default_provider();
    let client = reqwest::Client::builder()
        .timeout(DOWNLOAD_TIMEOUT)
        .https_only(true)
        .build()
        .map_err(|error| failed(error.to_string()))?;
    let mut response = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|error| failed(error.to_string()))?;
    let mut file = fs::File::create(target).map_err(io(target))?;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| failed(error.to_string()))?
    {
        file.write_all(&chunk).map_err(io(target))?;
    }
    file.sync_all().map_err(io(target))
}

fn expect_sha256(path: &Path, expected: &str) -> Result<(), RuntimeError> {
    let actual = sha256_file(path)?;
    if actual == expected {
        Ok(())
    } else {
        Err(RuntimeError::Checksum {
            path: path.to_path_buf(),
            expected: expected.to_string(),
            actual,
        })
    }
}

/// Lowercase hex SHA-256 of a file.
pub fn sha256_file(path: &Path) -> Result<String, RuntimeError> {
    let crypto = |error: openshell_crypto::CryptoError| RuntimeError::Crypto(error.to_string());
    let mut file = fs::File::open(path).map_err(io(path))?;
    let mut digest = openshell_crypto::sha256_digest().map_err(crypto)?;
    let mut buffer = vec![0; 1 << 16];
    loop {
        let read = file.read(&mut buffer).map_err(io(path))?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]).map_err(crypto)?;
    }
    Ok(crate::image::oci::to_hex(&digest.finish().map_err(crypto)?))
}

fn set_mode(path: &Path, mode: u32) -> Result<(), RuntimeError> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(io(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x");
        fs::write(&path, b"abc").unwrap();
        assert_eq!(
            sha256_file(&path).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(expect_sha256(&path, "00").is_err());
    }

    #[test]
    fn reports_missing_and_wrong_binaries() {
        let dir = tempfile::tempdir().unwrap();
        let init = dir.path().join("packaged-init");
        fs::write(&init, b"init").unwrap();
        fs::write(dir.path().join("openshell-sandbox"), b"not it").unwrap();
        fs::write(dir.path().join(INIT_BINARY), b"other init").unwrap();

        let found = problems(dir.path(), &init);
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(found[0].contains("openshell-sandbox is not the OpenShell"));
        assert!(found[1].contains("openshell-supervisor"));
        assert!(found[2].contains("differs from"));
    }

    #[test]
    fn current_points_at_the_pinned_version() {
        let state = tempfile::tempdir().unwrap();
        fs::create_dir_all(version_dir(state.path())).unwrap();
        point_current(state.path()).unwrap();
        point_current(state.path()).unwrap();
        assert_eq!(
            fs::read_link(current_link(state.path())).unwrap(),
            Path::new(OPENSHELL_VERSION)
        );
    }

    #[test]
    fn pinned_version_matches_the_openshell_dependency() {
        let manifest = include_str!("../../../Cargo.toml");
        assert!(
            manifest.contains(&format!("tag = \"v{OPENSHELL_VERSION}\"")),
            "the workspace version must equal the OpenShell tag; bump ASSETS with it"
        );
    }
}
