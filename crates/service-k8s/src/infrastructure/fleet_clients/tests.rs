//! Tests of the remote cluster adapter (#712). No test uses the network except
//! the metadata tests, which use a local listener on `127.0.0.1`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use base64::Engine;
use kube::client::Body;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::api::fleet::FleetClusterCredential;

/// A local client whose apiserver always answers 500. The tests never send a request.
fn local_client() -> Client {
    let service = tower::service_fn(|_req: http::Request<Body>| async {
        Ok::<_, std::convert::Infallible>(
            http::Response::builder()
                .status(500)
                .header("content-type", "application/json")
                .body(Body::from(b"{}".to_vec()))
                .unwrap(),
        )
    });
    Client::new(service, "default")
}

/// The message of a cluster port error. Panics when the port gave a cluster.
fn cluster_error(result: Result<&mut dyn FleetCluster, FleetClusterError>) -> String {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(error) => error.0,
    }
}

/// The text of an error. Panics when the call succeeded.
fn text_error<T>(result: Result<T, String>) -> String {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(error) => error,
    }
}

fn b64(text: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(text)
}

/// Counts the calls of the token source.
struct CountingToken(Arc<AtomicUsize>);

impl TokenSource for CountingToken {
    fn token(&self) -> Result<String, String> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok("t".to_string())
    }
}

struct FailingToken;

impl TokenSource for FailingToken {
    fn token(&self) -> Result<String, String> {
        Err("no pod identity".to_string())
    }
}

/// Fails the test when the local cluster reads a token.
struct PanicToken;

impl TokenSource for PanicToken {
    fn token(&self) -> Result<String, String> {
        panic!("the local cluster must not read a token")
    }
}

fn east(server: &str, ca: Option<&str>) -> FleetClusterSpec {
    FleetClusterSpec {
        name: "east".to_string(),
        server: server.to_string(),
        certificate_authority_data: ca.map(str::to_string),
        credential: FleetClusterCredential::WorkloadIdentity,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_cluster_needs_no_token() {
    let mut clusters = KubeFleetClusters::new(
        local_client(),
        tokio::runtime::Handle::current(),
        None,
        &[],
        Arc::new(PanicToken),
    );
    assert!(clusters.cluster("local").is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_cluster_name_is_an_error() {
    let count = Arc::new(AtomicUsize::new(0));
    let mut clusters = KubeFleetClusters::new(
        local_client(),
        tokio::runtime::Handle::current(),
        None,
        &[],
        Arc::new(CountingToken(count.clone())),
    );
    let message = cluster_error(clusters.cluster("east"));
    assert!(message.contains("east"), "{message}");
    assert!(message.contains("not in the registry"), "{message}");
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_error_is_returned_as_cluster_error_with_the_cluster_name() {
    let registry = [east("http://127.0.0.1:9", None)];
    let mut clusters = KubeFleetClusters::new(
        local_client(),
        tokio::runtime::Handle::current(),
        None,
        &registry,
        Arc::new(FailingToken),
    );
    let message = cluster_error(clusters.cluster("east"));
    assert!(message.contains("east"), "{message}");
    assert!(message.contains("no pod identity"), "{message}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bad_certificate_authority_data_is_an_error() {
    let not_base64 = "!!!".to_string();
    let no_certificate = b64("hello");
    let bad_block = b64("-----BEGIN CERTIFICATE-----\n!!!\n-----END CERTIFICATE-----\n");
    for ca in [not_base64, no_certificate, bad_block] {
        let error = text_error(pem_to_der(Some(ca.as_str())));
        assert!(error.starts_with("certificateAuthorityData"), "{error}");

        let registry = [east("http://127.0.0.1:9", Some(ca.as_str()))];
        let count = Arc::new(AtomicUsize::new(0));
        let mut clusters = KubeFleetClusters::new(
            local_client(),
            tokio::runtime::Handle::current(),
            None,
            &registry,
            Arc::new(CountingToken(count)),
        );
        let message = cluster_error(clusters.cluster("east"));
        assert!(message.contains("east"), "{message}");
        assert!(message.contains("certificateAuthorityData"), "{message}");
    }
}

#[test]
fn a_good_certificate_block_decodes_to_der() {
    let pem = b64("-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n");
    assert_eq!(
        pem_to_der(Some(pem.as_str())),
        Ok(Some(Vec::from([Vec::from([1u8, 2, 3])])))
    );
    assert_eq!(pem_to_der(None), Ok(None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_remote_client_is_built_once_and_cached() {
    let registry = [east("http://127.0.0.1:9", None)];
    let count = Arc::new(AtomicUsize::new(0));
    let mut clusters = KubeFleetClusters::new(
        local_client(),
        tokio::runtime::Handle::current(),
        None,
        &registry,
        Arc::new(CountingToken(count.clone())),
    );
    assert!(clusters.cluster("east").is_ok());
    assert!(clusters.cluster("east").is_ok());
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_server_url_is_an_error_with_the_cluster_name() {
    let registry = [east("not a url", None)];
    let mut clusters = KubeFleetClusters::new(
        local_client(),
        tokio::runtime::Handle::current(),
        None,
        &registry,
        Arc::new(CountingToken(Arc::new(AtomicUsize::new(0)))),
    );
    let message = cluster_error(clusters.cluster("east"));
    assert!(message.contains("east"), "{message}");
    assert!(message.contains("bad server url"), "{message}");
}

#[test]
fn access_token_reads_the_field_and_rejects_a_missing_or_empty_one() {
    assert_eq!(
        access_token(&json!({"access_token": "tok-1"})),
        Ok("tok-1".to_string())
    );
    for body in [json!({}), json!({"access_token": ""})] {
        let error = text_error(access_token(&body));
        assert!(error.contains("no access_token"), "{error}");
    }
}

/// Serves one HTTP answer on a local port. Returns the endpoint and a task that
/// gives the request text it read.
async fn serve_once(status: &str, body: &str) -> (String, tokio::task::JoinHandle<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let answer = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut seen: Vec<u8> = Vec::new();
        let mut buf = [0u8; 1024];
        while !seen.windows(4).any(|window| window == b"\r\n\r\n") {
            let n = socket.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            seen.extend_from_slice(&buf[..n]);
        }
        socket.write_all(answer.as_bytes()).await.unwrap();
        socket.shutdown().await.ok();
        String::from_utf8_lossy(&seen).to_string()
    });
    (format!("http://{addr}/token"), task)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metadata_token_source_reads_the_token_with_the_metadata_header() {
    let (endpoint, request) =
        serve_once("200 OK", r#"{"access_token":"tok-1","expires_in":3600}"#).await;
    let source = MetadataTokenSource::with_endpoint(tokio::runtime::Handle::current(), endpoint);
    let token = tokio::task::spawn_blocking(move || source.token())
        .await
        .unwrap();
    assert_eq!(token, Ok("tok-1".to_string()));
    let seen = request.await.unwrap().to_lowercase();
    assert!(seen.contains("metadata-flavor: google"), "{seen}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metadata_token_source_error_texts_hold_no_body() {
    let handle = tokio::runtime::Handle::current();

    let (endpoint, _request) = serve_once("500 Internal Server Error", "secret-body").await;
    let source = MetadataTokenSource::with_endpoint(handle.clone(), endpoint);
    let result = tokio::task::spawn_blocking(move || source.token())
        .await
        .unwrap();
    let error = text_error(result);
    assert!(error.contains("status 500"), "{error}");
    assert!(!error.contains("secret-body"), "{error}");

    let source = MetadataTokenSource::with_endpoint(handle.clone(), "http://127.0.0.1:9/token");
    let result = tokio::task::spawn_blocking(move || source.token())
        .await
        .unwrap();
    let error = text_error(result);
    assert!(error.contains("request failed"), "{error}");

    let (endpoint, _request) = serve_once("200 OK", "not json").await;
    let source = MetadataTokenSource::with_endpoint(handle, endpoint);
    let result = tokio::task::spawn_blocking(move || source.token())
        .await
        .unwrap();
    let error = text_error(result);
    assert!(error.contains("not JSON"), "{error}");
}
