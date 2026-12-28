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

use crate::Error;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NormalizedConflist {
    pub cni_version: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cni_versions: Vec<String>,
    pub name: String,
    #[serde(default)]
    pub disable_check: bool,
    pub plugins: Vec<Value>,
}

impl NormalizedConflist {
    pub fn from_json_value(value: Value) -> Result<Self, Error> {
        let Some(mut obj) = value.as_object().cloned() else {
            return Err(Error::InvalidConfiguration(
                "CNI configuration must be a JSON object".to_string(),
            ));
        };

        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                Error::InvalidConfiguration("missing or empty 'name' field".to_string())
            })?
            .to_string();

        let cni_versions: Vec<String> = obj
            .get("cniVersions")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let cni_version = match obj.get("cniVersion").and_then(Value::as_str) {
            Some(v) if !v.trim().is_empty() => v.trim().to_string(),
            _ if !cni_versions.is_empty() => cni_versions
                .iter()
                .filter_map(|v| parse_semver(v).ok().map(|ver| (ver, v)))
                .max_by_key(|(ver, _)| *ver)
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| cni_versions.last().unwrap().clone()),
            _ => {
                return Err(Error::InvalidConfiguration(
                    "CNI config omits 'cniVersion' (legacy 0.2.0 format is not supported; use >= 0.3.1)".to_string(),
                ));
            }
        };

        let parsed_ver = parse_semver(&cni_version)?;
        if parsed_ver < (0, 3, 1) {
            return Err(Error::InvalidConfiguration(format!(
                "unsupported CNI version '{cni_version}'; minimum supported version is 0.3.1"
            )));
        }

        let disable_check = obj
            .get("disableCheck")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let plugins = if let Some(plugins_val) = obj.remove("plugins") {
            let Value::Array(arr) = plugins_val else {
                return Err(Error::InvalidConfiguration(
                    "'plugins' must be a JSON array".to_string(),
                ));
            };
            if arr.is_empty() {
                return Err(Error::InvalidConfiguration(
                    "CNI conflist must include at least one plugin".to_string(),
                ));
            }
            arr
        } else {
            obj.remove("cniVersion");
            obj.remove("cniVersions");
            obj.remove("name");
            obj.remove("disableCheck");
            vec![Value::Object(obj)]
        };

        for plugin in &plugins {
            let plugin_type = plugin_type_of(plugin)?;
            validate_plugin_type(plugin_type)?;
            crate::plugins::validate_nested_plugin_types(plugin)?;
        }

        Ok(Self {
            cni_version,
            cni_versions,
            name,
            disable_check,
            plugins,
        })
    }

    pub fn from_json_str(raw: &str) -> Result<Self, Error> {
        if raw.len() > MAX_CNI_CONFIG_BYTES {
            return Err(Error::InvalidConfiguration(format!(
                "CNI config exceeds maximum size of {MAX_CNI_CONFIG_BYTES} bytes"
            )));
        }
        let value: Value = serde_json::from_str(raw)?;
        Self::from_json_value(value)
    }

    pub fn loopback() -> Self {
        Self {
            cni_version: DEFAULT_CNI_VERSION.to_string(),
            cni_versions: Vec::new(),
            name: "loopback".to_string(),
            disable_check: false,
            plugins: vec![serde_json::json!({ "type": "loopback" })],
        }
    }

    pub fn required_plugins(&self) -> Result<Vec<String>, Error> {
        crate::plugins::extract_plugins_from_conflist(self)
    }
}

pub fn plugin_type_of(plugin: &Value) -> Result<&str, Error> {
    plugin
        .as_object()
        .and_then(|obj| obj.get("type"))
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| Error::InvalidConfiguration("CNI plugin entry missing 'type'".to_string()))
}

pub fn validate_plugin_type(value: &str) -> Result<(), Error> {
    let bytes = value.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 64
        && !value.contains("..")
        && !value.contains('/')
        && !value.contains('\\')
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'.' || *b == b'_' || *b == b'-');
    if valid {
        Ok(())
    } else {
        Err(Error::InvalidConfiguration(format!(
            "invalid CNI plugin type '{value}'"
        )))
    }
}

pub fn parse_semver(version: &str) -> Result<(u32, u32, u32), Error> {
    let trimmed = version.trim().trim_start_matches('v');
    let mut parts = trimmed.split('.');
    let major = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(|| Error::InvalidConfiguration(format!("invalid CNI version '{version}'")))?;
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(|| Error::InvalidConfiguration(format!("invalid CNI version '{version}'")))?;
    let patch = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(|| Error::InvalidConfiguration(format!("invalid CNI version '{version}'")))?;
    if parts.next().is_some() {
        return Err(Error::InvalidConfiguration(format!(
            "invalid CNI version '{version}'"
        )));
    }
    Ok((major, minor, patch))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CniSuccessResult {
    #[serde(default)]
    pub cni_version: String,
    #[serde(default)]
    pub interfaces: Vec<CniInterface>,
    #[serde(default)]
    pub ips: Vec<CniIpConfig>,
    #[serde(default)]
    pub routes: Vec<CniRoute>,
    #[serde(default)]
    pub dns: CniDns,
}

impl CniSuccessResult {
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(Self::default());
        }
        let mut parsed: Self = serde_json::from_slice(bytes)?;
        // CNI 1.0+ omits `ips[].version`; infer it from the CIDR address.
        for ip in &mut parsed.ips {
            if ip.version.is_empty()
                && let Some(addr_str) = ip.address.split('/').next()
                && let Ok(addr) = addr_str.parse::<IpAddr>()
            {
                ip.version = match addr {
                    IpAddr::V4(_) => "4".to_string(),
                    IpAddr::V6(_) => "6".to_string(),
                };
            }
        }
        Ok(parsed)
    }

    pub fn sandbox_interface(&self, ifname: &str) -> Option<&CniInterface> {
        self.interfaces
            .iter()
            .find(|iface| iface.name == ifname && !iface.sandbox.is_empty())
            .or_else(|| self.interfaces.iter().find(|iface| iface.name == ifname))
    }

    pub fn ipv4(&self) -> Option<&CniIpConfig> {
        self.ips.iter().find(|ip| ip.is_ipv4())
    }

    pub fn ipv6(&self) -> Option<&CniIpConfig> {
        self.ips.iter().find(|ip| ip.is_ipv6())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CniInterface {
    pub name: String,
    #[serde(default)]
    pub mac: String,
    #[serde(default)]
    pub sandbox: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtu: Option<u16>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CniIpConfig {
    #[serde(default)]
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interface: Option<usize>,
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<String>,
}

impl CniIpConfig {
    pub fn is_ipv4(&self) -> bool {
        if self.version == "4" {
            return true;
        }
        self.address
            .split('/')
            .next()
            .and_then(|s| s.parse::<IpAddr>().ok())
            .is_some_and(|ip| ip.is_ipv4())
    }

    pub fn is_ipv6(&self) -> bool {
        if self.version == "6" {
            return true;
        }
        self.address
            .split('/')
            .next()
            .and_then(|s| s.parse::<IpAddr>().ok())
            .is_some_and(|ip| ip.is_ipv6())
    }

    pub fn ip_addr(&self) -> Option<IpAddr> {
        self.address.split('/').next()?.parse().ok()
    }

    pub fn prefix_len(&self) -> Option<u8> {
        self.address.split('/').nth(1)?.parse().ok()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CniRoute {
    pub dst: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gw: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtu: Option<u16>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CniDns {
    #[serde(default)]
    pub nameservers: Vec<String>,
    #[serde(default)]
    pub domain: String,
    #[serde(default)]
    pub search: Vec<String>,
    #[serde(default)]
    pub options: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CniErrorResult {
    #[serde(default)]
    pub cni_version: String,
    pub code: u32,
    pub msg: String,
    #[serde(default)]
    pub details: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CniVersionResult {
    pub cni_version: String,
    #[serde(default)]
    pub supported_versions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortMapping {
    pub host_port: u16,
    pub container_port: u16,
    pub protocol: String,
    #[serde(rename = "hostIP", default, skip_serializing_if = "Option::is_none")]
    pub host_ip: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BandwidthConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingress_rate: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingress_burst: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress_rate: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress_burst: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeConfig {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub port_mappings: Vec<PortMapping>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ips: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bandwidth: Option<BandwidthConfig>,
}

impl RuntimeConfig {
    pub fn filtered_for_capabilities(
        &self,
        plugin: &Value,
    ) -> Option<serde_json::Map<String, Value>> {
        let caps = plugin.get("capabilities").and_then(Value::as_object)?;
        let mut out = serde_json::Map::new();
        if caps.get("portMappings").and_then(Value::as_bool) == Some(true)
            && !self.port_mappings.is_empty()
            && let Ok(v) = serde_json::to_value(&self.port_mappings)
        {
            out.insert("portMappings".to_string(), v);
        }
        if caps.get("ips").and_then(Value::as_bool) == Some(true)
            && !self.ips.is_empty()
            && let Ok(v) = serde_json::to_value(&self.ips)
        {
            out.insert("ips".to_string(), v);
        }
        if caps.get("mac").and_then(Value::as_bool) == Some(true)
            && let Some(mac) = &self.mac
        {
            out.insert("mac".to_string(), Value::String(mac.clone()));
        }
        if caps.get("bandwidth").and_then(Value::as_bool) == Some(true)
            && let Some(bw) = &self.bandwidth
            && let Ok(v) = serde_json::to_value(bw)
        {
            out.insert("bandwidth".to_string(), v);
        }
        (!out.is_empty()).then_some(out)
    }
}

#[derive(Debug, Clone, Default)]
pub struct CniPodArgs {
    pub namespace: String,
    pub name: String,
    pub infra_container_id: String,
    pub uid: String,
    pub extra: BTreeMap<String, String>,
}

impl CniPodArgs {
    pub fn format_env(&self) -> Result<String, Error> {
        let mut pairs = vec![
            "IgnoreUnknown=1".to_string(),
            format!("K8S_POD_NAMESPACE={}", sanitize_arg_value(&self.namespace)?),
            format!("K8S_POD_NAME={}", sanitize_arg_value(&self.name)?),
            format!(
                "K8S_POD_INFRA_CONTAINER_ID={}",
                sanitize_arg_value(&self.infra_container_id)?
            ),
            format!("K8S_POD_UID={}", sanitize_arg_value(&self.uid)?),
        ];
        for (k, v) in &self.extra {
            if k.is_empty() || k.contains(';') || k.contains('=') || k.chars().any(char::is_control)
            {
                return Err(Error::InvalidConfiguration(format!(
                    "invalid CNI_ARGS key '{k}'"
                )));
            }
            if RESERVED_CNI_ARG_KEYS
                .iter()
                .any(|reserved| reserved.eq_ignore_ascii_case(k))
            {
                return Err(Error::InvalidConfiguration(format!(
                    "CNI_ARGS key '{k}' is reserved"
                )));
            }
            pairs.push(format!("{k}={}", sanitize_arg_value(v)?));
        }
        Ok(pairs.join(";"))
    }
}

fn sanitize_arg_value(v: &str) -> Result<&str, Error> {
    if v.contains(';') || v.contains('=') || v.chars().any(char::is_control) {
        return Err(Error::InvalidConfiguration(
            "CNI_ARGS value contains forbidden characters".to_string(),
        ));
    }
    Ok(v)
}
