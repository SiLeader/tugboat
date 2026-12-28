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

use crate::error::Error;
use hyper_util::rt::TokioIo;
use rustls::pki_types::pem::PemObject;
use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use sha2::{Digest, Sha256};
use std::io;
use std::path::Path;
use std::sync::Arc;
use tokio::net::{TcpStream, UnixStream};
use tokio::time::{Duration, timeout};
use tokio_rustls::TlsConnector;
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;
use url::Url;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CsiTlsConfig {
    pub ca_cert_path: Option<String>,
    pub client_cert_path: Option<String>,
    pub client_key_path: Option<String>,
    pub server_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsiEndpoint {
    pub uri: String,
    pub tls: Option<CsiTlsConfig>,
    pub allow_insecure_http: bool,
}

impl CsiEndpoint {
    pub fn unix(path: impl Into<String>) -> Self {
        Self {
            uri: path.into(),
            tls: None,
            allow_insecure_http: false,
        }
    }

    pub fn from_uri(
        uri: impl Into<String>,
        tls: Option<CsiTlsConfig>,
        allow_insecure_http: bool,
    ) -> Result<Self, Error> {
        let ep = Self {
            uri: uri.into(),
            tls,
            allow_insecure_http,
        };
        let _ = ep.parse_kind()?;
        Ok(ep)
    }

    pub(crate) fn parse_kind(&self) -> Result<EndpointKind, Error> {
        let trimmed = self.uri.trim();
        if let Some(path) = trimmed.strip_prefix("unix://") {
            return validate_unix_path(trimmed, path).map(EndpointKind::Unix);
        }
        if trimmed.starts_with("https://") {
            let url =
                Url::parse(trimmed).map_err(|_| Error::InvalidSocketPath(trimmed.to_string()))?;
            let host = url
                .host_str()
                .ok_or_else(|| Error::InvalidSocketPath(trimmed.to_string()))?
                .to_string();
            let port = url.port().unwrap_or(443);
            return Ok(EndpointKind::Https {
                uri: trimmed.to_string(),
                host,
                port,
            });
        }
        if trimmed.starts_with("http://") {
            if !self.allow_insecure_http {
                return Err(Error::InsecureHttpDisallowed(trimmed.to_string()));
            }
            let _ =
                Url::parse(trimmed).map_err(|_| Error::InvalidSocketPath(trimmed.to_string()))?;
            return Ok(EndpointKind::Http(trimmed.to_string()));
        }
        if trimmed.contains("://") {
            return Err(Error::InvalidSocketPath(trimmed.to_string()));
        }
        validate_unix_path(trimmed, trimmed).map(EndpointKind::Unix)
    }

    /// Cache key combining endpoint URI and TLS configuration material hash so
    /// certificate rotations or differing mTLS configs never reuse stale channels.
    pub fn cache_key(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.uri.trim().as_bytes());
        hasher.update([u8::from(self.allow_insecure_http)]);
        if let Some(tls) = &self.tls {
            for opt in [
                &tls.ca_cert_path,
                &tls.client_cert_path,
                &tls.client_key_path,
            ] {
                if let Some(v) = opt {
                    hasher.update(v.as_bytes());
                    if let Ok(bytes) = std::fs::read(v) {
                        hasher.update(&bytes);
                    }
                }
                hasher.update([0xff]);
            }
            if let Some(server_name) = &tls.server_name {
                hasher.update(server_name.as_bytes());
            }
            hasher.update([0xff]);
        }
        hex_digest(hasher.finalize())
    }

    pub(crate) async fn cache_key_async(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.uri.trim().as_bytes());
        hasher.update([u8::from(self.allow_insecure_http)]);
        if let Some(tls) = &self.tls {
            for opt in [
                &tls.ca_cert_path,
                &tls.client_cert_path,
                &tls.client_key_path,
            ] {
                if let Some(v) = opt {
                    hasher.update(v.as_bytes());
                    if let Ok(bytes) = tokio::fs::read(v).await {
                        hasher.update(&bytes);
                    }
                }
                hasher.update([0xff]);
            }
            if let Some(server_name) = &tls.server_name {
                hasher.update(server_name.as_bytes());
            }
            hasher.update([0xff]);
        }
        hex_digest(hasher.finalize())
    }

    pub(crate) async fn connect(&self, connect_timeout: Duration) -> Result<Channel, Error> {
        match self.parse_kind()? {
            EndpointKind::Unix(socket_path) => {
                let endpoint = Endpoint::try_from("http://localhost")
                    .expect("static tonic endpoint should be valid");
                let connect_fut = endpoint.connect_with_connector(service_fn(move |_: Uri| {
                    let socket_path = socket_path.clone();
                    async move {
                        let stream = UnixStream::connect(socket_path).await?;
                        Ok::<_, io::Error>(TokioIo::new(stream))
                    }
                }));
                timeout(connect_timeout, connect_fut)
                    .await
                    .map_err(|_| Error::SocketConnectionTimeout)?
                    .map_err(Error::GrpcTransport)
            }
            EndpointKind::Http(uri) => {
                let endpoint = Endpoint::try_from(uri)
                    .map_err(|_| Error::InvalidSocketPath(self.uri.clone()))?;
                timeout(connect_timeout, endpoint.connect())
                    .await
                    .map_err(|_| Error::SocketConnectionTimeout)?
                    .map_err(Error::GrpcTransport)
            }
            EndpointKind::Https { uri, host, port } => {
                let tls_cfg = build_rustls_client_config(self.tls.as_ref()).await?;
                let server_name_str = self
                    .tls
                    .as_ref()
                    .and_then(|t| t.server_name.as_deref())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&host)
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .to_string();
                let server_name = ServerName::try_from(server_name_str.clone()).map_err(|e| {
                    Error::Tls(format!("invalid TLS server name '{server_name_str}': {e}"))
                })?;
                let connector = TlsConnector::from(Arc::new(tls_cfg));
                let endpoint = Endpoint::try_from(uri)
                    .map_err(|_| Error::InvalidSocketPath(self.uri.clone()))?;
                let addr = format!("{host}:{port}");
                let connect_fut = endpoint.connect_with_connector(service_fn(move |_: Uri| {
                    let connector = connector.clone();
                    let server_name = server_name.clone();
                    let addr = addr.clone();
                    async move {
                        let tcp = TcpStream::connect(&addr).await?;
                        let tls_stream = connector.connect(server_name, tcp).await?;
                        Ok::<_, io::Error>(TokioIo::new(tls_stream))
                    }
                }));
                timeout(connect_timeout, connect_fut)
                    .await
                    .map_err(|_| Error::SocketConnectionTimeout)?
                    .map_err(Error::GrpcTransport)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EndpointKind {
    Unix(String),
    Http(String),
    Https {
        uri: String,
        host: String,
        port: u16,
    },
}

fn hex_digest(digest: impl AsRef<[u8]>) -> String {
    let bytes = digest.as_ref();
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

fn validate_unix_path(original: &str, path: &str) -> Result<String, Error> {
    if path.is_empty() || !Path::new(path).is_absolute() {
        return Err(Error::InvalidSocketPath(original.to_string()));
    }
    Ok(path.to_string())
}

#[allow(deprecated)]
async fn build_rustls_client_config(tls: Option<&CsiTlsConfig>) -> Result<ClientConfig, Error> {
    let mut roots = RootCertStore::empty();
    if let Some(ca_path) = tls
        .and_then(|t| t.ca_cert_path.as_deref())
        .filter(|p| !p.is_empty())
    {
        let ca_bytes = tokio::fs::read(ca_path)
            .await
            .map_err(|e| Error::Tls(format!("failed to read CA cert '{ca_path}': {e}")))?;
        let certs = CertificateDer::pem_slice_iter(&ca_bytes)
            .collect::<Result<Vec<CertificateDer<'static>>, _>>()
            .map_err(|e| Error::Tls(format!("failed to parse CA cert '{ca_path}': {e}")))?;
        if certs.is_empty() {
            return Err(Error::Tls(format!("no certificates found in '{ca_path}'")));
        }
        for cert in certs {
            roots
                .add(cert)
                .map_err(|e| Error::Tls(format!("failed to add CA cert '{ca_path}': {e}")))?;
        }
    } else {
        return Err(Error::Tls(
            "https:// CSI endpoint requires tls.ca_cert_path".to_string(),
        ));
    }

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Tls(format!("failed to configure TLS versions: {e}")))?
        .with_root_certificates(roots);

    let client_cert_path = tls
        .and_then(|t| t.client_cert_path.as_deref())
        .filter(|p| !p.is_empty());
    let client_key_path = tls
        .and_then(|t| t.client_key_path.as_deref())
        .filter(|p| !p.is_empty());

    let mut cfg = match (client_cert_path, client_key_path) {
        (Some(cert_path), Some(key_path)) => {
            let cert_bytes = tokio::fs::read(cert_path).await.map_err(|e| {
                Error::Tls(format!("failed to read client cert '{cert_path}': {e}"))
            })?;
            let certs = CertificateDer::pem_slice_iter(&cert_bytes)
                .collect::<Result<Vec<CertificateDer<'static>>, _>>()
                .map_err(|e| {
                    Error::Tls(format!("failed to parse client cert '{cert_path}': {e}"))
                })?;
            let key_bytes = tokio::fs::read(key_path)
                .await
                .map_err(|e| Error::Tls(format!("failed to read client key '{key_path}': {e}")))?;
            let keys = PrivateKeyDer::pem_slice_iter(&key_bytes)
                .collect::<Result<Vec<PrivateKeyDer<'static>>, _>>()
                .map_err(|e| Error::Tls(format!("failed to parse client key '{key_path}': {e}")))?;
            let [key] = keys.as_slice() else {
                return Err(Error::Tls(format!(
                    "expected exactly one private key in '{key_path}', found {}",
                    keys.len()
                )));
            };
            builder
                .with_client_auth_cert(certs, key.clone_key())
                .map_err(|e| Error::Tls(format!("failed to configure mTLS client cert: {e}")))?
        }
        (None, None) => builder.with_no_client_auth(),
        _ => {
            return Err(Error::Tls(
                "client_cert_path and client_key_path must both be set for mTLS".to_string(),
            ));
        }
    };
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    Ok(cfg)
}
