//! The init's plan: what the driver tells PID 1 about this sandbox run.
//!
//! The plan holds no secrets. Credentials live in the sandbox directory and
//! are read only by `openshell-sandbox`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::paths::{BOOTSTRAP_FILE, SANDBOX_BINARY};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitPlan {
    /// Format version.
    pub v: u32,
    /// Workload identity. Never 0.
    pub uid: u32,
    pub gid: u32,
    /// Workspace directory handed to the runtime, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Guest hostname. Set by the init in VMs; Proxmox sets it for LXC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    /// Environment for `openshell-sandbox` (non-secret runtime settings).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Seconds the runtime gets to stop before the guest powers off anyway.
    #[serde(default = "default_stop_grace")]
    pub stop_grace_secs: u64,
}

const fn default_stop_grace() -> u64 {
    5
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanError(pub String);

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid init plan: {}", self.0)
    }
}

impl std::error::Error for PlanError {}

impl InitPlan {
    pub const VERSION: u32 = 1;

    pub fn parse(json: &[u8]) -> Result<Self, PlanError> {
        let plan: Self = serde_json::from_slice(json).map_err(|e| PlanError(e.to_string()))?;
        plan.validate()?;
        Ok(plan)
    }

    pub fn validate(&self) -> Result<(), PlanError> {
        if self.v != Self::VERSION {
            return Err(PlanError(format!("unsupported version {}", self.v)));
        }
        if self.uid == 0 || self.gid == 0 {
            return Err(PlanError("the workload identity must not be root".into()));
        }
        if let Some(workspace) = &self.workspace
            && (!workspace.starts_with('/') || workspace.contains(".."))
        {
            return Err(PlanError(format!(
                "workspace {workspace:?} must be absolute"
            )));
        }
        if let Some(hostname) = &self.hostname
            && !is_valid_hostname(hostname)
        {
            return Err(PlanError(format!("invalid hostname {hostname:?}")));
        }
        if let Some(key) = self.env.keys().find(|key| !is_valid_env_name(key)) {
            return Err(PlanError(format!("invalid environment name {key:?}")));
        }
        Ok(())
    }

    /// Command line for `openshell-sandbox`.
    pub fn launch_argv(&self) -> Vec<String> {
        let mut argv = vec![
            SANDBOX_BINARY.to_string(),
            "launch-capability-free".to_string(),
            self.uid.to_string(),
            self.gid.to_string(),
            BOOTSTRAP_FILE.to_string(),
        ];
        argv.extend(self.workspace.clone());
        argv
    }
}

fn is_valid_hostname(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && !name.starts_with('-')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn is_valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> InitPlan {
        InitPlan {
            v: InitPlan::VERSION,
            uid: 1000,
            gid: 1000,
            workspace: Some("/sandbox".into()),
            hostname: Some("os-demo".into()),
            env: BTreeMap::from([("OPENSHELL_LOG_LEVEL".into(), "info".into())]),
            stop_grace_secs: 20,
        }
    }

    #[test]
    fn round_trips_and_builds_the_launch_command() {
        let json = serde_json::to_vec(&plan()).unwrap();
        let parsed = InitPlan::parse(&json).unwrap();
        assert_eq!(parsed, plan());
        assert_eq!(
            parsed.launch_argv(),
            [
                "/opt/openshell/bin/openshell-sandbox",
                "launch-capability-free",
                "1000",
                "1000",
                "/.openshell/channel/sandbox/bootstrap.json",
                "/sandbox",
            ]
        );
    }

    #[test]
    fn optional_fields_default() {
        let parsed = InitPlan::parse(br#"{"v":1,"uid":1000,"gid":1000}"#).unwrap();
        assert_eq!(parsed.stop_grace_secs, 5);
        assert!(parsed.env.is_empty());
        assert_eq!(parsed.launch_argv().len(), 5);
    }

    #[test]
    fn rejects_unsafe_plans() {
        let mut root = plan();
        root.uid = 0;
        let mut relative = plan();
        relative.workspace = Some("sandbox".into());
        let mut bad_host = plan();
        bad_host.hostname = Some("a b".into());
        let mut bad_env = plan();
        bad_env.env.insert("BAD=NAME".into(), "x".into());
        let mut future = plan();
        future.v = 2;
        for bad in [root, relative, bad_host, bad_env, future] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
        assert!(InitPlan::parse(br#"{"v":1,"uid":1,"gid":1,"extra":1}"#).is_err());
    }
}
