//! Cluster registry of a Fleet: the names of the remote clusters that its entries may use.

use super::{FleetEntry, FleetPlanError};

/// The cluster name that means the control-plane cluster. It is not a registry name.
const LOCAL: &str = "local";

/// Check a cluster registry against the entries of a Fleet.
///
/// `names` lists the registered cluster names. The checks run in this order:
/// 1. no name is `local` (`ReservedClusterName`);
/// 2. no name appears twice (`DuplicateCluster`);
/// 3. every entry that targets a cluster other than `local` names a registered
///    cluster (`UnknownCluster`, with the name of the first such entry).
///
/// An entry with no cluster, or with `local`, needs no registry name.
pub fn validate_cluster_registry(
    names: &[&str],
    entries: &[FleetEntry],
) -> Result<(), FleetPlanError> {
    if let Some(name) = names.iter().find(|name| **name == LOCAL) {
        return Err(FleetPlanError::ReservedClusterName((*name).to_string()));
    }
    for (index, name) in names.iter().enumerate() {
        if names[..index].contains(name) {
            return Err(FleetPlanError::DuplicateCluster((*name).to_string()));
        }
    }
    for entry in entries {
        let cluster = entry.target.cluster_name();
        if cluster != LOCAL && !names.contains(&cluster) {
            return Err(FleetPlanError::UnknownCluster(cluster.to_string()));
        }
    }
    Ok(())
}
