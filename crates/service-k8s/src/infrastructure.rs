//! Infrastructure layer.

pub(crate) mod crd;
#[cfg(feature = "controller")]
pub(crate) mod lease;
pub(crate) mod manifest;
#[cfg(feature = "controller")]
pub(crate) mod resize;
