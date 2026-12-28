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

use crate::cni::{
    MAX_CNI_CONFIG_BYTES, NetworkConfigSource, RESERVED_CNI_ARG_KEYS,
    extract_plugins_from_cni_json, is_valid_cidr, network_config_source,
};
use crate::manifests::core::v1::{
    BridgeNetworkSpec, ClusterNetworkClass, NetworkClass, NetworkClassSpec, NetworkPortMapping,
    VmNetworkBinding,
};
use crate::validators::Validator;
use std::net::IpAddr;

const MAX_CNI_ARGS_COUNT: usize = 32;
const MAX_CNI_ARG_KEY_LEN: usize = 64;
const MAX_CNI_ARG_VALUE_LEN: usize = 256;
const MAX_IFNAMSIZ: usize = 15;

pub struct NetworkClassSpecValidator;

impl Validator<NetworkClass> for NetworkClassSpecValidator {
    fn validate(&self, value: &NetworkClass) -> bool {
        value.spec.as_ref().is_some_and(validate_network_class_spec)
    }
}

impl Validator<ClusterNetworkClass> for NetworkClassSpecValidator {
    fn validate(&self, value: &ClusterNetworkClass) -> bool {
        value.spec.as_ref().is_some_and(validate_network_class_spec)
    }
}

pub fn validate_network_class_spec(spec: &NetworkClassSpec) -> bool {
    let Some(source) = network_config_source(spec) else {
        return false;
    };

    match source {
        NetworkConfigSource::RawJson(raw) => {
            if raw.len() > MAX_CNI_CONFIG_BYTES {
                return false;
            }
            let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
                return false;
            };
            if extract_plugins_from_cni_json(&value).is_err() {
                return false;
            }
        }
        NetworkConfigSource::ExistingNetwork(name) => {
            if !validate_existing_network_name(name) {
                return false;
            }
        }
        NetworkConfigSource::Bridge(bridge) => {
            if !validate_bridge_spec(bridge) {
                return false;
            }
        }
    }

    if let Some(binding) = spec.binding.as_ref()
        && !validate_binding(binding)
    {
        return false;
    }

    if !validate_cni_args(&spec.cni_args) {
        return false;
    }

    spec.port_mappings.iter().all(validate_port_mapping)
}

fn validate_existing_network_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return false;
    }
    if trimmed.starts_with('.')
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
    {
        return false;
    }
    true
}

fn validate_bridge_spec(bridge: &BridgeNetworkSpec) -> bool {
    if !is_valid_cidr(&bridge.subnet) {
        return false;
    }
    let subnet_ip = bridge
        .subnet
        .split('/')
        .next()
        .and_then(|ip| ip.parse::<IpAddr>().ok());
    if let Some(gw) = bridge.gateway.as_deref().filter(|v| !v.is_empty()) {
        let Ok(gw_ip) = gw.parse::<IpAddr>() else {
            return false;
        };
        if let Some(sub_ip) = subnet_ip
            && sub_ip.is_ipv4() != gw_ip.is_ipv4()
        {
            return false;
        }
    }
    if let Some(name) = bridge.bridge.as_deref().filter(|v| !v.is_empty())
        && (name == "."
            || name == ".."
            || name.len() > MAX_IFNAMSIZ
            || name.contains('/')
            || name.chars().any(|ch| ch.is_whitespace() || ch.is_control()))
    {
        return false;
    }
    let is_ipv6_subnet = subnet_ip.is_some_and(|ip| ip.is_ipv6());
    if let Some(mtu) = bridge.mtu {
        let min_mtu = if is_ipv6_subnet { 1280 } else { 68 };
        if !(min_mtu..=65535).contains(&mtu) {
            return false;
        }
    }
    bridge.routes.iter().all(|route| {
        is_valid_cidr(&route.destination)
            && route
                .gateway
                .as_deref()
                .filter(|v| !v.is_empty())
                .is_none_or(|gw| gw.parse::<IpAddr>().is_ok())
    })
}

fn validate_binding(binding: &VmNetworkBinding) -> bool {
    if let Some(mode) = binding.mode.as_deref()
        && !matches!(mode, "TcRedirect" | "Bridge" | "Masquerade" | "Macvtap")
    {
        return false;
    }
    if let Some(guest_mode) = binding.guest_config_mode.as_deref()
        && !matches!(guest_mode, "Dhcp" | "None")
    {
        return false;
    }
    if let Some(cidr) = binding.masquerade_cidr.as_deref().filter(|v| !v.is_empty())
        && !is_valid_cidr(cidr)
    {
        return false;
    }
    if let Some(mtu) = binding.mtu
        && !(68..=65535).contains(&mtu)
    {
        return false;
    }
    true
}

fn validate_cni_args(args: &std::collections::HashMap<String, String>) -> bool {
    if args.len() > MAX_CNI_ARGS_COUNT {
        return false;
    }
    for (k, v) in args {
        if k.is_empty() || k.len() > MAX_CNI_ARG_KEY_LEN || v.len() > MAX_CNI_ARG_VALUE_LEN {
            return false;
        }
        if RESERVED_CNI_ARG_KEYS
            .iter()
            .any(|reserved| reserved.eq_ignore_ascii_case(k))
        {
            return false;
        }
        if has_forbidden_cni_arg_chars(k) || has_forbidden_cni_arg_chars(v) {
            return false;
        }
    }
    true
}

fn has_forbidden_cni_arg_chars(s: &str) -> bool {
    s.chars()
        .any(|ch| ch == ';' || ch == '=' || ch.is_control())
}

fn validate_port_mapping(pm: &NetworkPortMapping) -> bool {
    if !(1..=65535).contains(&pm.host_port) || !(1..=65535).contains(&pm.container_port) {
        return false;
    }
    if !matches!(
        pm.protocol.to_ascii_lowercase().as_str(),
        "tcp" | "udp" | "sctp"
    ) {
        return false;
    }
    if let Some(ip) = pm.host_ip.as_deref().filter(|v| !v.is_empty())
        && ip.parse::<IpAddr>().is_err()
    {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_bridge_names_and_family_mismatch() {
        for bad in [".", ".."] {
            let spec = BridgeNetworkSpec {
                subnet: "10.10.0.0/24".to_string(),
                bridge: Some(bad.to_string()),
                ..Default::default()
            };
            assert!(!validate_bridge_spec(&spec), "expected {bad:?} to fail");
        }
        let mismatch = BridgeNetworkSpec {
            subnet: "10.10.0.0/24".to_string(),
            gateway: Some("fd00::1".to_string()),
            ..Default::default()
        };
        assert!(!validate_bridge_spec(&mismatch));
    }

    #[test]
    fn rejects_control_chars_in_existing_network_name() {
        assert!(!validate_existing_network_name("net\0name"));
        assert!(!validate_existing_network_name("net\nname"));
        assert!(validate_existing_network_name("tenant-net-1"));
    }
}
