//! Raw `lxc.*` keys in a container's Proxmox config file.
//!
//! Proxmox exposes raw LXC keys through neither `pct` nor its API, so the
//! driver edits `/etc/pve/nodes/<node>/lxc/<vmid>.conf` the way Proxmox's own
//! tools do: under the per-guest config lock, replaced in one rename.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use rustix::fs::{FlockOperation, flock};

/// Process limit of the container's cgroup, read by `openshell-sandbox`.
pub const PIDS_MAX_KEY: &str = "lxc.cgroup2.pids.max";

/// Set `key: value` in the config's main section (before any `[snapshot]`
/// section), replacing earlier values of the same key.
pub fn set_raw_key(conf: &str, key: &str, value: &str) -> String {
    let mut lines: Vec<&str> = conf.lines().collect();
    let main_end = lines
        .iter()
        .position(|line| line.starts_with('['))
        .unwrap_or(lines.len());
    let prefix = format!("{key}:");
    let mut main: Vec<&str> = lines
        .drain(..main_end)
        .filter(|line| !line.starts_with(&prefix))
        .collect();
    // Keep the blank line that separates the main section from the next one.
    let insert_at = main
        .iter()
        .rposition(|line| !line.trim().is_empty())
        .map_or(0, |index| index + 1);
    let entry = format!("{key}: {value}");
    main.insert(insert_at, &entry);
    main.extend(lines);
    let mut text = main.join("\n");
    text.push('\n');
    text
}

/// Edits container configs on this node.
#[derive(Debug, Clone)]
pub struct LxcConfigFiles {
    conf_dir: PathBuf,
    lock_dir: PathBuf,
}

impl LxcConfigFiles {
    pub fn for_node(node: &str) -> Self {
        Self {
            conf_dir: PathBuf::from(format!("/etc/pve/nodes/{node}/lxc")),
            lock_dir: PathBuf::from("/run/lock/lxc"),
        }
    }

    #[cfg(test)]
    fn at(conf_dir: &Path, lock_dir: &Path) -> Self {
        Self {
            conf_dir: conf_dir.to_path_buf(),
            lock_dir: lock_dir.to_path_buf(),
        }
    }

    /// Set a raw key in container `vmid`'s config (blocking file I/O).
    pub fn set(&self, vmid: u32, key: &str, value: &str) -> std::io::Result<()> {
        fs::create_dir_all(&self.lock_dir)?;
        // The same lock `pct` and the Proxmox API take for this guest.
        let lock = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.lock_dir.join(format!("pve-config-{vmid}.lock")))?;
        flock(&lock, FlockOperation::LockExclusive)?;

        let path = self.conf_dir.join(format!("{vmid}.conf"));
        let updated = set_raw_key(&fs::read_to_string(&path)?, key, value);
        let temp = self
            .conf_dir
            .join(format!("{vmid}.conf.tmp.{}", std::process::id()));
        let written = write_new(&temp, &updated).and_then(|()| fs::rename(&temp, &path));
        if written.is_err() {
            let _ = fs::remove_file(&temp);
        }
        written
    }
}

fn write_new(path: &Path, text: &str) -> std::io::Result<()> {
    let mut file = File::create(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_to_the_main_section() {
        let conf = "arch: amd64\ncores: 2\n";
        assert_eq!(
            set_raw_key(conf, PIDS_MAX_KEY, "4096"),
            "arch: amd64\ncores: 2\nlxc.cgroup2.pids.max: 4096\n"
        );
    }

    #[test]
    fn replaces_an_earlier_value() {
        let conf = "lxc.cgroup2.pids.max: 100\ncores: 2\n";
        assert_eq!(
            set_raw_key(conf, PIDS_MAX_KEY, "4096"),
            "cores: 2\nlxc.cgroup2.pids.max: 4096\n"
        );
    }

    #[test]
    fn leaves_snapshot_sections_alone() {
        let conf = "cores: 2\n\n[snap1]\ncores: 1\nlxc.cgroup2.pids.max: 7\n";
        assert_eq!(
            set_raw_key(conf, PIDS_MAX_KEY, "4096"),
            "cores: 2\nlxc.cgroup2.pids.max: 4096\n\n[snap1]\ncores: 1\nlxc.cgroup2.pids.max: 7\n"
        );
    }

    #[test]
    fn does_not_match_longer_keys() {
        let conf = "lxc.cgroup2.pids.max.extra: 1\n";
        assert_eq!(
            set_raw_key(conf, PIDS_MAX_KEY, "8"),
            "lxc.cgroup2.pids.max.extra: 1\nlxc.cgroup2.pids.max: 8\n"
        );
    }

    #[test]
    fn edits_the_file_under_the_guest_lock() {
        let dir = tempfile::tempdir().unwrap();
        let (conf_dir, lock_dir) = (dir.path().join("lxc"), dir.path().join("lock"));
        fs::create_dir(&conf_dir).unwrap();
        fs::write(conf_dir.join("9005.conf"), "cores: 2\n").unwrap();

        LxcConfigFiles::at(&conf_dir, &lock_dir)
            .set(9005, PIDS_MAX_KEY, "4096")
            .unwrap();

        assert_eq!(
            fs::read_to_string(conf_dir.join("9005.conf")).unwrap(),
            "cores: 2\nlxc.cgroup2.pids.max: 4096\n"
        );
        assert!(lock_dir.join("pve-config-9005.lock").exists());
        assert_eq!(
            fs::read_dir(&conf_dir).unwrap().count(),
            1,
            "no temp file left"
        );
    }

    #[test]
    fn missing_config_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let files = LxcConfigFiles::at(dir.path(), &dir.path().join("lock"));
        assert!(files.set(9005, PIDS_MAX_KEY, "1").is_err());
    }
}
