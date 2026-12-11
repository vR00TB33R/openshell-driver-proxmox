//! Normalize an OCI image archive before Proxmox imports it.
//!
//! Proxmox copies an image's `User`, `Env`, `StopSignal`, `Cmd` and
//! `Entrypoint` into the container config. Sandboxes must instead start our
//! init as root, so the driver rewrites the image config: the entrypoint
//! becomes the init, the other fields are dropped, and their original
//! values are returned as [`ImageMetadata`]. Layers are copied untouched.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Entrypoint of every normalized image.
pub const INIT_ENTRYPOINT: [&str; 2] = ["/opt/openshell/bin/openshell-proxmox-init", "lxc"];

/// Image config fields Proxmox would turn into container settings.
const DROPPED_FIELDS: [&str; 7] = [
    "User",
    "Env",
    "StopSignal",
    "Cmd",
    "Entrypoint",
    "Volumes",
    "WorkingDir",
];

/// Blobs at most this large are read into memory (all JSON documents are).
const SMALL_BLOB: u64 = 4 * 1024 * 1024;

/// What the driver keeps from the original image config.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageMetadata {
    /// Digest of the original image manifest.
    pub manifest_digest: String,
    /// The OCI `User`, e.g. `1000:1000` or `node`. Empty if unset.
    pub user: String,
    /// The OCI `Env` as `KEY=VALUE` entries.
    pub env: Vec<String>,
    pub working_dir: String,
}

#[derive(Debug, thiserror::Error)]
pub enum OciError {
    #[error("I/O error on the image archive: {0}")]
    Io(#[from] std::io::Error),
    #[error("malformed image archive: {0}")]
    Malformed(String),
    #[error("hashing failed: {0}")]
    Hash(String),
}

fn malformed(message: impl Into<String>) -> OciError {
    OciError::Malformed(message.into())
}

/// Rewrite the archive at `source` into `destination`.
pub fn normalize(source: &Path, destination: &Path) -> Result<ImageMetadata, OciError> {
    let small = read_small_entries(source)?;
    let index = parse(&small, "index.json")?;
    let manifest_digest = single_manifest_digest(&index)?;
    let manifest = parse(&small, &blob_path(&manifest_digest)?)?;
    let config_digest = manifest
        .pointer("/config/digest")
        .and_then(Value::as_str)
        .ok_or_else(|| malformed("manifest has no config digest"))?
        .to_string();
    let original_config = parse(&small, &blob_path(&config_digest)?)?;

    let metadata = metadata_of(&original_config, &manifest_digest);
    let (config_bytes, new_config_digest) = encode(&rewrite_config(original_config))?;

    let mut manifest = manifest;
    manifest["config"]["digest"] = json!(new_config_digest);
    manifest["config"]["size"] = json!(config_bytes.len());
    let (manifest_bytes, new_manifest_digest) = encode(&manifest)?;

    let mut index = index;
    index["manifests"][0]["digest"] = json!(new_manifest_digest);
    index["manifests"][0]["size"] = json!(manifest_bytes.len());
    let (index_bytes, _) = encode(&index)?;

    let replaced = [
        "index.json".to_string(),
        blob_path(&manifest_digest)?,
        blob_path(&config_digest)?,
    ];
    let additions = [
        ("index.json".to_string(), index_bytes),
        (blob_path(&new_manifest_digest)?, manifest_bytes),
        (blob_path(&new_config_digest)?, config_bytes),
    ];
    write_archive(source, destination, &replaced, &additions)?;
    Ok(metadata)
}

fn rewrite_config(mut config: Value) -> Value {
    let section = config
        .as_object_mut()
        .map(|root| root.entry("config").or_insert_with(|| json!({})));
    if let Some(Value::Object(section)) = section {
        for field in DROPPED_FIELDS {
            section.remove(field);
        }
        section.insert("Entrypoint".into(), json!(INIT_ENTRYPOINT));
    }
    config
}

fn metadata_of(config: &Value, manifest_digest: &str) -> ImageMetadata {
    let field = |name: &str| config.pointer(&format!("/config/{name}"));
    ImageMetadata {
        manifest_digest: manifest_digest.to_string(),
        user: field("User")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        env: field("Env")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        working_dir: field("WorkingDir")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    }
}

/// The archive must describe exactly one image (a single-platform pull).
fn single_manifest_digest(index: &Value) -> Result<String, OciError> {
    let manifests = index
        .get("manifests")
        .and_then(Value::as_array)
        .ok_or_else(|| malformed("index.json has no manifests"))?;
    match manifests.as_slice() {
        [only] => only
            .get("digest")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| malformed("manifest entry has no digest")),
        _ => Err(malformed(format!(
            "expected one manifest, found {}",
            manifests.len()
        ))),
    }
}

/// `sha256:<hex>` to `blobs/sha256/<hex>`, rejecting anything else.
fn blob_path(digest: &str) -> Result<String, OciError> {
    let hex = digest
        .strip_prefix("sha256:")
        .filter(|hex| hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()))
        .ok_or_else(|| malformed(format!("unsupported digest {digest:?}")))?;
    Ok(format!("blobs/sha256/{hex}"))
}

fn parse(entries: &BTreeMap<String, Vec<u8>>, path: &str) -> Result<Value, OciError> {
    let bytes = entries
        .get(path)
        .ok_or_else(|| malformed(format!("{path} is missing")))?;
    serde_json::from_slice(bytes).map_err(|error| malformed(format!("{path}: {error}")))
}

/// Serialize and return the bytes with their `sha256:` digest.
fn encode(value: &Value) -> Result<(Vec<u8>, String), OciError> {
    let bytes = serde_json::to_vec(value).map_err(|error| malformed(error.to_string()))?;
    let digest =
        openshell_crypto::sha256(&bytes).map_err(|error| OciError::Hash(error.to_string()))?;
    Ok((bytes, format!("sha256:{}", to_hex(&digest))))
}

/// Lowercase hex, as used in OCI digests.
pub fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

fn entry_path<R: Read>(entry: &tar::Entry<'_, R>) -> Result<String, OciError> {
    let path = entry.path()?;
    let text = path
        .to_str()
        .ok_or_else(|| malformed("non-UTF-8 path in archive"))?;
    Ok(text.trim_start_matches("./").to_string())
}

fn read_small_entries(source: &Path) -> Result<BTreeMap<String, Vec<u8>>, OciError> {
    let mut archive = tar::Archive::new(BufReader::new(File::open(source)?));
    let mut small = BTreeMap::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        if entry.header().entry_type().is_file() && entry.size() <= SMALL_BLOB {
            let path = entry_path(&entry)?;
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            small.insert(path, bytes);
        }
    }
    Ok(small)
}

fn write_archive(
    source: &Path,
    destination: &Path,
    replaced: &[String],
    additions: &[(String, Vec<u8>)],
) -> Result<(), OciError> {
    let partial = destination.with_extension("partial");
    {
        let mut output = tar::Builder::new(BufWriter::new(File::create(&partial)?));
        let mut input = tar::Archive::new(BufReader::new(File::open(source)?));
        for entry in input.entries()? {
            let mut entry = entry?;
            let path = entry_path(&entry)?;
            if replaced.contains(&path) {
                continue;
            }
            let mut header = entry.header().clone();
            output.append_data(&mut header, &path, &mut entry)?;
        }
        for (path, bytes) in additions {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            output.append_data(&mut header, path, bytes.as_slice())?;
        }
        output.into_inner()?.flush()?;
    }
    std::fs::rename(&partial, destination)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-layer image archive like `skopeo copy ... oci-archive:` writes.
    fn sample_archive(path: &Path) -> (String, String) {
        let layer = b"pretend this is a gzipped layer".to_vec();
        let (_, layer_digest) = encode_raw(&layer);
        let config = json!({
            "architecture": "amd64", "os": "linux",
            "config": {
                "User": "node", "Env": ["PATH=/usr/bin", "NODE_ENV=production"],
                "Cmd": ["node"], "Entrypoint": ["docker-entrypoint.sh"],
                "WorkingDir": "/app", "StopSignal": "SIGQUIT", "Labels": {"a": "b"}
            },
            "rootfs": {"type": "layers", "diff_ids": []}
        });
        let (config_bytes, config_digest) = encode(&config).unwrap();
        let manifest = json!({
            "schemaVersion": 2,
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json",
                       "digest": config_digest, "size": config_bytes.len()},
            "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                        "digest": layer_digest, "size": layer.len()}]
        });
        let (manifest_bytes, manifest_digest) = encode(&manifest).unwrap();
        let index = json!({"schemaVersion": 2, "manifests": [
            {"mediaType": "application/vnd.oci.image.manifest.v1+json",
             "digest": manifest_digest, "size": manifest_bytes.len()}]});
        let (index_bytes, _) = encode(&index).unwrap();

        let mut builder = tar::Builder::new(File::create(path).unwrap());
        let mut add = |name: &str, bytes: &[u8]| {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, name, bytes).unwrap();
        };
        add("oci-layout", br#"{"imageLayoutVersion":"1.0.0"}"#);
        add("index.json", &index_bytes);
        add(&blob_path(&manifest_digest).unwrap(), &manifest_bytes);
        add(&blob_path(&config_digest).unwrap(), &config_bytes);
        add(&blob_path(&layer_digest).unwrap(), &layer);
        builder.finish().unwrap();
        (manifest_digest, layer_digest)
    }

    fn encode_raw(bytes: &[u8]) -> (Vec<u8>, String) {
        let digest = openshell_crypto::sha256(bytes).unwrap();
        (bytes.to_vec(), format!("sha256:{}", to_hex(&digest)))
    }

    #[test]
    fn normalizes_config_and_keeps_layers() {
        let dir = tempfile::tempdir().unwrap();
        let (source, output) = (dir.path().join("in.tar"), dir.path().join("out.tar"));
        let (original_manifest, layer_digest) = sample_archive(&source);

        let metadata = normalize(&source, &output).unwrap();
        assert_eq!(metadata.manifest_digest, original_manifest);
        assert_eq!(metadata.user, "node");
        assert_eq!(metadata.env, ["PATH=/usr/bin", "NODE_ENV=production"]);
        assert_eq!(metadata.working_dir, "/app");

        // Every digest in the new archive matches its content.
        let entries = read_small_entries(&output).unwrap();
        for (path, bytes) in &entries {
            if let Some(hex) = path.strip_prefix("blobs/sha256/") {
                assert_eq!(encode_raw(bytes).1, format!("sha256:{hex}"), "{path}");
            }
        }
        let index = parse(&entries, "index.json").unwrap();
        let manifest_digest = single_manifest_digest(&index).unwrap();
        let manifest = parse(&entries, &blob_path(&manifest_digest).unwrap()).unwrap();
        assert_eq!(manifest["layers"][0]["digest"], json!(layer_digest));
        assert!(entries.contains_key(&blob_path(&layer_digest).unwrap()));

        let config_digest = manifest["config"]["digest"].as_str().unwrap();
        let config = parse(&entries, &blob_path(config_digest).unwrap()).unwrap();
        assert_eq!(config["config"]["Entrypoint"], json!(INIT_ENTRYPOINT));
        for field in DROPPED_FIELDS
            .iter()
            .filter(|field| **field != "Entrypoint")
        {
            assert!(config["config"].get(*field).is_none(), "{field} survived");
        }
        assert_eq!(
            config["config"]["Labels"],
            json!({"a": "b"}),
            "other fields stay"
        );
        assert_eq!(entries.len(), 5, "old config and manifest are dropped");
    }

    #[test]
    fn rejects_multi_image_archives_and_odd_digests() {
        let index = json!({"manifests": [{"digest": "sha256:a"}, {"digest": "sha256:b"}]});
        assert!(single_manifest_digest(&index).is_err());
        assert!(blob_path("sha512:abcd").is_err());
        assert!(blob_path("sha256:../../etc/passwd").is_err());
    }
}
