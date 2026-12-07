//! Mediated vGPU support on top of the RM API (RFC #754).
//!
//! Unlike the rest of `rmapi`, nothing here is taken from the original driver: it is the
//! interface a host-side slice adapter needs from RM, written from the RFC and from
//! public symbols of NVIDIA's MIT open-gpu-kernel-modules 580.178.04 SDK headers.

pub mod host_rm;
