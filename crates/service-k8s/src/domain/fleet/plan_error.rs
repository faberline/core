//! Errors produced during Fleet planning.

use thiserror::Error;

use super::ChildKey;

/// Errors returned by [`plan_fleet`](super::plan_fleet).
#[derive(Debug, Error, PartialEq, Eq)]
pub enum FleetPlanError {
    #[error("duplicate desired target: {0}")]
    DuplicateTarget(ChildKey),
    #[error("duplicate cluster name: {0}")]
    DuplicateCluster(String),
    #[error("cluster name is reserved: {0}")]
    ReservedClusterName(String),
    #[error("entry targets a cluster that is not in the registry: {0}")]
    UnknownCluster(String),
}
