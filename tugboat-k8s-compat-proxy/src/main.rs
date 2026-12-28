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

use clap::Parser;
use tugboat_k8s_compat_proxy::{ProxyConfig, run_server};

#[derive(Debug, Parser)]
#[command(
    name = "tugboat-k8s-compat-proxy",
    about = "Read-only Kubernetes API compatibility proxy for Tugboat"
)]
struct Args {
    #[arg(long, env = "TUGBOAT_COMPAT_LISTEN", default_value = "127.0.0.1:6443")]
    listen: String,

    #[arg(long, env = "TUGBOAT_APISERVER_URL")]
    apiserver_url: String,

    #[arg(long, env = "TUGBOAT_APISERVER_CA_CERT")]
    apiserver_ca_cert: Option<String>,

    #[arg(long, env = "TUGBOAT_COMPAT_TLS_CERT")]
    tls_cert: Option<String>,

    #[arg(long, env = "TUGBOAT_COMPAT_TLS_KEY")]
    tls_key: Option<String>,
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let args = Args::parse();
    tracing::info!(
        listen = %args.listen,
        apiserver_url = %args.apiserver_url,
        tls = args.tls_cert.is_some(),
        "starting tugboat-k8s-compat-proxy"
    );

    let config = ProxyConfig {
        apiserver_url: args.apiserver_url,
        apiserver_ca_cert: args.apiserver_ca_cert,
        tls_cert: args.tls_cert,
        tls_key: args.tls_key,
    };
    run_server(&args.listen, config).await
}
