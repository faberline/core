//! Remote cluster adapter of the Fleet pass (#685): one kube client for each registry cluster, with the workload identity token of the pod.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use kube::Client;
use serde_json::Value;

use crate::api::fleet::FleetClusterSpec;
use crate::application::fleet::{FleetCluster, FleetClusterError, FleetClusters};

use super::fleet_cluster::{KubeFleetCluster, LOCAL_CLUSTER_NAME};

/// Source of the token that a remote cluster accepts. The call blocks: call it
/// only from a thread that is not an async worker. The error text holds no token.
pub trait TokenSource: Send + Sync {
    /// The access token, or an error text without any token.
    fn token(&self) -> Result<String, String>;
}

/// The `FleetClusters` adapter of one pass. It caches one client for each
/// remote cluster, so the cache lives only for one pass.
pub struct KubeFleetClusters {
    local: KubeFleetCluster,
    registry: Vec<FleetClusterSpec>,
    handle: tokio::runtime::Handle,
    namespaces: Option<Vec<String>>,
    token: Arc<dyn TokenSource>,
    remote: HashMap<String, KubeFleetCluster>,
}

impl KubeFleetClusters {
    /// Create the adapter from the local client and the registry of the Fleet.
    pub fn new(
        local: Client,
        handle: tokio::runtime::Handle,
        namespaces: Option<Vec<String>>,
        registry: &[FleetClusterSpec],
        token: Arc<dyn TokenSource>,
    ) -> Self {
        Self {
            local: KubeFleetCluster::new(local, handle.clone(), namespaces.clone()),
            registry: registry.to_vec(),
            handle,
            namespaces,
            token,
            remote: HashMap::new(),
        }
    }
}

impl FleetClusters for KubeFleetClusters {
    fn cluster(&mut self, name: &str) -> Result<&mut dyn FleetCluster, FleetClusterError> {
        if name == LOCAL_CLUSTER_NAME {
            return Ok(&mut self.local);
        }
        if !self.remote.contains_key(name) {
            let spec = self
                .registry
                .iter()
                .find(|spec| spec.name == name)
                .cloned()
                .ok_or_else(|| {
                    FleetClusterError(format!("cluster {name} is not in the registry"))
                })?;
            let token = self
                .token
                .token()
                .map_err(|e| FleetClusterError(format!("cluster {name}: token: {e}")))?;
            let client = build_client(&spec, &token, &self.handle)
                .map_err(|e| FleetClusterError(format!("cluster {name}: {e}")))?;
            let adapter = KubeFleetCluster::for_cluster(
                name,
                client,
                self.handle.clone(),
                self.namespaces.clone(),
            );
            self.remote.insert(name.to_string(), adapter);
        }
        self.remote
            .get_mut(name)
            .map(|adapter| adapter as &mut dyn FleetCluster)
            .ok_or_else(|| FleetClusterError(format!("cluster {name} is not in the registry")))
    }
}

fn build_client(
    spec: &FleetClusterSpec,
    token: &str,
    handle: &tokio::runtime::Handle,
) -> Result<Client, String> {
    let uri: http::Uri = spec
        .server
        .parse()
        .map_err(|e| format!("bad server url: {e}"))?;
    let mut config = kube::Config::new(uri);
    config.root_cert = pem_to_der(spec.certificate_authority_data.as_deref())?;
    config.auth_info.token = Some(token.to_string().into());
    let _guard = handle.enter();
    Client::try_from(config).map_err(|e| e.to_string())
}

/// Decode the base64 PEM of a certificate authority into DER blocks.
fn pem_to_der(data: Option<&str>) -> Result<Option<Vec<Vec<u8>>>, String> {
    let Some(encoded) = data else {
        return Ok(None);
    };
    let pem_bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .map_err(|_| "certificateAuthorityData is not base64".to_string())?;
    let pem = String::from_utf8(pem_bytes)
        .map_err(|_| "certificateAuthorityData is not UTF-8 PEM".to_string())?;

    let mut ders = Vec::new();
    let mut block: Option<String> = None;
    for line in pem.lines().map(str::trim) {
        if line == "-----BEGIN CERTIFICATE-----" {
            block = Some(String::new());
        } else if line == "-----END CERTIFICATE-----" {
            if let Some(text) = block.take() {
                let der = base64::engine::general_purpose::STANDARD
                    .decode(text)
                    .map_err(|_| {
                        "certificateAuthorityData has a bad certificate block".to_string()
                    })?;
                ders.push(der);
            }
        } else if let Some(text) = block.as_mut() {
            text.push_str(line);
        }
    }
    if ders.is_empty() {
        return Err("certificateAuthorityData has no certificate".to_string());
    }
    Ok(Some(ders))
}

/// The metadata server of GKE. It gives the access token of the pod identity.
pub const GKE_METADATA_TOKEN_URL: &str =
    "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token";

/// Reads the access token of the pod identity from the metadata server.
pub struct MetadataTokenSource {
    handle: tokio::runtime::Handle,
    endpoint: String,
}

impl MetadataTokenSource {
    /// Read the token from the GKE metadata server.
    pub fn new(handle: tokio::runtime::Handle) -> Self {
        Self::with_endpoint(handle, GKE_METADATA_TOKEN_URL)
    }

    /// Read the token from `endpoint`. Used by the tests.
    pub fn with_endpoint(handle: tokio::runtime::Handle, endpoint: impl Into<String>) -> Self {
        Self {
            handle,
            endpoint: endpoint.into(),
        }
    }
}

impl TokenSource for MetadataTokenSource {
    fn token(&self) -> Result<String, String> {
        self.handle.block_on(fetch_token(&self.endpoint))
    }
}

async fn fetch_token(endpoint: &str) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| "metadata client could not be built".to_string())?;
    let response = client
        .get(endpoint)
        .header("Metadata-Flavor", "Google")
        .send()
        .await
        .map_err(|_| "metadata server request failed".to_string())?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!(
            "metadata server returned status {}",
            status.as_u16()
        ));
    }
    let body: Value = response
        .json()
        .await
        .map_err(|_| "metadata server answer is not JSON".to_string())?;
    access_token(&body)
}

fn access_token(body: &Value) -> Result<String, String> {
    body.get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "metadata server answer has no access_token".to_string())
}

#[cfg(test)]
mod tests;
