//! `openshell-driver-proxmox doctor`: read-only checks of everything the
//! driver needs on this node, each with what to do about a failure.

use std::fmt;
use std::path::Path;

use crate::config::{DriverConfig, GuestKind};
use crate::exec::Runner;
use crate::pve::api::ApiClient;
use crate::runtime;
use crate::vm::GUEST_MODULES;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub level: Level,
    pub name: &'static str,
    pub detail: String,
}

impl fmt::Display for Check {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tag = match self.level {
            Level::Ok => " ok ",
            Level::Warn => "warn",
            Level::Fail => "FAIL",
        };
        write!(f, "[{tag}] {}: {}", self.name, self.detail)
    }
}

fn check(level: Level, name: &'static str, detail: impl Into<String>) -> Check {
    Check {
        level,
        name,
        detail: detail.into(),
    }
}

/// Where the host's facts come from; tests point it at a temporary tree.
#[derive(Debug, Clone)]
pub struct Host<'a> {
    pub root: &'a Path,
    pub kernel_release: String,
}

impl Host<'_> {
    fn path(&self, absolute: &str) -> std::path::PathBuf {
        self.root.join(absolute.trim_start_matches('/'))
    }

    fn read(&self, absolute: &str) -> Option<String> {
        std::fs::read_to_string(self.path(absolute)).ok()
    }
}

/// Checks that need only the local filesystem.
pub fn local_checks(config: &DriverConfig, host: &Host<'_>) -> Vec<Check> {
    let vm = config.allowed_guests.contains(&GuestKind::Vm);
    let lxc = config.allowed_guests.contains(&GuestKind::Lxc);
    let mut checks = Vec::new();

    let lsm = host.read("/sys/kernel/security/lsm").unwrap_or_default();
    checks.push(if lsm.split(',').any(|name| name.trim() == "landlock") {
        check(Level::Ok, "landlock", "active on the host")
    } else if lxc {
        check(
            Level::Fail,
            "landlock",
            "not active on the host, and LXC sandboxes need it: run `setup --enable-landlock` and reboot, or drop \"lxc\" from allowed_guests",
        )
    } else {
        check(Level::Ok, "landlock", "not active on the host (only LXC needs it)")
    });

    if vm {
        checks.push(if host.path("/dev/vhost-vsock").exists() {
            check(Level::Ok, "vsock", "/dev/vhost-vsock present")
        } else {
            check(
                Level::Fail,
                "vsock",
                "/dev/vhost-vsock missing: run `setup` (loads vhost_vsock)",
            )
        });
        let kernel = format!("/boot/vmlinuz-{}", host.kernel_release);
        let missing: Vec<&str> = GUEST_MODULES
            .iter()
            .copied()
            .filter(|module| {
                !host
                    .path(&format!("/lib/modules/{}/{module}", host.kernel_release))
                    .exists()
            })
            .collect();
        checks.push(if !host.path(&kernel).exists() {
            check(Level::Fail, "vm kernel", format!("{kernel} missing"))
        } else if !missing.is_empty() {
            check(
                Level::Fail,
                "vm kernel",
                format!("modules missing: {}", missing.join(", ")),
            )
        } else {
            check(
                Level::Ok,
                "vm kernel",
                format!("{kernel} and guest modules"),
            )
        });
    }

    let passwd = host.read("/etc/passwd").unwrap_or_default();
    checks.push(
        if crate::identity::lookup_user(&passwd, &config.supervisor_user).is_some() {
            check(Level::Ok, "supervisor user", config.supervisor_user.clone())
        } else {
            check(
                Level::Fail,
                "supervisor user",
                format!("{} does not exist: run `setup`", config.supervisor_user),
            )
        },
    );

    let unit = "openshell-proxmox-supervisor@.service";
    let installed = [
        "/etc/systemd/system",
        "/usr/lib/systemd/system",
        "/lib/systemd/system",
    ]
    .iter()
    .any(|dir| host.path(&format!("{dir}/{unit}")).exists());
    checks.push(if installed {
        check(Level::Ok, "supervisor unit", unit)
    } else {
        check(
            Level::Fail,
            "supervisor unit",
            format!("{unit} is not installed"),
        )
    });

    let runtime_dir = host.path(&config.runtime_dir.to_string_lossy());
    let problems = runtime::problems(&runtime_dir, &host.path(runtime::PACKAGED_INIT));
    checks.push(if problems.is_empty() {
        check(
            Level::Ok,
            "runtime",
            format!(
                "OpenShell {} in {}",
                runtime::OPENSHELL_VERSION,
                config.runtime_dir.display()
            ),
        )
    } else {
        check(
            Level::Fail,
            "runtime",
            format!("{}; run `setup`", problems.join("; ")),
        )
    });

    for (name, path, secret) in [
        ("gateway CA", config.gateway_ca_file.as_deref(), false),
        ("registry auth", config.registry_auth_file.as_deref(), true),
        ("api token", Some(config.api.token_file.as_path()), true),
    ] {
        let Some(path) = path else { continue };
        checks.push(file_check(host, name, path, secret));
    }
    checks
}

fn file_check(host: &Host<'_>, name: &'static str, path: &Path, secret: bool) -> Check {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(host.path(&path.to_string_lossy())) {
        Err(error) => check(Level::Fail, name, format!("{}: {error}", path.display())),
        Ok(meta) if secret && meta.permissions().mode() & 0o077 != 0 => check(
            Level::Warn,
            name,
            format!(
                "{} is readable by other users; chmod 600 it",
                path.display()
            ),
        ),
        Ok(_) => check(Level::Ok, name, path.display().to_string()),
    }
}

/// Checks that talk to Proxmox and systemd.
pub async fn live_checks(config: &DriverConfig, runner: &dyn Runner) -> Vec<Check> {
    let mut checks = Vec::new();
    checks.push(match ApiClient::new(&config.api) {
        Err(error) => check(Level::Fail, "proxmox api", error.to_string()),
        Ok(api) => match api.list_guests().await {
            Ok(guests) => check(
                Level::Ok,
                "proxmox api",
                format!(
                    "token works; {} guests in pool {}",
                    guests.len(),
                    config.pool
                ),
            ),
            Err(error) => check(Level::Fail, "proxmox api", error.to_string()),
        },
    });

    for storage in [&config.rootfs_storage, &config.template_storage] {
        let status = runner
            .run(
                "pvesm",
                vec!["status".into(), "--storage".into(), storage.clone()],
            )
            .await;
        checks.push(match status {
            Ok(_) => check(Level::Ok, "storage", storage.clone()),
            Err(error) => check(Level::Fail, "storage", format!("{storage}: {error}")),
        });
    }

    for tool in ["skopeo", "mke2fs", "tar", "pct", "qm"] {
        checks.push(if on_path(tool) {
            check(Level::Ok, "tools", tool)
        } else {
            check(Level::Fail, "tools", format!("{tool} is not installed"))
        });
    }

    let active = runner
        .run(
            "systemctl",
            vec![
                "is-active".into(),
                "openshell-driver-proxmox.service".into(),
            ],
        )
        .await
        .is_ok();
    checks.push(if active {
        check(Level::Ok, "service", "openshell-driver-proxmox is running")
    } else {
        check(
            Level::Warn,
            "service",
            "openshell-driver-proxmox is not running: systemctl enable --now openshell-driver-proxmox",
        )
    });
    checks
}

fn on_path(tool: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(tool).is_file()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn host(root: &Path) -> Host<'_> {
        Host {
            root,
            kernel_release: "6.0.0-pve".into(),
        }
    }

    fn levels(checks: &[Check]) -> Vec<(&'static str, Level)> {
        checks.iter().map(|c| (c.name, c.level)).collect()
    }

    #[test]
    fn empty_host_fails_every_requirement() {
        let root = tempfile::tempdir().unwrap();
        let checks = local_checks(&DriverConfig::default(), &host(root.path()));
        assert_eq!(
            levels(&checks),
            [
                ("landlock", Level::Fail),
                ("vsock", Level::Fail),
                ("vm kernel", Level::Fail),
                ("supervisor user", Level::Fail),
                ("supervisor unit", Level::Fail),
                ("runtime", Level::Fail),
                ("gateway CA", Level::Fail),
                ("api token", Level::Fail),
            ]
        );
    }

    #[test]
    fn complete_host_passes() {
        let root = tempfile::tempdir().unwrap();
        let config = DriverConfig::default();
        let put = |path: &str, contents: &[u8]| {
            let path = root.path().join(path.trim_start_matches('/'));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        };
        put(
            "/sys/kernel/security/lsm",
            b"lockdown,capability,landlock,yama",
        );
        put("/dev/vhost-vsock", b"");
        put("/boot/vmlinuz-6.0.0-pve", b"");
        for module in GUEST_MODULES {
            put(&format!("/lib/modules/6.0.0-pve/{module}"), b"");
        }
        put(
            "/etc/passwd",
            b"openshell-supervisor:x:997:988::/nonexistent:/usr/sbin/nologin\n",
        );
        put(
            "/etc/systemd/system/openshell-proxmox-supervisor@.service",
            b"",
        );
        put("/var/lib/openshell/tls/ca.crt", b"");
        put("/etc/openshell-proxmox/pve-token", b"");
        let token = root.path().join("etc/openshell-proxmox/pve-token");
        fs::set_permissions(&token, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();

        let checks = local_checks(&config, &host(root.path()));
        let failing: Vec<_> = checks
            .iter()
            .filter(|c| c.level != Level::Ok)
            .map(ToString::to_string)
            .collect();
        // Only the runtime is missing: it needs the real pinned binaries.
        assert_eq!(failing.len(), 1, "{failing:?}");
        assert!(failing[0].contains("runtime"));
    }

    #[test]
    fn readable_token_is_a_warning() {
        let root = tempfile::tempdir().unwrap();
        let token = root.path().join("token");
        fs::write(&token, b"").unwrap();
        fs::set_permissions(&token, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
        let check = file_check(&host(root.path()), "api token", Path::new("/token"), true);
        assert_eq!(check.level, Level::Warn);
    }

    #[test]
    fn landlock_is_optional_without_lxc() {
        let root = tempfile::tempdir().unwrap();
        let config = DriverConfig {
            allowed_guests: vec![GuestKind::Vm],
            ..DriverConfig::default()
        };
        let checks = local_checks(&config, &host(root.path()));
        assert_eq!(checks[0].level, Level::Ok);
    }
}
