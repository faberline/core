//! Remote cluster adapter of the Fleet pass (#685): one kube client for each registry cluster, with the workload identity token of the pod.

#[cfg(test)]
mod tests;
