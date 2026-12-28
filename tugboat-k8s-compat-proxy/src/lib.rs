// Copyright 2025- SiLeader (Cerussite).
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

pub mod translate;

use actix_web::http::StatusCode;
use actix_web::http::header::AUTHORIZATION;
use actix_web::web::Bytes;
use actix_web::{App, HttpRequest, HttpResponse, HttpServer, web};
use futures::StreamExt;
use reqwest::header::HeaderValue;
use rustls::pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;
use tugboat_resources::manifests::core::v1::{Node, Ship, StorageClass};
use tugboat_resources::manifests::storage::v1::{CsiDriver, CsiNode, VolumeAttachment};

#[derive(Clone, Debug)]
pub struct ProxyConfig {
    pub apiserver_url: String,
    pub apiserver_ca_cert: Option<String>,
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
}

#[derive(Clone)]
pub struct ProxyState {
    pub apiserver_url: String,
    pub http_client: reqwest::Client,
}

impl ProxyState {
    pub fn from_config(config: &ProxyConfig) -> io::Result<Self> {
        let base = config.apiserver_url.trim_end_matches('/').to_string();
        let is_https = base.starts_with("https://");
        let mut builder = reqwest::Client::builder()
            .https_only(is_https)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10));
        if let Some(ca_path) = config
            .apiserver_ca_cert
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            let ca_pem = fs::read(ca_path)?;
            let certs = CertificateDer::pem_slice_iter(&ca_pem)
                .collect::<Result<Vec<CertificateDer<'static>>, _>>()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if certs.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("no certificates found in CA bundle '{ca_path}'"),
                ));
            }
            for cert_der in certs {
                let cert = reqwest::Certificate::from_der(cert_der.as_ref())
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                builder = builder.add_root_certificate(cert);
            }
        }
        let http_client = builder
            .build()
            .map_err(|e| io::Error::other(format!("failed to build upstream client: {e}")))?;
        Ok(Self {
            apiserver_url: base,
            http_client,
        })
    }
}

fn require_bearer(req: &HttpRequest) -> Result<HeaderValue, Box<HttpResponse>> {
    let header_value = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let Some(token) = translate::extract_bearer_token(header_value) else {
        return Err(Box::new(HttpResponse::Unauthorized().json(
            translate::k8s_status(
                401,
                "Unauthorized",
                "missing or invalid Authorization: Bearer token",
            ),
        )));
    };
    HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
        Box::new(HttpResponse::Unauthorized().json(translate::k8s_status(
            401,
            "Unauthorized",
            "invalid Authorization header encoding",
        )))
    })
}

fn build_upstream_url(base: &str, path: &str, query: &str) -> String {
    if query.is_empty() {
        format!("{base}{path}")
    } else {
        format!("{base}{path}?{query}")
    }
}

fn validate_path_segment(seg: &str) -> Result<(), Box<HttpResponse>> {
    let invalid = seg.is_empty()
        || seg == "."
        || seg == ".."
        || seg.chars().any(|ch| {
            matches!(ch, '/' | '\\' | '?' | '#' | '%') || ch.is_whitespace() || ch.is_control()
        });
    if invalid {
        return Err(Box::new(HttpResponse::BadRequest().json(
            translate::k8s_status(400, "BadRequest", "invalid resource path segment"),
        )));
    }
    Ok(())
}

fn is_truthy_watch_pair(pair: &str) -> bool {
    matches!(
        pair,
        "watch=true"
            | "watch=1"
            | "watch=TRUE"
            | "watch=True"
            | "watch=t"
            | "watch=T"
            | "watch=ndJson"
            | "watch=NdJson"
            | "watch=ndjson"
            | "watch"
    )
}

fn is_falsy_watch_pair(pair: &str) -> bool {
    matches!(
        pair,
        "watch=false" | "watch=False" | "watch=FALSE" | "watch=0" | "watch=f" | "watch=F"
    )
}

fn is_watch_request(query: &str) -> bool {
    query.split('&').any(is_truthy_watch_pair)
}

fn normalize_watch_query(query: &str) -> String {
    if query.is_empty() {
        return String::new();
    }
    query
        .split('&')
        .filter(|pair| !is_falsy_watch_pair(pair))
        .map(|pair| {
            if is_truthy_watch_pair(pair) {
                "watch=true"
            } else {
                pair
            }
        })
        .collect::<Vec<_>>()
        .join("&")
}

const MAX_WATCH_LINE_BYTES: usize = 4 * 1024 * 1024;

fn sanitized_bad_gateway(context: &str, err: impl std::fmt::Display) -> HttpResponse {
    warn!("Upstream error during {context}: {err}");
    HttpResponse::BadGateway().json(translate::k8s_status(
        502,
        "BadGateway",
        "upstream API server request failed",
    ))
}

async fn proxy_get_single<T, F>(
    req: &HttpRequest,
    state: &ProxyState,
    upstream_path: &str,
    translate_fn: F,
) -> HttpResponse
where
    T: serde::de::DeserializeOwned,
    F: FnOnce(&T) -> Value,
{
    let auth = match require_bearer(req) {
        Ok(h) => h,
        Err(resp) => return *resp,
    };
    let url = build_upstream_url(&state.apiserver_url, upstream_path, "");
    let resp = match state
        .http_client
        .get(&url)
        .header(reqwest::header::AUTHORIZATION, auth)
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => return sanitized_bad_gateway(upstream_path, err),
    };
    let status = resp.status();
    if !status.is_success() {
        let code = status.as_u16();
        let body = resp.text().await.unwrap_or_default();
        return HttpResponse::build(StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY))
            .json(translate::k8s_status(
                code,
                if code == 404 { "NotFound" } else { "Failure" },
                if code == 404 {
                    "resource not found"
                } else {
                    &body
                },
            ));
    }
    match resp.json::<T>().await {
        Ok(item) => HttpResponse::Ok().json(translate_fn(&item)),
        Err(err) => sanitized_bad_gateway(upstream_path, err),
    }
}

async fn proxy_get_list<T, F>(
    req: &HttpRequest,
    state: &ProxyState,
    upstream_path: &str,
    api_version: &str,
    list_kind: &str,
    translate_fn: F,
) -> HttpResponse
where
    T: serde::de::DeserializeOwned,
    F: Fn(&T) -> Value + Send + Sync + 'static,
{
    let auth = match require_bearer(req) {
        Ok(h) => h,
        Err(resp) => return *resp,
    };
    let query = req.query_string();
    let watch = is_watch_request(query);
    let upstream_query = normalize_watch_query(query);
    let url = build_upstream_url(&state.apiserver_url, upstream_path, &upstream_query);
    let resp = match state
        .http_client
        .get(&url)
        .header(reqwest::header::AUTHORIZATION, auth)
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => return sanitized_bad_gateway(upstream_path, err),
    };
    let status = resp.status();
    if !status.is_success() {
        let code = status.as_u16();
        let body = resp.text().await.unwrap_or_default();
        return HttpResponse::build(StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY))
            .json(translate::k8s_status(code, "Failure", &body));
    }

    if watch {
        // Translate NDJSON watch frames line-by-line into K8s WatchEvent objects.
        // Buffer raw bytes with a bounded line cap so split multi-byte UTF-8 sequences
        // are decoded only once a full line arrives.
        let line_stream = futures::stream::unfold(
            (
                resp.bytes_stream(),
                Vec::<u8>::new(),
                false,
                Arc::new(translate_fn),
            ),
            |(mut byte_stream, mut buf, mut eof, translate_fn)| async move {
                loop {
                    let next_line = if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                        let line_bytes: Vec<u8> = buf.drain(..=pos).collect();
                        Some(line_bytes)
                    } else if eof && !buf.is_empty() {
                        Some(std::mem::take(&mut buf))
                    } else {
                        None
                    };
                    if let Some(line_bytes) = next_line {
                        let line = match std::str::from_utf8(&line_bytes) {
                            Ok(s) => s,
                            Err(err) => {
                                warn!("Skipping invalid UTF-8 watch frame: {err}");
                                continue;
                            }
                        };
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(mut event) = serde_json::from_str::<Value>(trimmed)
                            && let Some(obj_val) = event.get_mut("object")
                            && let Ok(typed) = serde_json::from_value::<T>(obj_val.take())
                        {
                            *obj_val = translate_fn(&typed);
                            let mut out = serde_json::to_vec(&event).unwrap_or_default();
                            out.push(b'\n');
                            return Some((
                                Ok::<Bytes, actix_web::Error>(Bytes::from(out)),
                                (byte_stream, buf, eof, translate_fn),
                            ));
                        }
                        warn!("Skipping watch event that did not match expected resource type");
                        continue;
                    }
                    if eof {
                        return None;
                    }
                    match byte_stream.next().await {
                        Some(Ok(chunk)) => {
                            if buf.len().saturating_add(chunk.len()) > MAX_WATCH_LINE_BYTES {
                                warn!("Terminating watch stream: frame exceeded max line length");
                                return None;
                            }
                            buf.extend_from_slice(&chunk);
                        }
                        Some(Err(_)) => return None,
                        None => eof = true,
                    }
                }
            },
        );
        return HttpResponse::Ok()
            .content_type("application/json")
            .streaming(line_stream);
    }

    let body: Value = match resp.json().await {
        Ok(v) => v,
        Err(err) => return sanitized_bad_gateway(upstream_path, err),
    };
    let rv = body
        .get("metadata")
        .and_then(|m| m.get("resourceVersion"))
        .and_then(Value::as_str);
    let items: Vec<Value> = body
        .get("items")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| serde_json::from_value::<T>(v.clone()).ok())
                .map(|item| translate_fn(&item))
                .collect()
        })
        .unwrap_or_default();
    HttpResponse::Ok().json(translate::k8s_list_with_rv(
        api_version,
        list_kind,
        rv,
        items,
    ))
}

async fn get_version() -> HttpResponse {
    HttpResponse::Ok().json(json!({
        "major": "1",
        "minor": "30",
        "gitVersion": "v1.30.0-tugboat-compat",
    }))
}

async fn get_api_versions() -> HttpResponse {
    HttpResponse::Ok().json(json!({
        "kind": "APIVersions",
        "versions": ["v1"],
    }))
}

async fn get_core_v1_resources() -> HttpResponse {
    HttpResponse::Ok().json(json!({
        "kind": "APIResourceList",
        "apiVersion": "v1",
        "groupVersion": "v1",
        "resources": [
            { "name": "nodes", "singularName": "node", "namespaced": false, "kind": "Node", "verbs": ["get", "list", "watch"] },
            { "name": "pods", "singularName": "pod", "namespaced": true, "kind": "Pod", "verbs": ["get", "list", "watch"] },
        ]
    }))
}

async fn get_api_groups() -> HttpResponse {
    HttpResponse::Ok().json(json!({
        "kind": "APIGroupList",
        "apiVersion": "v1",
        "groups": [
            {
                "name": "storage.k8s.io",
                "versions": [{ "groupVersion": "storage.k8s.io/v1", "version": "v1" }],
                "preferredVersion": { "groupVersion": "storage.k8s.io/v1", "version": "v1" }
            }
        ]
    }))
}

async fn get_storage_v1_resources() -> HttpResponse {
    HttpResponse::Ok().json(json!({
        "kind": "APIResourceList",
        "apiVersion": "v1",
        "groupVersion": "storage.k8s.io/v1",
        "resources": [
            { "name": "csidrivers", "singularName": "csidriver", "namespaced": false, "kind": "CSIDriver", "verbs": ["get", "list", "watch"] },
            { "name": "csinodes", "singularName": "csinode", "namespaced": false, "kind": "CSINode", "verbs": ["get", "list", "watch"] },
            { "name": "volumeattachments", "singularName": "volumeattachment", "namespaced": false, "kind": "VolumeAttachment", "verbs": ["get", "list", "watch"] },
            { "name": "storageclasses", "singularName": "storageclass", "namespaced": false, "kind": "StorageClass", "verbs": ["get", "list", "watch"] },
        ]
    }))
}

async fn list_nodes(req: HttpRequest, state: web::Data<ProxyState>) -> HttpResponse {
    proxy_get_list::<Node, _>(
        &req,
        &state,
        "/api/v1/nodes",
        "v1",
        "NodeList",
        translate::translate_node,
    )
    .await
}

async fn get_node(
    req: HttpRequest,
    state: web::Data<ProxyState>,
    path: web::Path<String>,
) -> HttpResponse {
    let name = path.into_inner();
    if let Err(resp) = validate_path_segment(&name) {
        return *resp;
    }
    proxy_get_single::<Node, _>(
        &req,
        &state,
        &format!("/api/v1/nodes/{name}"),
        translate::translate_node,
    )
    .await
}

async fn list_all_pods(req: HttpRequest, state: web::Data<ProxyState>) -> HttpResponse {
    proxy_get_list::<Ship, _>(
        &req,
        &state,
        "/api/v1/ships",
        "v1",
        "PodList",
        translate::translate_ship_to_pod,
    )
    .await
}

async fn list_namespaced_pods(
    req: HttpRequest,
    state: web::Data<ProxyState>,
    path: web::Path<String>,
) -> HttpResponse {
    let ns = path.into_inner();
    if let Err(resp) = validate_path_segment(&ns) {
        return *resp;
    }
    proxy_get_list::<Ship, _>(
        &req,
        &state,
        &format!("/api/v1/namespaces/{ns}/ships"),
        "v1",
        "PodList",
        translate::translate_ship_to_pod,
    )
    .await
}

async fn get_namespaced_pod(
    req: HttpRequest,
    state: web::Data<ProxyState>,
    path: web::Path<(String, String)>,
) -> HttpResponse {
    let (ns, name) = path.into_inner();
    if let Err(resp) = validate_path_segment(&ns).and_then(|()| validate_path_segment(&name)) {
        return *resp;
    }
    proxy_get_single::<Ship, _>(
        &req,
        &state,
        &format!("/api/v1/namespaces/{ns}/ships/{name}"),
        translate::translate_ship_to_pod,
    )
    .await
}

async fn list_csi_drivers(req: HttpRequest, state: web::Data<ProxyState>) -> HttpResponse {
    proxy_get_list::<CsiDriver, _>(
        &req,
        &state,
        "/apis/storage/v1/csidrivers",
        "storage.k8s.io/v1",
        "CSIDriverList",
        translate::translate_csi_driver,
    )
    .await
}

async fn get_csi_driver(
    req: HttpRequest,
    state: web::Data<ProxyState>,
    path: web::Path<String>,
) -> HttpResponse {
    let name = path.into_inner();
    if let Err(resp) = validate_path_segment(&name) {
        return *resp;
    }
    proxy_get_single::<CsiDriver, _>(
        &req,
        &state,
        &format!("/apis/storage/v1/csidrivers/{name}"),
        translate::translate_csi_driver,
    )
    .await
}

async fn list_csi_nodes(req: HttpRequest, state: web::Data<ProxyState>) -> HttpResponse {
    proxy_get_list::<CsiNode, _>(
        &req,
        &state,
        "/apis/storage/v1/csinodes",
        "storage.k8s.io/v1",
        "CSINodeList",
        translate::translate_csi_node,
    )
    .await
}

async fn get_csi_node(
    req: HttpRequest,
    state: web::Data<ProxyState>,
    path: web::Path<String>,
) -> HttpResponse {
    let name = path.into_inner();
    if let Err(resp) = validate_path_segment(&name) {
        return *resp;
    }
    proxy_get_single::<CsiNode, _>(
        &req,
        &state,
        &format!("/apis/storage/v1/csinodes/{name}"),
        translate::translate_csi_node,
    )
    .await
}

async fn list_volume_attachments(req: HttpRequest, state: web::Data<ProxyState>) -> HttpResponse {
    proxy_get_list::<VolumeAttachment, _>(
        &req,
        &state,
        "/apis/storage/v1/volumeattachments",
        "storage.k8s.io/v1",
        "VolumeAttachmentList",
        translate::translate_volume_attachment,
    )
    .await
}

async fn get_volume_attachment(
    req: HttpRequest,
    state: web::Data<ProxyState>,
    path: web::Path<String>,
) -> HttpResponse {
    let name = path.into_inner();
    if let Err(resp) = validate_path_segment(&name) {
        return *resp;
    }
    proxy_get_single::<VolumeAttachment, _>(
        &req,
        &state,
        &format!("/apis/storage/v1/volumeattachments/{name}"),
        translate::translate_volume_attachment,
    )
    .await
}

async fn list_storage_classes(req: HttpRequest, state: web::Data<ProxyState>) -> HttpResponse {
    proxy_get_list::<StorageClass, _>(
        &req,
        &state,
        "/api/v1/storageclasses",
        "storage.k8s.io/v1",
        "StorageClassList",
        translate::translate_storage_class,
    )
    .await
}

async fn get_storage_class(
    req: HttpRequest,
    state: web::Data<ProxyState>,
    path: web::Path<String>,
) -> HttpResponse {
    let name = path.into_inner();
    if let Err(resp) = validate_path_segment(&name) {
        return *resp;
    }
    proxy_get_single::<StorageClass, _>(
        &req,
        &state,
        &format!("/api/v1/storageclasses/{name}"),
        translate::translate_storage_class,
    )
    .await
}

pub fn configure_routes(cfg: &mut web::ServiceConfig) {
    cfg.route("/version", web::get().to(get_version))
        .route("/api", web::get().to(get_api_versions))
        .route("/api/v1", web::get().to(get_core_v1_resources))
        .route("/apis", web::get().to(get_api_groups))
        .route(
            "/apis/storage.k8s.io/v1",
            web::get().to(get_storage_v1_resources),
        )
        .route("/api/v1/nodes", web::get().to(list_nodes))
        .route("/api/v1/nodes/{name}", web::get().to(get_node))
        .route("/api/v1/pods", web::get().to(list_all_pods))
        .route(
            "/api/v1/namespaces/{namespace}/pods",
            web::get().to(list_namespaced_pods),
        )
        .route(
            "/api/v1/namespaces/{namespace}/pods/{name}",
            web::get().to(get_namespaced_pod),
        )
        .route(
            "/apis/storage.k8s.io/v1/csidrivers",
            web::get().to(list_csi_drivers),
        )
        .route(
            "/apis/storage.k8s.io/v1/csidrivers/{name}",
            web::get().to(get_csi_driver),
        )
        .route(
            "/apis/storage.k8s.io/v1/csinodes",
            web::get().to(list_csi_nodes),
        )
        .route(
            "/apis/storage.k8s.io/v1/csinodes/{name}",
            web::get().to(get_csi_node),
        )
        .route(
            "/apis/storage.k8s.io/v1/volumeattachments",
            web::get().to(list_volume_attachments),
        )
        .route(
            "/apis/storage.k8s.io/v1/volumeattachments/{name}",
            web::get().to(get_volume_attachment),
        )
        .route(
            "/apis/storage.k8s.io/v1/storageclasses",
            web::get().to(list_storage_classes),
        )
        .route(
            "/apis/storage.k8s.io/v1/storageclasses/{name}",
            web::get().to(get_storage_class),
        );
}

#[allow(deprecated)]
fn load_tls_config(cert_path: &str, key_path: &str) -> io::Result<rustls::ServerConfig> {
    let cert_bytes = fs::read(cert_path)?;
    let certs = CertificateDer::pem_slice_iter(&cert_bytes)
        .collect::<Result<Vec<CertificateDer<'static>>, _>>()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let key_bytes = fs::read(key_path)?;
    let keys = PrivateKeyDer::pem_slice_iter(&key_bytes)
        .collect::<Result<Vec<PrivateKeyDer<'static>>, _>>()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let [key] = keys.as_slice() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected exactly one private key, found {}", keys.len()),
        ));
    };
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
        .with_no_client_auth()
        .with_single_cert(certs, key.clone_key())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub async fn run_server(listen_addr: &str, config: ProxyConfig) -> io::Result<()> {
    let state = web::Data::new(ProxyState::from_config(&config)?);
    let server = HttpServer::new(move || {
        App::new()
            .app_data(state.clone())
            .configure(configure_routes)
    });
    match (config.tls_cert.as_deref(), config.tls_key.as_deref()) {
        (Some(cert), Some(key)) => {
            let tls_cfg = load_tls_config(cert, key)?;
            server.bind_rustls_0_23(listen_addr, tls_cfg)?.run().await
        }
        (None, None) => {
            warn!(
                "tugboat-k8s-compat-proxy is listening over plaintext HTTP; configure --tls-cert and --tls-key for production"
            );
            server.bind(listen_addr)?.run().await
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "both --tls-cert and --tls-key must be set together",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::test;

    #[actix_web::test]
    async fn rejects_requests_without_bearer_token() {
        let state = ProxyState::from_config(&ProxyConfig {
            apiserver_url: "https://127.0.0.1:8443".to_string(),
            apiserver_ca_cert: None,
            tls_cert: None,
            tls_key: None,
        })
        .unwrap();
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(state))
                .configure(configure_routes),
        )
        .await;

        let req = test::TestRequest::get().uri("/api/v1/nodes").to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[actix_web::test]
    async fn serves_k8s_discovery_endpoints() {
        let state = ProxyState::from_config(&ProxyConfig {
            apiserver_url: "https://127.0.0.1:8443".to_string(),
            apiserver_ca_cert: None,
            tls_cert: None,
            tls_key: None,
        })
        .unwrap();
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(state))
                .configure(configure_routes),
        )
        .await;

        for path in [
            "/version",
            "/api",
            "/api/v1",
            "/apis",
            "/apis/storage.k8s.io/v1",
        ] {
            let req = test::TestRequest::get().uri(path).to_request();
            let resp = test::call_service(&app, req).await;
            assert_eq!(resp.status(), StatusCode::OK, "failed on {path}");
        }
    }

    #[core::prelude::v1::test]
    fn validates_path_segments_against_traversal_and_injection() {
        for bad in [
            "",
            ".",
            "..",
            "default/secrets",
            "a?watch=true",
            "a#frag",
            "a%2fb",
            "a\\b",
            "a b",
            "a\nb",
        ] {
            assert!(
                validate_path_segment(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
        assert!(validate_path_segment("node-a.example.com").is_ok());
        assert!(validate_path_segment("csi-0123456789abcdef").is_ok());
    }

    #[core::prelude::v1::test]
    fn normalizes_watch_query_variants() {
        assert!(is_watch_request("watch=ndJson"));
        assert!(is_watch_request("watch=1"));
        assert!(is_watch_request("fieldSelector=a=b&watch"));
        assert!(is_watch_request("watch=t"));
        assert!(is_watch_request("watch=T"));
        assert!(!is_watch_request("watch=false"));
        assert!(!is_watch_request("watch=0"));
        assert_eq!(
            normalize_watch_query("fieldSelector=a=b&watch=ndJson"),
            "fieldSelector=a=b&watch=true"
        );
        assert_eq!(normalize_watch_query("watch=1"), "watch=true");
        assert_eq!(normalize_watch_query("watch=t"), "watch=true");
        assert_eq!(normalize_watch_query("watch"), "watch=true");
        assert_eq!(normalize_watch_query("watch=false"), "");
        assert_eq!(
            normalize_watch_query("fieldSelector=a=b&watch=0"),
            "fieldSelector=a=b"
        );
    }
}
