//! Image references and the names derived from an image digest.

/// `registry/repo:tag@digest` without its tag and digest: `registry/repo`.
pub fn repository(reference: &str) -> &str {
    let without_digest = reference.split('@').next().unwrap_or(reference);
    // A ':' after the last '/' starts the tag; earlier ones are a port.
    let last_slash = without_digest.rfind('/').map_or(0, |index| index + 1);
    without_digest[last_slash..]
        .find(':')
        .map_or(without_digest, |colon| {
            &without_digest[..last_slash + colon]
        })
}

/// The reference as skopeo accepts it: without a tag next to a digest.
///
/// skopeo refuses `registry/repo:tag@digest` ("Docker references with both a
/// tag and digest are currently not supported"). The digest alone selects the
/// image either way, as it does for Docker and Podman. Other references are
/// unchanged.
pub fn for_skopeo(reference: &str) -> String {
    match reference.split_once('@') {
        Some((name, digest)) => format!("{}@{digest}", repository(name)),
        None => reference.to_string(),
    }
}

/// `docker://repo@sha256:...`: the transport skopeo pulls a pinned image from.
pub fn pinned_source(reference: &str, digest: &str) -> String {
    format!("docker://{}@{digest}", repository(reference))
}

/// The 64 hex characters of a `sha256:` digest, or `None` if malformed.
pub fn digest_hex(digest: &str) -> Option<&str> {
    digest
        .strip_prefix("sha256:")
        .filter(|hex| hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Short, stable name fragment for an image: the first 12 hex digits.
pub fn short_id(digest: &str) -> Option<&str> {
    digest_hex(digest).map(|hex| &hex[..12])
}

/// File name of the normalized archive in template storage.
pub fn archive_name(digest: &str) -> Option<String> {
    short_id(digest).map(|id| format!("openshell-{id}.tar"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIGEST: &str = "sha256:8558c44bacf0fa25b3866e167c6461569275ccd2a401519506741affcb60b9c1";

    #[test]
    fn strips_tags_and_digests_but_not_ports() {
        assert_eq!(
            repository("nvcr.io/nvidia/base/ubuntu:24.04"),
            "nvcr.io/nvidia/base/ubuntu"
        );
        assert_eq!(repository("ubuntu"), "ubuntu");
        assert_eq!(
            repository("localhost:5000/team/agent:1.0"),
            "localhost:5000/team/agent"
        );
        assert_eq!(
            repository("localhost:5000/team/agent"),
            "localhost:5000/team/agent"
        );
        assert_eq!(
            repository(&format!("ghcr.io/a/b:1@{DIGEST}")),
            "ghcr.io/a/b"
        );
    }

    #[test]
    fn skopeo_references_drop_a_tag_next_to_a_digest() {
        assert_eq!(
            for_skopeo(&format!("ghcr.io/astral-sh/uv:0.12.17-python3.12@{DIGEST}")),
            format!("ghcr.io/astral-sh/uv@{DIGEST}")
        );
        assert_eq!(
            for_skopeo(&format!("localhost:5000/team/agent:1.0@{DIGEST}")),
            format!("localhost:5000/team/agent@{DIGEST}")
        );
        assert_eq!(
            for_skopeo(&format!("ghcr.io/a/b@{DIGEST}")),
            format!("ghcr.io/a/b@{DIGEST}")
        );
        assert_eq!(
            for_skopeo("localhost:5000/team/agent:1.0"),
            "localhost:5000/team/agent:1.0"
        );
    }

    #[test]
    fn pins_by_digest() {
        assert_eq!(
            pinned_source("nvcr.io/nvidia/base/ubuntu:24.04", DIGEST),
            format!("docker://nvcr.io/nvidia/base/ubuntu@{DIGEST}")
        );
    }

    #[test]
    fn derived_names() {
        assert_eq!(short_id(DIGEST), Some("8558c44bacf0"));
        assert_eq!(
            archive_name(DIGEST).as_deref(),
            Some("openshell-8558c44bacf0.tar")
        );
        assert_eq!(short_id("sha256:xyz"), None);
        assert_eq!(digest_hex("md5:abc"), None);
    }
}
