//! OpenShell compute driver for Proxmox VE.
//!
//! The driver runs on a Proxmox node and gives every OpenShell sandbox its
//! own guest, a QEMU VM by default or an unprivileged LXC container, with no
//! network device. See `docs/architecture.md` for the full picture.

pub mod boundary;
pub mod capabilities;
pub mod config;
pub mod doctor;
pub mod driver;
pub mod exec;
pub mod grpc;
pub mod identity;
pub mod image;
pub mod ownership;
pub mod pve;
pub mod resources;
pub mod runtime;
pub mod setup;
pub mod socket;
pub mod staging;
pub mod status;
pub mod supervisor;
pub mod testing;
pub mod vm;
pub mod watch;

/// Tracing identity for OpenTelemetry export.
pub const TRACING: openshell_otel::ComputeDriverTracing = openshell_otel::compute_driver_tracing!();
