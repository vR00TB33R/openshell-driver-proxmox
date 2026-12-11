//! From OCI image to Proxmox template.

pub mod oci;
pub mod reference;
pub mod store;

use std::time::Duration;

use async_trait::async_trait;

use crate::config::GuestKind;

/// Turns image references into templates ready to clone.
#[async_trait]
pub trait Images: Send + Sync + 'static {
    async fn template(
        &self,
        reference: &str,
        kind: GuestKind,
    ) -> Result<store::Template, store::ImageError>;

    /// Remove images no sandbox uses that have been idle for `unused_for`.
    async fn prune(
        &self,
        in_use: store::InUse,
        unused_for: Duration,
    ) -> Result<Vec<String>, store::ImageError>;
}

#[async_trait]
impl Images for store::ImageStore {
    async fn template(
        &self,
        reference: &str,
        kind: GuestKind,
    ) -> Result<store::Template, store::ImageError> {
        Self::template(self, reference, kind).await
    }

    async fn prune(
        &self,
        in_use: store::InUse,
        unused_for: Duration,
    ) -> Result<Vec<String>, store::ImageError> {
        Self::prune(self, in_use, unused_for).await
    }
}
