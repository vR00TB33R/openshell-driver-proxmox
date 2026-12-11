//! Per-sandbox `openshell-supervisor`, run by systemd on the host.
//!
//! Each sandbox gets an instance of `openshell-proxmox-supervisor@.service`
//! (see `packaging/systemd`). systemd handles restarts, logging and
//! sandboxing; the driver only writes the unit's inputs and starts or stops
//! it. The supervisor holds the gateway credentials; they never enter the
//! guest.

use std::path::Path;
use std::sync::Arc;

use openshell_core::sandbox_env;

use crate::argv;
use crate::exec::{ExecError, Runner};

/// The systemd unit for one sandbox.
pub fn unit_name(sandbox_id: &str) -> String {
    format!("openshell-proxmox-supervisor@{sandbox_id}.service")
}

/// Everything the supervisor's environment carries. None of it is secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisorEnv<'a> {
    pub sandbox_id: &'a str,
    pub sandbox_name: &'a str,
    pub gateway_endpoint: &'a str,
    /// The gateway CA, copied where the supervisor user can read it.
    pub gateway_ca: Option<&'a Path>,
    /// `MainProcessConfig::encode_driver_spec_base64url` of the sandbox spec.
    pub main_process_spec: &'a str,
    pub uid: u32,
    pub gid: u32,
    pub log_level: &'a str,
    /// Supervisor-owned directory for its sockets and proxy TLS material.
    pub state_dir: &'a Path,
}

impl SupervisorEnv<'_> {
    pub fn variables(&self) -> Vec<(&'static str, String)> {
        let mut variables = vec![
            (
                sandbox_env::ADMITTED_ISOLATION_BACKEND,
                openshell_sandbox_backend::BACKEND_NAME.to_string(),
            ),
            (
                sandbox_env::MAIN_PROCESS_SPEC,
                self.main_process_spec.to_string(),
            ),
            (sandbox_env::ENDPOINT, self.gateway_endpoint.to_string()),
            (sandbox_env::SANDBOX_ID, self.sandbox_id.to_string()),
            (sandbox_env::SANDBOX, self.sandbox_name.to_string()),
            (
                sandbox_env::SSH_SOCKET_PATH,
                self.state_dir.join("ssh.sock").display().to_string(),
            ),
            (
                sandbox_env::PROXY_TLS_DIR,
                self.state_dir.join("proxy-tls").display().to_string(),
            ),
            (sandbox_env::SANDBOX_UID, self.uid.to_string()),
            (sandbox_env::SANDBOX_GID, self.gid.to_string()),
            (sandbox_env::OCI_IMAGE_USER, String::new()),
            (sandbox_env::LOG_LEVEL, self.log_level.to_string()),
            (sandbox_env::TELEMETRY_ENABLED, "false".to_string()),
        ];
        if let Some(ca) = self.gateway_ca {
            variables.push((sandbox_env::TLS_CA, ca.display().to_string()));
        }
        variables
    }

    /// The unit's `EnvironmentFile`, with every value quoted and escaped.
    pub fn render(&self) -> String {
        use std::fmt::Write as _;
        self.variables()
            .into_iter()
            .fold(String::new(), |mut text, (key, value)| {
                let _ = writeln!(text, "{key}=\"{}\"", escape(&value));
                text
            })
    }
}

/// systemd environment-file escaping inside double quotes.
fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '$' => out.push_str("$$"),
            other => out.push(other),
        }
    }
    out
}

/// Start and stop a sandbox's supervisor.
#[async_trait::async_trait]
pub trait SupervisorControl: Send + Sync + 'static {
    async fn start(&self, sandbox_id: &str) -> Result<(), ExecError>;
    async fn stop(&self, sandbox_id: &str) -> Result<(), ExecError>;
    async fn kill(&self, sandbox_id: &str) -> Result<(), ExecError>;
    async fn reset(&self, sandbox_id: &str);
}

#[async_trait::async_trait]
impl SupervisorControl for Supervisors {
    async fn start(&self, sandbox_id: &str) -> Result<(), ExecError> {
        Self::start(self, sandbox_id).await
    }

    async fn stop(&self, sandbox_id: &str) -> Result<(), ExecError> {
        Self::stop(self, sandbox_id).await
    }

    async fn kill(&self, sandbox_id: &str) -> Result<(), ExecError> {
        Self::kill(self, sandbox_id).await
    }

    async fn reset(&self, sandbox_id: &str) {
        Self::reset(self, sandbox_id).await;
    }
}

/// Starts and stops supervisor units with `systemctl`.
pub struct Supervisors {
    runner: Arc<dyn Runner>,
}

impl Supervisors {
    pub fn new(runner: Arc<dyn Runner>) -> Self {
        Self { runner }
    }

    pub async fn start(&self, sandbox_id: &str) -> Result<(), ExecError> {
        self.runner
            .run("systemctl", argv!["start", unit_name(sandbox_id)])
            .await
            .map(drop)
    }

    /// Stop the unit; stopping a unit that is not running succeeds.
    pub async fn stop(&self, sandbox_id: &str) -> Result<(), ExecError> {
        self.runner
            .run("systemctl", argv!["stop", unit_name(sandbox_id)])
            .await
            .map(drop)
    }

    /// End the unit at once, for a sandbox whose guest is already off and
    /// about to be destroyed. A graceful stop would only wait out the
    /// supervisor's shutdown grace (up to 8 s), with no workload left to end.
    /// Killing a unit that is not running succeeds.
    pub async fn kill(&self, sandbox_id: &str) -> Result<(), ExecError> {
        let unit = unit_name(sandbox_id);
        // Fails on an inactive unit, which the stop below then confirms.
        let _ = self
            .runner
            .run("systemctl", argv!["kill", "--signal=SIGKILL", &unit])
            .await;
        self.runner
            .run("systemctl", argv!["stop", &unit])
            .await
            .map(drop)?;
        // A killed unit is left failed; clear it so it does not linger.
        self.reset(sandbox_id).await;
        Ok(())
    }

    /// Forget a failed unit so a later start begins clean.
    pub async fn reset(&self, sandbox_id: &str) {
        let _ = self
            .runner
            .run("systemctl", argv!["reset-failed", unit_name(sandbox_id)])
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::FakeRunner;
    use std::path::PathBuf;

    fn env(state: &Path) -> SupervisorEnv<'_> {
        SupervisorEnv {
            sandbox_id: "sbx-1",
            sandbox_name: "my \"demo\"",
            gateway_endpoint: "https://127.0.0.1:17670",
            gateway_ca: Some(Path::new(
                "/var/lib/openshell-proxmox/sandboxes/sbx-1/state/gateway-ca.pem",
            )),
            main_process_spec: "base64url:eyJ2IjoxfQ",
            uid: 1000,
            gid: 1000,
            log_level: "info",
            state_dir: state,
        }
    }

    #[test]
    fn renders_a_quoted_environment_file() {
        let state = PathBuf::from("/var/lib/openshell-proxmox/sandboxes/sbx-1/state");
        let text = env(&state).render();
        assert!(text.contains("OPENSHELL_SANDBOX_ID=\"sbx-1\"\n"));
        assert!(text.contains("OPENSHELL_SANDBOX=\"my \\\"demo\\\"\"\n"));
        assert!(text.contains(
            "OPENSHELL_SSH_SOCKET_PATH=\"/var/lib/openshell-proxmox/sandboxes/sbx-1/state/ssh.sock\""
        ));
        assert!(text.contains("OPENSHELL_TELEMETRY_ENABLED=\"false\""));
        assert!(text.contains("OPENSHELL_TLS_CA="));
        assert_eq!(text.lines().count(), 13);
    }

    #[test]
    fn escapes_systemd_specials() {
        assert_eq!(escape(r#"a"b\c$d"#), r#"a\"b\\c$$d"#);
        assert_eq!(escape("line\nbreak"), "line\\nbreak");
    }

    #[tokio::test]
    async fn controls_the_instance_unit() {
        let runner = Arc::new(FakeRunner::new());
        let supervisors = Supervisors::new(runner.clone());
        supervisors.start("sbx-1").await.unwrap();
        supervisors.stop("sbx-1").await.unwrap();
        supervisors.reset("sbx-1").await;
        assert_eq!(
            runner.calls(),
            [
                "systemctl start openshell-proxmox-supervisor@sbx-1.service",
                "systemctl stop openshell-proxmox-supervisor@sbx-1.service",
                "systemctl reset-failed openshell-proxmox-supervisor@sbx-1.service",
            ]
        );
    }

    #[tokio::test]
    async fn kill_ends_the_unit_at_once_even_if_it_is_not_running() {
        let runner = Arc::new(FakeRunner::new());
        // `systemctl kill` fails on an inactive unit; that is not an error.
        runner.reply(Err(ExecError::Failed {
            command: "systemctl kill".into(),
            status: "exit status: 1".into(),
            stderr: "Failed to kill unit: Unit is not loaded.".into(),
        }));
        let supervisors = Supervisors::new(runner.clone());
        supervisors.kill("sbx-1").await.unwrap();
        assert_eq!(
            runner.calls(),
            [
                "systemctl kill --signal=SIGKILL openshell-proxmox-supervisor@sbx-1.service",
                "systemctl stop openshell-proxmox-supervisor@sbx-1.service",
                "systemctl reset-failed openshell-proxmox-supervisor@sbx-1.service",
            ]
        );
    }
}
