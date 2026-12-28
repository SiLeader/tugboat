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

//! Shared helpers for inspecting and expanding `NetworkClassSpec` without creating
//! a dependency from `tugboat-cni-operator` onto `tugboat-resources`.

use crate::manifests::core::v1::{BridgeNetworkSpec, NetworkClassSpec, Node};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::net::IpAddr;

pub const DEFAULT_CNI_VERSION: &str = "1.0.0";
pub const MAX_CNI_CONFIG_BYTES: usize = 64 * 1024;
pub const RESERVED_CNI_ARG_KEYS: &[&str] = &[
    "IgnoreUnknown",
    "K8S_POD_NAMESPACE",
    "K8S_POD_NAME",
    "K8S_POD_INFRA_CONTAINER_ID",
    "K8S_POD_UID",
];

#[derive(Debug, Clone, PartialEq)]
pub enum NetworkConfigSource<'a> {
    RawJson(&'a str),
    ExistingNetwork(&'a str),
    Bridge(&'a BridgeNetworkSpec),
}

pub fn network_config_source(spec: &NetworkClassSpec) -> Option<NetworkConfigSource<'_>> {
    let raw = spec.cni_config.as_deref().filter(|v| !v.trim().is_empty());
    let existing = spec
        .existing_network
        .as_deref()
        .filter(|v| !v.trim().is_empty());
    let bridge = spec.bridge.as_ref();

    match (raw, existing, bridge) {
        (Some(v), None, None) => Some(NetworkConfigSource::RawJson(v)),
        (None, Some(v), None) => Some(NetworkConfigSource::ExistingNetwork(v)),
        (None, None, Some(v)) => Some(NetworkConfigSource::Bridge(v)),
        _ => None,
    }
}

pub fn is_valid_cni_plugin_type(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    if value.contains("..") || value.contains('/') || value.contains('\\') {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'.' || *b == b'_' || *b == b'-')
}

pub fn extract_plugins_from_cni_json(value: &Value) -> Result<Vec<String>, String> {
    let mut plugins = BTreeSet::new();
    let Some(obj) = value.as_object() else {
        return Err("CNI configuration must be a JSON object".to_string());
    };

    if let Some(list) = obj.get("plugins") {
        let Some(arr) = list.as_array() else {
            return Err("CNI conflist 'plugins' must be an array".to_string());
        };
        if arr.is_empty() {
            return Err("CNI conflist 'plugins' must contain at least one plugin".to_string());
        }
        for plugin in arr {
            extract_single_plugin_names(plugin, &mut plugins)?;
        }
    } else {
        extract_single_plugin_names(value, &mut plugins)?;
    }

    Ok(plugins.into_iter().collect())
}

fn extract_single_plugin_names(value: &Value, out: &mut BTreeSet<String>) -> Result<(), String> {
    let Some(obj) = value.as_object() else {
        return Err("CNI plugin entry must be a JSON object".to_string());
    };
    let Some(plugin_type) = obj.get("type").and_then(Value::as_str) else {
        return Err("CNI plugin entry must include string field 'type'".to_string());
    };
    if !is_valid_cni_plugin_type(plugin_type) {
        return Err(format!("invalid CNI plugin type '{plugin_type}'"));
    }
    out.insert(plugin_type.to_string());

    if let Some(ipam_type) = obj
        .get("ipam")
        .and_then(Value::as_object)
        .and_then(|ipam| ipam.get("type"))
        .and_then(Value::as_str)
    {
        if !is_valid_cni_plugin_type(ipam_type) {
            return Err(format!("invalid CNI ipam type '{ipam_type}'"));
        }
        out.insert(ipam_type.to_string());
    }

    if let Some(delegate) = obj.get("delegate") {
        let Some(delegate_obj) = delegate.as_object() else {
            return Err("CNI delegate must be a JSON object".to_string());
        };
        if let Some(delegate_type) = delegate_obj.get("type").and_then(Value::as_str) {
            if !is_valid_cni_plugin_type(delegate_type) {
                return Err(format!("invalid CNI delegate type '{delegate_type}'"));
            }
            out.insert(delegate_type.to_string());
        } else if plugin_type == "flannel" {
            out.insert("bridge".to_string());
        }
        if let Some(ipam_type) = delegate_obj
            .get("ipam")
            .and_then(Value::as_object)
            .and_then(|ipam| ipam.get("type"))
            .and_then(Value::as_str)
        {
            if !is_valid_cni_plugin_type(ipam_type) {
                return Err(format!("invalid CNI delegate ipam type '{ipam_type}'"));
            }
            out.insert(ipam_type.to_string());
        }
    } else if plugin_type == "flannel" {
        out.insert("bridge".to_string());
    }

    Ok(())
}

/// Expand a `BridgeNetworkSpec` into a canonical CNI v1.0.0 `.conflist` JSON value.
pub fn bridge_spec_to_conflist(name: &str, bridge_name: &str, spec: &BridgeNetworkSpec) -> Value {
    let mut routes: Vec<Value> = spec
        .routes
        .iter()
        .map(|route| {
            let mut obj = serde_json::Map::new();
            obj.insert("dst".to_string(), Value::String(route.destination.clone()));
            if let Some(gw) = route.gateway.as_deref().filter(|v| !v.is_empty()) {
                obj.insert("gw".to_string(), Value::String(gw.to_string()));
            }
            Value::Object(obj)
        })
        .collect();
    if routes.is_empty() {
        let is_ipv6 = spec
            .subnet
            .split('/')
            .next()
            .and_then(|ip| ip.parse::<IpAddr>().ok())
            .is_some_and(|ip| ip.is_ipv6());
        let default_dst = if is_ipv6 { "::/0" } else { "0.0.0.0/0" };
        routes.push(json!({ "dst": default_dst }));
    }

    let mut range = serde_json::Map::new();
    range.insert("subnet".to_string(), Value::String(spec.subnet.clone()));
    if let Some(gw) = spec.gateway.as_deref().filter(|v| !v.is_empty()) {
        range.insert("gateway".to_string(), Value::String(gw.to_string()));
    }

    let mut bridge_plugin = serde_json::Map::new();
    bridge_plugin.insert("type".to_string(), Value::String("bridge".to_string()));
    bridge_plugin.insert(
        "bridge".to_string(),
        Value::String(
            spec.bridge
                .as_deref()
                .filter(|v| !v.is_empty())
                .unwrap_or(bridge_name)
                .to_string(),
        ),
    );
    bridge_plugin.insert(
        "isGateway".to_string(),
        Value::Bool(spec.is_gateway.unwrap_or(true)),
    );
    bridge_plugin.insert(
        "ipMasq".to_string(),
        Value::Bool(spec.ip_masquerade.unwrap_or(false)),
    );
    bridge_plugin.insert(
        "hairpinMode".to_string(),
        Value::Bool(spec.hairpin_mode.unwrap_or(true)),
    );
    if let Some(mtu) = spec.mtu {
        bridge_plugin.insert("mtu".to_string(), Value::Number(mtu.into()));
    }
    bridge_plugin.insert(
        "ipam".to_string(),
        json!({
            "type": "host-local",
            "ranges": [[Value::Object(range)]],
            "routes": routes,
        }),
    );

    let mut plugins = vec![Value::Object(bridge_plugin)];
    if spec.port_mappings.unwrap_or(false) {
        plugins.push(json!({
            "type": "portmap",
            "capabilities": { "portMappings": true }
        }));
    }

    json!({
        "cniVersion": DEFAULT_CNI_VERSION,
        "name": name,
        "plugins": plugins,
    })
}

/// Resolve required CNI plugin binaries for a `NetworkClassSpec`.
///
/// For `existing_network`, if `node` is provided, its reported `status.cni_networks`
/// is consulted to obtain the plugin list for that network.
pub fn extract_required_plugins(
    spec: &NetworkClassSpec,
    node: Option<&Node>,
) -> Result<Vec<String>, String> {
    let source = network_config_source(spec).ok_or_else(|| {
        "NetworkClass spec must set exactly one of cniConfig, existingNetwork, or bridge"
            .to_string()
    })?;
    let mut plugins = BTreeSet::new();
    plugins.insert("loopback".to_string());

    match source {
        NetworkConfigSource::RawJson(raw) => {
            if raw.len() > MAX_CNI_CONFIG_BYTES {
                return Err(format!(
                    "cniConfig exceeds maximum allowed size of {MAX_CNI_CONFIG_BYTES} bytes"
                ));
            }
            let value: Value = serde_json::from_str(raw)
                .map_err(|err| format!("invalid cniConfig JSON: {err}"))?;
            for plugin in extract_plugins_from_cni_json(&value)? {
                plugins.insert(plugin);
            }
        }
        NetworkConfigSource::ExistingNetwork(target) => {
            if let Some(node) = node {
                let networks = node
                    .status
                    .as_ref()
                    .map(|status| status.cni_networks.as_slice())
                    .unwrap_or(&[]);
                let matched = if target == "default" {
                    networks.first()
                } else {
                    networks.iter().find(|n| n.name == target)
                };
                if let Some(net) = matched {
                    if !net.ready {
                        return Err(format!(
                            "Node reports existing CNI network '{}' is not ready: {}",
                            net.name, net.message
                        ));
                    }
                    for plugin in &net.plugins {
                        plugins.insert(plugin.clone());
                    }
                } else {
                    return Err(format!(
                        "Node does not advertise existing CNI network '{target}'."
                    ));
                }
            }
        }
        NetworkConfigSource::Bridge(bridge) => {
            plugins.insert("bridge".to_string());
            plugins.insert("host-local".to_string());
            if bridge.port_mappings.unwrap_or(false) {
                plugins.insert("portmap".to_string());
            }
        }
    }

    Ok(plugins.into_iter().collect())
}

pub fn is_valid_cidr(value: &str) -> bool {
    let mut parts = value.split('/');
    let Some(ip) = parts.next() else {
        return false;
    };
    let Some(prefix) = parts.next() else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    let Ok(ip) = ip.parse::<IpAddr>() else {
        return false;
    };
    let Ok(prefix) = prefix.parse::<u8>() else {
        return false;
    };
    match ip {
        IpAddr::V4(_) => prefix <= 32,
        IpAddr::V6(_) => prefix <= 128,
    }
}
