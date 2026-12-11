//! `openshell-driver-proxmox setup`: prepare this node for the driver.
//!
//! Every step checks first and changes only what is missing, so `setup` can
//! be rerun at any time (after an upgrade, say). Nothing here touches guests.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::argv;
use crate::config::DriverConfig;
use crate::exec::Runner;
use crate::runtime;

/// The Proxmox user and token the driver reads the API with.
pub const PVE_USER: &str = "openshell-driver@pve";
pub const PVE_TOKEN_ID: &str = "driver";
const PVE_ROLE: &str = "PVEAuditor";

const MODULES_LOAD_FILE: &str = "/etc/modules-load.d/openshell-proxmox.conf";
const MODULES_LOAD: &str =
    "# openshell-driver-proxmox: host side of guest vsock channels\nvhost_vsock\n";

const GRUB_FILE: &str = "/etc/default/grub.d/openshell-landlock.cfg";
const GRUB_LANDLOCK: &str = "\
# Added by openshell-driver-proxmox setup: enable the Landlock LSM, which
# OpenShell LXC sandboxes need. Delete this file and run update-grub to revert.
GRUB_CMDLINE_LINUX_DEFAULT=\"${GRUB_CMDLINE_LINUX_DEFAULT} lsm=landlock,lockdown,yama,integrity,apparmor\"
";

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Copy of `openshell-proxmox-init` to install into the runtime.
    pub init: PathBuf,
    /// Also turn on Landlock in the host's boot loader (takes a reboot).
    pub enable_landlock: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    #[error("{0}")]
    Step(String),
    #[error(transparent)]
    Runtime(#[from] runtime::RuntimeError),
}

fn step(error: impl std::fmt::Display) -> SetupError {
    SetupError::Step(error.to_string())
}

/// Run every step, printing one line per change.
pub async fn run(
    config: &DriverConfig,
    options: &Options,
    runner: &dyn Runner,
) -> Result<Vec<String>, SetupError> {
    let mut done = Vec::new();
    supervisor_user(config, runner, &mut done).await?;
    vsock_module(runner, &mut done).await?;
    pve_access(config, runner, &mut done).await?;
    let dir = runtime::install(&config.state_dir, &options.init, runner).await?;
    done.push(format!(
        "runtime: OpenShell {} in {}",
        runtime::OPENSHELL_VERSION,
        dir.display()
    ));
    if options.enable_landlock {
        landlock(runner, &mut done).await?;
    }
    Ok(done)
}

async fn supervisor_user(
    config: &DriverConfig,
    runner: &dyn Runner,
    done: &mut Vec<String>,
) -> Result<(), SetupError> {
    let passwd = std::fs::read_to_string("/etc/passwd").map_err(step)?;
    if crate::identity::lookup_user(&passwd, &config.supervisor_user).is_some() {
        return Ok(());
    }
    runner
        .run(
            "useradd",
            argv![
                "--system",
                "--no-create-home",
                "--home-dir",
                "/nonexistent",
                "--shell",
                "/usr/sbin/nologin",
                &config.supervisor_user
            ],
        )
        .await
        .map_err(step)?;
    done.push(format!("created system user {}", config.supervisor_user));
    Ok(())
}

async fn vsock_module(runner: &dyn Runner, done: &mut Vec<String>) -> Result<(), SetupError> {
    if std::fs::read_to_string(MODULES_LOAD_FILE).ok().as_deref() != Some(MODULES_LOAD) {
        write_file(Path::new(MODULES_LOAD_FILE), MODULES_LOAD, 0o644)?;
        done.push(format!("wrote {MODULES_LOAD_FILE}"));
    }
    if !Path::new("/dev/vhost-vsock").exists() {
        runner
            .run("modprobe", argv!["vhost_vsock"])
            .await
            .map_err(step)?;
        done.push("loaded vhost_vsock".into());
    }
    Ok(())
}

#[derive(Deserialize)]
struct Pool {
    poolid: String,
}

#[derive(Deserialize)]
struct User {
    userid: String,
}

#[derive(Deserialize)]
struct Token {
    tokenid: String,
}

#[derive(Deserialize)]
struct NewToken {
    #[serde(rename = "full-tokenid")]
    full_tokenid: String,
    value: String,
}

/// The pool, a read-only user and a token for the driver's API reads.
async fn pve_access(
    config: &DriverConfig,
    runner: &dyn Runner,
    done: &mut Vec<String>,
) -> Result<(), SetupError> {
    let pveum = |args: Vec<String>| async move { runner.run("pveum", args).await.map_err(step) };
    let pools: Vec<Pool> = parse(&pveum(argv!["pool", "list", "--output-format", "json"]).await?)?;
    if !pools.iter().any(|pool| pool.poolid == config.pool) {
        pveum(argv![
            "pool",
            "add",
            &config.pool,
            "--comment",
            "OpenShell sandboxes (managed by openshell-driver-proxmox)"
        ])
        .await?;
        done.push(format!("created pool {}", config.pool));
    }

    let users: Vec<User> = parse(&pveum(argv!["user", "list", "--output-format", "json"]).await?)?;
    if !users.iter().any(|user| user.userid == PVE_USER) {
        pveum(argv![
            "user",
            "add",
            PVE_USER,
            "--comment",
            "openshell-driver-proxmox (read-only)"
        ])
        .await?;
        done.push(format!("created user {PVE_USER}"));
    }

    let full_id = format!("{PVE_USER}!{PVE_TOKEN_ID}");
    let token_file = &config.api.token_file;
    let tokens: Vec<Token> = parse(
        &pveum(argv![
            "user",
            "token",
            "list",
            PVE_USER,
            "--output-format",
            "json"
        ])
        .await?,
    )?;
    let exists = tokens.iter().any(|token| token.tokenid == PVE_TOKEN_ID);
    match (exists, token_file.exists()) {
        (true, true) => {}
        (true, false) => {
            return Err(SetupError::Step(format!(
                "token {full_id} exists but {} is missing; Proxmox shows a token's secret only once. \
                 Remove the token (pveum user token remove {PVE_USER} {PVE_TOKEN_ID}) and rerun setup",
                token_file.display()
            )));
        }
        (false, _) => {
            let created: NewToken = parse(
                &pveum(argv![
                    "user",
                    "token",
                    "add",
                    PVE_USER,
                    PVE_TOKEN_ID,
                    "--privsep",
                    1,
                    "--comment",
                    "openshell-driver-proxmox poller",
                    "--output-format",
                    "json"
                ])
                .await?,
            )?;
            write_file(
                token_file,
                &format!("{}={}\n", created.full_tokenid, created.value),
                0o600,
            )?;
            done.push(format!(
                "created token {full_id} in {}",
                token_file.display()
            ));
        }
    }

    // Read-only access to the pool, for the user and its token. Idempotent.
    let path = format!("/pool/{}", config.pool);
    pveum(argv![
        "acl", "modify", &path, "--users", PVE_USER, "--roles", PVE_ROLE
    ])
    .await?;
    pveum(argv![
        "acl", "modify", &path, "--tokens", &full_id, "--roles", PVE_ROLE
    ])
    .await?;
    Ok(())
}

async fn landlock(runner: &dyn Runner, done: &mut Vec<String>) -> Result<(), SetupError> {
    let lsm = std::fs::read_to_string("/sys/kernel/security/lsm").unwrap_or_default();
    if lsm.split(',').any(|name| name.trim() == "landlock") {
        return Ok(());
    }
    if Path::new("/etc/kernel/proxmox-boot-uuids").exists() {
        return Err(SetupError::Step(
            "this node boots through proxmox-boot-tool: add \
             `lsm=landlock,lockdown,yama,integrity,apparmor` to /etc/kernel/cmdline, \
             run `proxmox-boot-tool refresh` and reboot"
                .into(),
        ));
    }
    if std::fs::read_to_string(GRUB_FILE).ok().as_deref() != Some(GRUB_LANDLOCK) {
        write_file(Path::new(GRUB_FILE), GRUB_LANDLOCK, 0o644)?;
        runner.run("update-grub", Vec::new()).await.map_err(step)?;
        done.push(format!("wrote {GRUB_FILE} and ran update-grub"));
    }
    done.push("Landlock takes effect after a reboot of this node".into());
    Ok(())
}

fn parse<T: for<'de> Deserialize<'de>>(text: &str) -> Result<T, SetupError> {
    serde_json::from_str(text)
        .map_err(|error| SetupError::Step(format!("unexpected pveum output: {error}")))
}

fn write_file(path: &Path, contents: &str, mode: u32) -> Result<(), SetupError> {
    let failed = |error: std::io::Error| SetupError::Step(format!("{}: {error}", path.display()));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(failed)?;
    }
    let temp = path.with_extension("partial");
    std::fs::write(&temp, contents).map_err(failed)?;
    std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(mode)).map_err(failed)?;
    std::fs::rename(&temp, path).map_err(failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::FakeRunner;

    fn config(state: &Path) -> DriverConfig {
        let mut config = DriverConfig {
            state_dir: state.to_path_buf(),
            ..DriverConfig::default()
        };
        config.api.token_file = state.join("pve-token");
        config
    }

    #[tokio::test]
    async fn creates_missing_pool_user_and_token() {
        let state = tempfile::tempdir().unwrap();
        let config = config(state.path());
        // Replies are consumed in call order: pool list, pool add, user list,
        // user add, token list, token add.
        let runner = FakeRunner::new();
        for reply in [
            r#"[{"poolid":"other"}]"#,
            "",
            "[]",
            "",
            "[]",
            r#"{"full-tokenid":"openshell-driver@pve!driver","info":{"privsep":"1"},"value":"s3cret"}"#,
        ] {
            runner.reply(Ok(reply.into()));
        }

        let mut done = Vec::new();
        pve_access(&config, &runner, &mut done).await.unwrap();

        assert_eq!(
            std::fs::read_to_string(&config.api.token_file).unwrap(),
            "openshell-driver@pve!driver=s3cret\n"
        );
        let mode = std::fs::metadata(&config.api.token_file)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let calls = runner.calls();
        assert!(calls[1].starts_with("pveum pool add openshell"));
        assert!(calls[3].starts_with("pveum user add openshell-driver@pve"));
        assert!(
            calls[5].starts_with("pveum user token add openshell-driver@pve driver --privsep 1")
        );
        assert_eq!(
            calls[6],
            "pveum acl modify /pool/openshell --users openshell-driver@pve --roles PVEAuditor"
        );
        assert_eq!(
            calls[7],
            "pveum acl modify /pool/openshell --tokens openshell-driver@pve!driver --roles PVEAuditor"
        );
        assert_eq!(done.len(), 3);
        assert!(!done.iter().any(|line| line.contains("s3cret")));
    }

    #[tokio::test]
    async fn existing_access_changes_nothing() {
        let state = tempfile::tempdir().unwrap();
        let config = config(state.path());
        std::fs::write(&config.api.token_file, "x").unwrap();
        let runner = FakeRunner::new();
        for reply in [
            r#"[{"poolid":"openshell"}]"#,
            r#"[{"userid":"openshell-driver@pve"}]"#,
            r#"[{"tokenid":"driver"}]"#,
        ] {
            runner.reply(Ok(reply.into()));
        }
        let mut done = Vec::new();
        pve_access(&config, &runner, &mut done).await.unwrap();
        assert!(done.is_empty());
        assert_eq!(
            std::fs::read_to_string(&config.api.token_file).unwrap(),
            "x"
        );
        assert_eq!(runner.calls().len(), 5, "three lists and two ACL updates");
    }

    #[tokio::test]
    async fn lost_token_secret_is_an_error() {
        let state = tempfile::tempdir().unwrap();
        let config = config(state.path());
        let runner = FakeRunner::new();
        for reply in [
            r#"[{"poolid":"openshell"}]"#,
            r#"[{"userid":"openshell-driver@pve"}]"#,
            r#"[{"tokenid":"driver"}]"#,
        ] {
            runner.reply(Ok(reply.into()));
        }
        let error = pve_access(&config, &runner, &mut Vec::new())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("pveum user token remove"));
    }
}
