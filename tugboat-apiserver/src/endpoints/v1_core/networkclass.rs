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

use crate::data::{ModifyResponse, ReadResponse, StatusResponse};
use crate::endpoints::{
    ListQuery, NamespacedNamePathParams, NamespacedPathParams, resource_handlers,
};
use crate::operator::ApiOperator;
use actix_web::web::{Data, Json, Path, Query};
use actix_web::{HttpResponse, delete, get, patch, post, put};
use tugboat_resources::manifests::core::v1::NetworkClass;

#[utoipa::path(
        responses(
            (status = 200, description = "Resource created", body = NetworkClass),
            (status = 409, description = "Resource already exists", body = StatusResponse),
            (status = 500, description = "Internal server error", body = StatusResponse),
        ),
        params(
            ("namespace" = String, Path, description = "Namespace of the resource"),
        ),
        request_body = NetworkClass
    )]
#[post("/api/v1/namespaces/{namespace}/networkclasses")]
pub(super) async fn handle_networkclass_create(
    path: Path<NamespacedPathParams>,
    json: Json<NetworkClass>,
    operator: Data<ApiOperator>,
) -> Result<ModifyResponse<NetworkClass>, Box<StatusResponse>> {
    let network_class = json.into_inner();
    enforce_namespaced_network_class_policy(&network_class)?;
    resource_handlers::create_namespaced(network_class, path.into_inner().namespace, operator).await
}

fn enforce_namespaced_network_class_policy(
    network_class: &NetworkClass,
) -> Result<(), Box<StatusResponse>> {
    let Some(spec) = network_class.spec.as_ref() else {
        return Ok(());
    };
    if spec
        .cni_config
        .as_deref()
        .is_some_and(|v| !v.trim().is_empty())
        || spec
            .existing_network
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty())
        || spec
            .bridge
            .as_ref()
            .and_then(|b| b.bridge.as_deref())
            .is_some_and(|v| !v.trim().is_empty())
        || !spec.port_mappings.is_empty()
        || spec
            .bridge
            .as_ref()
            .and_then(|b| b.port_mappings)
            .unwrap_or(false)
    {
        return Err(Box::new(StatusResponse::with_all(
            "namespaced NetworkClass only allows managed 'bridge' configuration without explicit bridge name or host portMappings; use ClusterNetworkClass for privileged networking".to_string(),
            "Forbidden".to_string(),
            403,
            None,
        )));
    }
    if let Some(bridge) = spec.bridge.as_ref()
        && (!bridge.routes.is_empty() || !is_private_subnet_cidr(&bridge.subnet))
    {
        return Err(Box::new(StatusResponse::with_all(
            "namespaced NetworkClass bridge only allows private CIDR subnets without custom routes; use ClusterNetworkClass for privileged networking".to_string(),
            "Forbidden".to_string(),
            403,
            None,
        )));
    }
    Ok(())
}

fn is_private_subnet_cidr(cidr: &str) -> bool {
    let Some((ip_str, prefix_str)) = cidr.split_once('/') else {
        return false;
    };
    let Ok(ip) = ip_str.parse::<std::net::IpAddr>() else {
        return false;
    };
    let Ok(prefix) = prefix_str.parse::<u8>() else {
        return false;
    };
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            (o[0] == 10 && prefix >= 8)
                || (o[0] == 172 && (16..=31).contains(&o[1]) && prefix >= 12)
                || (o[0] == 192 && o[1] == 168 && prefix >= 16)
                || (o[0] == 100 && (64..=127).contains(&o[1]) && prefix >= 10)
        }
        std::net::IpAddr::V6(v6) => (v6.segments()[0] & 0xfe00) == 0xfc00 && prefix >= 7,
    }
}

#[utoipa::path(
        responses(
            (status = 200, description = "Resource deleted", body = NetworkClass),
            (status = 404, description = "Resource not found", body = StatusResponse),
            (status = 500, description = "Internal server error", body = StatusResponse),
        ),
        params(
            ("namespace" = String, Path, description = "Namespace of the resource"),
            ("name" = String, Path, description = "Name of the resource"),
        )
    )]
#[delete("/api/v1/namespaces/{namespace}/networkclasses/{name}")]
pub(super) async fn handle_networkclass_delete(
    path: Path<NamespacedNamePathParams>,
    operator: Data<ApiOperator>,
) -> Result<ReadResponse<NetworkClass>, Box<StatusResponse>> {
    let params = path.into_inner();
    resource_handlers::delete_resource::<NetworkClass>(
        &operator,
        Some(params.namespace),
        params.name,
    )
    .await
}

#[utoipa::path(
        responses(
            (status = 200, description = "List of resources", body = [NetworkClass]),
            (status = 500, description = "Internal server error", body = StatusResponse),
        ),
        params(
            ("namespace" = String, Path, description = "Namespace of the resource"),
            ("watch" = Option<String>, Query, description = "Watch for changes"),
            ("resourceVersion" = Option<String>, Query, description = "Resource version to watch from"),
            ("fieldSelector" = Option<String>, Query, description = "Filter by field"),
            ("labelSelector" = Option<String>, Query, description = "Filter by label"),
        )
    )]
#[get("/api/v1/namespaces/{namespace}/networkclasses")]
pub(super) async fn handle_networkclass_list(
    path: Path<NamespacedPathParams>,
    query: Query<ListQuery>,
    operator: Data<ApiOperator>,
) -> Result<HttpResponse, Box<StatusResponse>> {
    resource_handlers::list_resources::<NetworkClass>(
        &operator,
        query.into_inner(),
        Some(path.into_inner().namespace),
    )
    .await
}

#[utoipa::path(
        responses(
            (status = 200, description = "List of resources", body = [NetworkClass]),
            (status = 500, description = "Internal server error", body = StatusResponse),
        ),
        params(
            ("watch" = Option<String>, Query, description = "Watch for changes"),
            ("resourceVersion" = Option<String>, Query, description = "Resource version to watch from"),
            ("fieldSelector" = Option<String>, Query, description = "Filter by field"),
            ("labelSelector" = Option<String>, Query, description = "Filter by label"),
        )
    )]
#[get("/api/v1/networkclasses")]
pub(super) async fn handle_networkclass_list_all(
    query: Query<ListQuery>,
    operator: Data<ApiOperator>,
) -> Result<HttpResponse, Box<StatusResponse>> {
    resource_handlers::list_resources::<NetworkClass>(&operator, query.into_inner(), None).await
}

#[utoipa::path(
        responses(
            (status = 200, description = "Resource details", body = NetworkClass),
            (status = 404, description = "Resource not found", body = StatusResponse),
            (status = 500, description = "Internal server error", body = StatusResponse),
        ),
        params(
            ("namespace" = String, Path, description = "Namespace of the resource"),
            ("name" = String, Path, description = "Name of the resource"),
        )
    )]
#[get("/api/v1/namespaces/{namespace}/networkclasses/{name}")]
pub(super) async fn handle_networkclass_read(
    path: Path<NamespacedNamePathParams>,
    operator: Data<ApiOperator>,
) -> Result<ReadResponse<NetworkClass>, Box<StatusResponse>> {
    let path = path.into_inner();
    resource_handlers::read_resource::<NetworkClass>(&operator, Some(path.namespace), path.name)
        .await
}

#[utoipa::path(
        responses(
            (status = 200, description = "Resource updated", body = NetworkClass),
            (status = 404, description = "Resource not found", body = StatusResponse),
            (status = 500, description = "Internal server error", body = StatusResponse),
        ),
        params(
            ("namespace" = String, Path, description = "Namespace of the resource"),
            ("name" = String, Path, description = "Name of the resource"),
        ),
        request_body = Object
    )]
#[patch("/api/v1/namespaces/{namespace}/networkclasses/{name}/status")]
pub(super) async fn handle_networkclass_status_patch(
    path: Path<NamespacedNamePathParams>,
    patch: Json<serde_json::Map<String, serde_json::Value>>,
    operator: Data<ApiOperator>,
) -> Result<ModifyResponse<NetworkClass>, Box<StatusResponse>> {
    let path = path.into_inner();
    resource_handlers::status_patch_resource::<NetworkClass>(
        &operator,
        Some(path.namespace),
        path.name,
        patch.into_inner(),
    )
    .await
}

#[utoipa::path(
        responses(
            (status = 200, description = "Resource updated", body = NetworkClass),
            (status = 404, description = "Resource not found", body = StatusResponse),
            (status = 500, description = "Internal server error", body = StatusResponse),
        ),
        params(
            ("namespace" = String, Path, description = "Namespace of the resource"),
            ("name" = String, Path, description = "Name of the resource"),
        ),
        request_body = NetworkClass
    )]
#[put("/api/v1/namespaces/{namespace}/networkclasses/{name}/status")]
pub(super) async fn handle_networkclass_status_replace(
    path: Path<NamespacedNamePathParams>,
    replacement: Json<NetworkClass>,
    operator: Data<ApiOperator>,
) -> Result<ModifyResponse<NetworkClass>, Box<StatusResponse>> {
    let path = path.into_inner();
    resource_handlers::status_replace_resource::<NetworkClass>(
        &operator,
        Some(path.namespace),
        path.name,
        replacement.into_inner(),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tugboat_resources::manifests::core::v1::{BridgeNetworkSpec, NetworkClassSpec};

    #[test]
    fn namespaced_network_class_rejects_raw_cni_and_existing_network() {
        let raw = NetworkClass {
            spec: Some(NetworkClassSpec {
                cni_config: Some("{\"cniVersion\":\"1.0.0\",\"name\":\"n\",\"plugins\":[{\"type\":\"host-device\"}]}".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(enforce_namespaced_network_class_policy(&raw).is_err());

        let existing = NetworkClass {
            spec: Some(NetworkClassSpec {
                existing_network: Some("default".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(enforce_namespaced_network_class_policy(&existing).is_err());

        let bridge = NetworkClass {
            spec: Some(NetworkClassSpec {
                bridge: Some(BridgeNetworkSpec {
                    subnet: "10.10.0.0/24".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(enforce_namespaced_network_class_policy(&bridge).is_ok());

        let custom_bridge = NetworkClass {
            spec: Some(NetworkClassSpec {
                bridge: Some(BridgeNetworkSpec {
                    subnet: "10.10.0.0/24".to_string(),
                    bridge: Some("cni0".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(enforce_namespaced_network_class_policy(&custom_bridge).is_err());

        let host_ports = NetworkClass {
            spec: Some(NetworkClassSpec {
                bridge: Some(BridgeNetworkSpec {
                    subnet: "10.10.0.0/24".to_string(),
                    ..Default::default()
                }),
                port_mappings: vec![tugboat_resources::manifests::core::v1::NetworkPortMapping {
                    host_port: 80,
                    container_port: 8080,
                    protocol: "TCP".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(enforce_namespaced_network_class_policy(&host_ports).is_err());

        let bridge_pm_flag = NetworkClass {
            spec: Some(NetworkClassSpec {
                bridge: Some(BridgeNetworkSpec {
                    subnet: "10.10.0.0/24".to_string(),
                    port_mappings: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(enforce_namespaced_network_class_policy(&bridge_pm_flag).is_err());

        let public_cidr = NetworkClass {
            spec: Some(NetworkClassSpec {
                bridge: Some(BridgeNetworkSpec {
                    subnet: "8.8.8.0/24".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(enforce_namespaced_network_class_policy(&public_cidr).is_err());

        let custom_route = NetworkClass {
            spec: Some(NetworkClassSpec {
                bridge: Some(BridgeNetworkSpec {
                    subnet: "10.10.0.0/24".to_string(),
                    routes: vec![tugboat_resources::manifests::core::v1::NetworkClassRoute {
                        destination: "0.0.0.0/0".to_string(),
                        gateway: Some("10.10.0.1".to_string()),
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(enforce_namespaced_network_class_policy(&custom_route).is_err());

        let ula_cidr = NetworkClass {
            spec: Some(NetworkClassSpec {
                bridge: Some(BridgeNetworkSpec {
                    subnet: "fd00:10::/64".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(enforce_namespaced_network_class_policy(&ula_cidr).is_ok());
    }
}
