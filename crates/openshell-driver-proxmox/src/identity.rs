//! The non-root identity the agent runs as.
//!
//! Precedence follows OpenShell's other drivers: the sandbox policy's
//! `run_as_user`/`run_as_group`, then the image's OCI `USER`, then
//! OpenShell's default (1000:1000). Names resolve against the image's own
//! `/etc/passwd` and `/etc/group`, never the host's.

use openshell_core::sandbox_env::{DEFAULT_SANDBOX_GID, DEFAULT_SANDBOX_UID};
use openshell_isolation_interface::contract::ResolvedWorkloadIdentity;

/// Account files read from an image.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ImageAccounts {
    pub passwd: String,
    pub group: String,
}

/// The symbolic selector OpenShell uses for "the image's sandbox account".
const SANDBOX_SELECTOR: &str = "sandbox";

pub fn resolve(
    requested_user: &str,
    requested_group: &str,
    image_user: &str,
    accounts: &ImageAccounts,
    image_digest: &str,
) -> Result<ResolvedWorkloadIdentity, String> {
    let (image_user, image_group) = image_user.split_once(':').unwrap_or((image_user, ""));
    let from_policy = !requested_user.trim().is_empty();
    let user = pick(requested_user, image_user);
    let group = pick(requested_group, image_group);

    let account = (!user.is_empty())
        .then(|| lookup_user(&accounts.passwd, user))
        .flatten();
    let uid = match (user, account) {
        ("", _) => DEFAULT_SANDBOX_UID,
        (_, Some((uid, _))) => uid,
        (name, None) if name == SANDBOX_SELECTOR => DEFAULT_SANDBOX_UID,
        (name, None) => name
            .parse()
            .map_err(|_| format!("user {name:?} does not exist in the image"))?,
    };
    let gid = match group {
        "" => account.map_or(
            if user.is_empty() {
                DEFAULT_SANDBOX_GID
            } else {
                uid
            },
            |(_, gid)| gid,
        ),
        name => match lookup_group(&accounts.group, name) {
            Some(gid) => gid,
            None if name == SANDBOX_SELECTOR => DEFAULT_SANDBOX_GID,
            None => name
                .parse()
                .map_err(|_| format!("group {name:?} does not exist in the image"))?,
        },
    };
    if uid == 0 || gid == 0 {
        return Err("sandboxes cannot run as root; configure a non-root user".into());
    }

    let source = if from_policy {
        "policy"
    } else if user.is_empty() {
        "default"
    } else {
        "image"
    };
    ResolvedWorkloadIdentity::new(uid, gid, Vec::new(), source.into(), image_digest.into())
        .map_err(|error| error.to_string())
}

fn pick<'a>(requested: &'a str, image: &'a str) -> &'a str {
    let requested = requested.trim();
    if requested.is_empty() {
        image.trim()
    } else {
        requested
    }
}

/// `name` (or a numeric uid) in passwd: (uid, primary gid).
pub fn lookup_user(passwd: &str, name: &str) -> Option<(u32, u32)> {
    passwd.lines().find_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        let (uid, gid) = (fields.get(2)?.parse().ok()?, fields.get(3)?.parse().ok()?);
        (fields[0] == name || name.parse::<u32>().ok() == Some(uid)).then_some((uid, gid))
    })
}

fn lookup_group(group: &str, name: &str) -> Option<u32> {
    group.lines().find_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        let gid = fields.get(2)?.parse().ok()?;
        (fields[0] == name || name.parse::<u32>().ok() == Some(gid)).then_some(gid)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accounts() -> ImageAccounts {
        ImageAccounts {
            passwd: "root:x:0:0:root:/root:/bin/bash\nnode:x:1001:1002::/home/node:/bin/sh\n"
                .into(),
            group: "root:x:0:\nnode:x:1002:\nstaff:x:50:\n".into(),
        }
    }

    fn ids(user: &str, group: &str, image_user: &str) -> Result<(u32, u32, String), String> {
        resolve(user, group, image_user, &accounts(), "sha256:x")
            .map(|identity| (identity.uid, identity.gid, identity.source))
    }

    #[test]
    fn precedence_and_lookup() {
        assert_eq!(ids("", "", ""), Ok((1000, 1000, "default".into())));
        assert_eq!(ids("", "", "node"), Ok((1001, 1002, "image".into())));
        assert_eq!(ids("", "", "node:staff"), Ok((1001, 50, "image".into())));
        assert_eq!(ids("2000", "", "node"), Ok((2000, 2000, "policy".into())));
        assert_eq!(ids("node", "3000", ""), Ok((1001, 3000, "policy".into())));
        assert_eq!(ids("sandbox", "", ""), Ok((1000, 1000, "policy".into())));
        assert_eq!(ids("", "", "1001"), Ok((1001, 1002, "image".into())));
    }

    #[test]
    fn refuses_root_and_unknown_names() {
        assert!(ids("", "", "root").is_err());
        assert!(ids("0", "", "").is_err());
        assert!(ids("1000", "root", "").is_err());
        assert!(ids("ghost", "", "").unwrap_err().contains("does not exist"));
        assert!(
            ids("1000", "ghosts", "")
                .unwrap_err()
                .contains("does not exist")
        );
    }
}
