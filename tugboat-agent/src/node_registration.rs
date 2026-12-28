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

use crate::config::TopologyConfig;
use serde::Deserialize;
use std::collections::HashMap;
use std::io;
use std::path::{Component, Path};
use std::str::FromStr;
use std::time::Duration;
use tracing::{debug, info, warn};
use tugboat_client::{Api, TugboatClient};
use tugboat_cni_operator::CniOperatorConfig;
use tugboat_resources::manifests::core::v1::{
    Node, NodeCniNetworkStatus, NodeCniPluginStatus, NodeCondition, NodeImageStatus,
    NodeOvercommitSpec, NodeResource, NodeSpec, NodeStatus,
};
use tugboat_resources::manifests::meta::v1::{ObjectMeta, Time};
use tugboat_resources::{
    NODE_ARCH_LABEL_KEY, NODE_HOSTNAME_LABEL_KEY, NODE_REGION_LABEL_KEY,
    NODE_RUNTIME_CLASS_LABEL_KEY, NODE_ZONE_LABEL_KEY,
};
use tugboat_vm_image::Format as VmImageFormat;

const PROC_CPUINFO_PATH: &str = "/proc/cpuinfo";
const PROC_MEMINFO_PATH: &str = "/proc/meminfo";
const CGROUP_V2_CPU_MAX_PATH: &str = "/sys/fs/cgroup/cpu.max";
const CGROUP_V2_MEMORY_MAX_PATH: &str = "/sys/fs/cgroup/memory.max";
const CGROUP_V1_CPU_QUOTA_PATH: &str = "/sys/fs/cgroup/cpu/cpu.cfs_quota_us";
const CGROUP_V1_CPU_PERIOD_PATH: &str = "/sys/fs/cgroup/cpu/cpu.cfs_period_us";
const CGROUP_V1_MEMORY_LIMIT_PATH: &str = "/sys/fs/cgroup/memory/memory.limit_in_bytes";
const CGROUP_V1_MEMORY_UNLIMITED_THRESHOLD: u64 = 1 << 60;

#[derive(Debug, Deserialize)]
struct ImageCacheMetadata {
    image: String,
    format: String,
    disk: String,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum NodeRegistrationError {
    #[error("API access failed: {0}")]
    Client(#[from] tugboat_client::Error),
    #[error("Capacity detection failed: {0}")]
    Io(#[from] io::Error),
    #[error("Node resource '{0}' not found")]
    NodeMissing(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NodeCapacity {
    cpu: u64,
    memory: u64,
}

pub(crate) async fn ensure_node_exists(
    client: TugboatClient,
    node_name: String,
    runtime_class: Option<String>,
    topology: &TopologyConfig,
) -> Result<(), NodeRegistrationError> {
    let api: Api<Node> = Api::all(client.clone());
    let desired_runtime_class = normalized_runtime_class(runtime_class.as_deref());

    if let Some(mut node) = api.get(&node_name).await? {
        ensure_node_labels(&api, &node_name, &mut node, desired_runtime_class, topology).await?;
        info!("Node resource '{node_name}' already exists. Skipping registration.");
        return Ok(());
    }

    let capacity = detect_node_capacity()?;
    let node = build_node(node_name.clone(), capacity, desired_runtime_class, topology);

    match api.create(node).await {
        Ok(_) => {
            info!(
                "Node resource '{node_name}' created (cpu={}, memory={})",
                capacity.cpu, capacity.memory
            );
            Ok(())
        }
        Err(err) => {
            if api.get(&node_name).await?.is_some() {
                info!(
                    "Node resource '{node_name}' was created concurrently. Skipping registration."
                );
                Ok(())
            } else {
                Err(NodeRegistrationError::Client(err))
            }
        }
    }
}

pub(crate) async fn publish_node_status(
    client: TugboatClient,
    node_name: &str,
    runtime_class: Option<&str>,
    topology: &TopologyConfig,
    cni: &CniOperatorConfig,
    image_cache_dir: &str,
) -> Result<(), NodeRegistrationError> {
    let api: Api<Node> = Api::all(client);
    let Some(mut node) = api.get(node_name).await? else {
        return Err(NodeRegistrationError::NodeMissing(node_name.to_string()));
    };

    ensure_node_labels(
        &api,
        node_name,
        &mut node,
        normalized_runtime_class(runtime_class),
        topology,
    )
    .await?;
    node.status = Some(build_node_status(cni, image_cache_dir)?);
    api.replace_status(node_name, node).await?;
    debug!("Published CNI status for node '{node_name}'");
    Ok(())
}

pub(crate) async fn refresh_node_status_loop(
    client: TugboatClient,
    node_name: String,
    runtime_class: Option<String>,
    topology: TopologyConfig,
    cni: CniOperatorConfig,
    image_cache_dir: String,
    interval: Duration,
) {
    info!(
        "Starting CNI capability reporter for node '{}' (interval={}s)",
        node_name,
        interval.as_secs()
    );

    loop {
        if let Err(err) = publish_node_status(
            client.clone(),
            &node_name,
            normalized_runtime_class(runtime_class.as_deref()),
            &topology,
            &cni,
            &image_cache_dir,
        )
        .await
        {
            warn!(
                "Failed to publish CNI capability for node '{}': {}",
                node_name, err
            );
        }
        tokio::time::sleep(interval).await;
    }
}

fn build_node(
    node_name: String,
    capacity: NodeCapacity,
    runtime_class: Option<&str>,
    topology: &TopologyConfig,
) -> Node {
    let labels = desired_managed_labels(&node_name, runtime_class, topology)
        .into_iter()
        .filter_map(|(key, value)| value.map(|value| (key, value)))
        .collect();

    Node {
        type_meta: None,
        object_meta: Some(ObjectMeta {
            name: Some(node_name),
            labels,
            ..Default::default()
        }),
        spec: Some(NodeSpec {
            overcommit: Some(NodeOvercommitSpec {
                cpu_ratio: "1".to_string(),
                memory_ratio: "1".to_string(),
            }),
            ips: Vec::new(),
            resource: Some(NodeResource {
                cpu: capacity.cpu,
                memory: capacity.memory,
            }),
            taints: Vec::new(),
            unschedulable: Some(false),
        }),
        status: None,
    }
}

async fn ensure_node_labels(
    api: &Api<Node>,
    node_name: &str,
    node: &mut Node,
    runtime_class: Option<&str>,
    topology: &TopologyConfig,
) -> Result<(), NodeRegistrationError> {
    let desired_labels = desired_managed_labels(node_name, runtime_class, topology);
    let current_labels = node
        .object_meta
        .as_ref()
        .map(|meta| &meta.labels)
        .cloned()
        .unwrap_or_default();
    let labels_changed = desired_labels.iter().any(|(key, desired_value)| {
        current_labels.get(key).map(String::as_str) != desired_value.as_deref()
    });

    if !labels_changed {
        return Ok(());
    }

    let labels = desired_labels
        .iter()
        .map(|(key, value)| {
            (
                key.clone(),
                value.as_ref().map_or(serde_json::Value::Null, |value| {
                    serde_json::Value::String(value.clone())
                }),
            )
        })
        .collect::<serde_json::Map<_, _>>();

    let patch = serde_json::json!({
        "metadata": {
            "labels": labels
        }
    });
    api.patch(node_name, patch).await?;

    let meta = node.object_meta.get_or_insert_with(ObjectMeta::default);
    for (key, value) in desired_labels {
        match value {
            Some(value) => {
                meta.labels.insert(key, value);
            }
            None => {
                meta.labels.remove(&key);
            }
        }
    }

    Ok(())
}

fn desired_managed_labels(
    node_name: &str,
    runtime_class: Option<&str>,
    topology: &TopologyConfig,
) -> HashMap<String, Option<String>> {
    HashMap::from([
        (
            NODE_ARCH_LABEL_KEY.to_string(),
            Some(normalized_host_architecture().to_string()),
        ),
        (
            NODE_RUNTIME_CLASS_LABEL_KEY.to_string(),
            runtime_class.map(ToString::to_string),
        ),
        (
            NODE_REGION_LABEL_KEY.to_string(),
            normalized_optional_string(topology.region.as_deref()).map(ToString::to_string),
        ),
        (
            NODE_ZONE_LABEL_KEY.to_string(),
            normalized_optional_string(topology.zone.as_deref()).map(ToString::to_string),
        ),
        (
            NODE_HOSTNAME_LABEL_KEY.to_string(),
            Some(node_name.to_string()),
        ),
    ])
}

fn normalized_runtime_class(runtime_class: Option<&str>) -> Option<&str> {
    normalized_optional_string(runtime_class)
}

fn normalized_optional_string(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

pub(crate) fn normalized_host_architecture() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" | "amd64" => "amd64",
        "aarch64" | "arm64" => "arm64",
        other => other,
    }
}

fn build_node_status(
    cni: &CniOperatorConfig,
    image_cache_dir: &str,
) -> Result<NodeStatus, io::Error> {
    build_node_status_with_paths(cni, Path::new(image_cache_dir))
}

fn build_node_status_with_paths(
    cni: &CniOperatorConfig,
    image_cache_dir: &Path,
) -> Result<NodeStatus, io::Error> {
    let discovered_plugins = tugboat_cni_operator::discover_plugin_binaries(cni.bin_dir())
        .map_err(|e| io::Error::other(e.to_string()))?;
    let plugin_set: std::collections::BTreeSet<&str> =
        discovered_plugins.iter().map(String::as_str).collect();

    let cni_plugins: Vec<NodeCniPluginStatus> = discovered_plugins
        .iter()
        .map(|plugin| NodeCniPluginStatus {
            name: plugin.clone(),
            ready: Some(true),
            message: format!("Found executable plugin binary in '{}'.", cni.bin_dir()),
        })
        .collect();

    let discovered_networks = tugboat_cni_operator::discover_networks(cni.config_dir())
        .map_err(|e| io::Error::other(e.to_string()))?;
    let cni_networks: Vec<NodeCniNetworkStatus> = discovered_networks
        .into_iter()
        .map(|net| {
            let missing: Vec<String> = net
                .plugins
                .iter()
                .filter(|p| !plugin_set.contains(p.as_str()))
                .cloned()
                .collect();
            let ready = missing.is_empty();
            let message = if ready {
                format!("All required plugins present ({}).", net.plugins.join(", "))
            } else {
                format!("Missing plugin binaries: {}.", missing.join(", "))
            };
            NodeCniNetworkStatus {
                name: net.conflist.name,
                file_name: net.file_name,
                cni_version: net.conflist.cni_version,
                plugins: net.plugins,
                ready,
                message,
            }
        })
        .collect();

    let has_loopback = plugin_set.contains("loopback");
    let condition = NodeCondition {
        r#type: "CniReady".to_string(),
        status: if has_loopback {
            "True".to_string()
        } else {
            "False".to_string()
        },
        message: if has_loopback {
            format!(
                "Discovered {} CNI plugin binary(ies) and {} network config(s).",
                cni_plugins.len(),
                cni_networks.len()
            )
        } else {
            format!(
                "Missing required CNI 'loopback' plugin binary in '{}'.",
                cni.bin_dir()
            )
        },
        timestamp: Some(Time::now()),
    };

    Ok(NodeStatus {
        conditions: vec![condition],
        cni_plugins,
        images: probe_cached_images(image_cache_dir)?,
        cni_networks,
    })
}

fn probe_cached_images(image_cache_dir: &Path) -> Result<Vec<NodeImageStatus>, io::Error> {
    let mut images = Vec::new();
    if !image_cache_dir.try_exists()? {
        return Ok(images);
    }
    for entry in std::fs::read_dir(image_cache_dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let entry_path = entry.path();
        if entry_path.join("metadata.json").try_exists()? {
            if let Some(image) = probe_cached_image_metadata(&entry_path)? {
                images.push(image);
            }
        } else if let Some(image) = probe_legacy_cached_image(&entry_path)? {
            images.push(image);
        }
    }
    images.sort_by(|a, b| a.image.cmp(&b.image));
    Ok(images)
}

fn probe_cached_image_metadata(
    cache_entry_dir: &Path,
) -> Result<Option<NodeImageStatus>, io::Error> {
    let metadata_path = cache_entry_dir.join("metadata.json");
    if !metadata_path.try_exists()? {
        return Ok(None);
    }
    let content = std::fs::read_to_string(&metadata_path)?;
    let metadata = match serde_json::from_str::<ImageCacheMetadata>(&content) {
        Ok(metadata) => metadata,
        Err(err) => {
            warn!(
                "Ignoring image cache metadata '{}': {err}",
                metadata_path.display()
            );
            return Ok(None);
        }
    };
    let image = metadata.image.trim().to_string();
    if image.is_empty() {
        return Ok(None);
    }
    if VmImageFormat::from_str(&metadata.format).is_err() {
        warn!(
            "Ignoring image cache metadata '{}' with unsupported format '{}'",
            metadata_path.display(),
            metadata.format
        );
        return Ok(None);
    }
    let mut disk_components = Path::new(&metadata.disk).components();
    if !matches!(disk_components.next(), Some(Component::Normal(_)))
        || disk_components.next().is_some()
    {
        warn!(
            "Ignoring image cache metadata '{}' with invalid disk path '{}'",
            metadata_path.display(),
            metadata.disk
        );
        return Ok(None);
    }
    let disk_path = cache_entry_dir.join(&metadata.disk);
    cached_image_status(image, &disk_path)
}

fn probe_legacy_cached_image(cache_entry_dir: &Path) -> Result<Option<NodeImageStatus>, io::Error> {
    let reference_path = cache_entry_dir.join("reference");
    if !reference_path.try_exists()? {
        return Ok(None);
    }
    let image = std::fs::read_to_string(&reference_path)?.trim().to_string();
    if image.is_empty() {
        return Ok(None);
    }
    cached_image_status(image, &cache_entry_dir.join("disk.qcow2"))
}

fn cached_image_status(
    image: String,
    disk_path: &Path,
) -> Result<Option<NodeImageStatus>, io::Error> {
    let metadata = match std::fs::metadata(disk_path) {
        Ok(metadata) if metadata.is_file() => metadata,
        Ok(_) => {
            warn!(
                "Ignoring cached image '{}' because disk path '{}' is not a file",
                image,
                disk_path.display()
            );
            return Ok(None);
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            warn!(
                "Ignoring cached image '{}' because disk file '{}' is missing",
                image,
                disk_path.display()
            );
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    let size_bytes = i64::try_from(metadata.len()).ok().filter(|size| *size > 0);
    Ok(Some(NodeImageStatus { image, size_bytes }))
}

fn detect_node_capacity() -> Result<NodeCapacity, io::Error> {
    let physical_cpu = detect_physical_cpu()?;
    let physical_memory = detect_physical_memory()?;

    let cpu = detect_cgroup_cpu_limit().unwrap_or(physical_cpu).max(1);
    let memory = detect_cgroup_memory_limit().unwrap_or(physical_memory);

    Ok(NodeCapacity { cpu, memory })
}

fn detect_cgroup_cpu_limit() -> Option<u64> {
    std::fs::read_to_string(CGROUP_V2_CPU_MAX_PATH)
        .ok()
        .as_deref()
        .and_then(parse_cgroup_v2_cpu_max)
        .or_else(|| {
            let quota = std::fs::read_to_string(CGROUP_V1_CPU_QUOTA_PATH).ok()?;
            let period = std::fs::read_to_string(CGROUP_V1_CPU_PERIOD_PATH).ok()?;
            parse_cgroup_v1_cpu_limit(&quota, &period)
        })
}

fn detect_cgroup_memory_limit() -> Option<u64> {
    std::fs::read_to_string(CGROUP_V2_MEMORY_MAX_PATH)
        .ok()
        .as_deref()
        .and_then(parse_cgroup_v2_memory_max)
        .or_else(|| {
            let limit = std::fs::read_to_string(CGROUP_V1_MEMORY_LIMIT_PATH).ok()?;
            parse_cgroup_v1_memory_limit(&limit)
        })
}

fn detect_physical_cpu() -> Result<u64, io::Error> {
    let cpuinfo = std::fs::read_to_string(PROC_CPUINFO_PATH)?;
    let cores = cpuinfo
        .lines()
        .filter(|line| {
            let line = line.trim_start();
            line.starts_with("processor\t:") || line.starts_with("processor :")
        })
        .count() as u64;

    if cores > 0 {
        return Ok(cores);
    }

    std::thread::available_parallelism()
        .map(|v| v.get() as u64)
        .map_err(|e| io::Error::other(format!("failed to detect CPU cores: {e}")))
}

fn detect_physical_memory() -> Result<u64, io::Error> {
    let meminfo = std::fs::read_to_string(PROC_MEMINFO_PATH)?;
    parse_mem_total_bytes(&meminfo)
        .ok_or_else(|| io::Error::other("failed to parse MemTotal from /proc/meminfo"))
}

fn parse_cgroup_v2_cpu_max(value: &str) -> Option<u64> {
    let mut values = value.split_whitespace();
    let quota = values.next()?;
    let period = values.next()?;

    if quota == "max" {
        return None;
    }

    let quota = quota.parse::<u64>().ok()?;
    let period = period.parse::<u64>().ok()?;

    parse_cpu_limit(quota, period)
}

fn parse_cgroup_v1_cpu_limit(quota: &str, period: &str) -> Option<u64> {
    let quota = quota.trim().parse::<i64>().ok()?;
    if quota < 0 {
        return None;
    }

    let period = period.trim().parse::<u64>().ok()?;
    parse_cpu_limit(quota as u64, period)
}

fn parse_cpu_limit(quota: u64, period: u64) -> Option<u64> {
    if quota == 0 || period == 0 {
        return None;
    }

    Some((quota / period).max(1))
}

fn parse_cgroup_v2_memory_max(value: &str) -> Option<u64> {
    let value = value.trim();
    if value == "max" {
        return None;
    }

    parse_memory_limit(value)
}

fn parse_cgroup_v1_memory_limit(value: &str) -> Option<u64> {
    let limit = parse_memory_limit(value.trim())?;
    if limit >= CGROUP_V1_MEMORY_UNLIMITED_THRESHOLD {
        return None;
    }
    Some(limit)
}

fn parse_memory_limit(value: &str) -> Option<u64> {
    let parsed = value.parse::<u64>().ok()?;
    if parsed == 0 {
        return None;
    }
    Some(parsed)
}

fn parse_mem_total_bytes(meminfo: &str) -> Option<u64> {
    let total_kib = meminfo.lines().find_map(|line| {
        let rest = line.trim_start().strip_prefix("MemTotal:")?;
        let mut values = rest.split_whitespace();
        let value = values.next()?;
        let unit = values.next()?;
        if unit != "kB" {
            return None;
        }
        value.parse::<u64>().ok()
    })?;

    Some(total_kib.saturating_mul(1024))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn build_node_sets_runtime_class_label_when_configured() {
        let topology = TopologyConfig::default();
        let node = build_node(
            "node-a".to_string(),
            NodeCapacity {
                cpu: 4,
                memory: 8192,
            },
            Some("qemu"),
            &topology,
        );
        let labels = &node.object_meta.as_ref().unwrap().labels;

        assert_eq!(
            labels.get(NODE_RUNTIME_CLASS_LABEL_KEY).map(String::as_str),
            Some("qemu")
        );
        assert_eq!(
            labels.get(NODE_ARCH_LABEL_KEY).map(String::as_str),
            Some(normalized_host_architecture())
        );
    }

    #[test]
    fn build_node_omits_runtime_class_label_when_not_configured() {
        let topology = TopologyConfig::default();
        let node = build_node(
            "node-a".to_string(),
            NodeCapacity {
                cpu: 4,
                memory: 8192,
            },
            None,
            &topology,
        );
        let labels = &node.object_meta.as_ref().unwrap().labels;

        assert!(!labels.contains_key(NODE_RUNTIME_CLASS_LABEL_KEY));
        assert_eq!(
            labels.get(NODE_ARCH_LABEL_KEY).map(String::as_str),
            Some(normalized_host_architecture())
        );
    }

    #[test]
    fn normalized_runtime_class_rejects_blank_values() {
        assert_eq!(normalized_runtime_class(None), None);
        assert_eq!(normalized_runtime_class(Some("")), None);
        assert_eq!(normalized_runtime_class(Some("   ")), None);
        assert_eq!(normalized_runtime_class(Some(" kata ")), Some("kata"));
    }

    #[test]
    fn build_node_sets_configured_topology_labels() {
        let topology = TopologyConfig {
            region: Some(" us-east ".to_string()),
            zone: Some("us-east-a".to_string()),
        };
        let node = build_node(
            "node-a".to_string(),
            NodeCapacity {
                cpu: 4,
                memory: 8192,
            },
            None,
            &topology,
        );
        let labels = &node.object_meta.as_ref().unwrap().labels;

        assert_eq!(
            labels.get(NODE_REGION_LABEL_KEY).map(String::as_str),
            Some("us-east")
        );
        assert_eq!(
            labels.get(NODE_ZONE_LABEL_KEY).map(String::as_str),
            Some("us-east-a")
        );
        assert_eq!(
            labels.get(NODE_HOSTNAME_LABEL_KEY).map(String::as_str),
            Some("node-a")
        );
    }

    #[test]
    fn desired_managed_labels_marks_unconfigured_optional_keys_for_removal() {
        let topology = TopologyConfig::default();
        let labels = desired_managed_labels("node-a", None, &topology);

        assert_eq!(labels.get(NODE_REGION_LABEL_KEY), Some(&None::<String>));
        assert_eq!(labels.get(NODE_ZONE_LABEL_KEY), Some(&None::<String>));
        assert_eq!(
            labels.get(NODE_HOSTNAME_LABEL_KEY),
            Some(&Some("node-a".to_string()))
        );
    }

    #[test]
    fn can_parse_cgroup_v2_cpu_limit() {
        assert_eq!(parse_cgroup_v2_cpu_max("200000 100000"), Some(2));
        assert_eq!(parse_cgroup_v2_cpu_max("50000 100000"), Some(1));
        assert_eq!(parse_cgroup_v2_cpu_max("max 100000"), None);
    }

    #[test]
    fn can_parse_cgroup_v1_cpu_limit() {
        assert_eq!(parse_cgroup_v1_cpu_limit("200000", "100000"), Some(2));
        assert_eq!(parse_cgroup_v1_cpu_limit("50000", "100000"), Some(1));
        assert_eq!(parse_cgroup_v1_cpu_limit("-1", "100000"), None);
    }

    #[test]
    fn can_parse_cgroup_v2_memory_limit() {
        assert_eq!(
            parse_cgroup_v2_memory_max("1073741824"),
            Some(1_073_741_824)
        );
        assert_eq!(parse_cgroup_v2_memory_max("max"), None);
    }

    #[test]
    fn can_parse_cgroup_v1_memory_limit() {
        assert_eq!(parse_cgroup_v1_memory_limit("9223372036854771712"), None);
        assert_eq!(
            parse_cgroup_v1_memory_limit("2147483648"),
            Some(2_147_483_648)
        );
    }

    #[test]
    fn can_parse_mem_total_bytes() {
        let input = "MemTotal:       16384256 kB\nMemFree:         1024000 kB\n";
        assert_eq!(parse_mem_total_bytes(input), Some(16_777_478_144));
    }

    #[test]
    fn build_node_sets_overcommit_to_one() {
        let topology = TopologyConfig::default();
        let node = build_node(
            "node1".to_string(),
            NodeCapacity {
                cpu: 4,
                memory: 8_589_934_592,
            },
            None,
            &topology,
        );

        let spec = node.spec.expect("spec should exist");
        let overcommit = spec.overcommit.expect("overcommit should exist");
        let resource = spec.resource.expect("resource should exist");
        let labels = node.object_meta.expect("metadata should exist").labels;

        assert_eq!(overcommit.cpu_ratio, "1");
        assert_eq!(overcommit.memory_ratio, "1");
        assert_eq!(resource.cpu, 4);
        assert_eq!(resource.memory, 8_589_934_592);
        assert_eq!(
            labels.get(NODE_ARCH_LABEL_KEY).map(String::as_str),
            Some(normalized_host_architecture())
        );
        assert!(node.status.is_none());
    }

    #[test]
    fn build_node_status_reports_missing_loopback_plugin() {
        let base = test_dir("missing-loopback");
        let bin = base.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let config = test_cni_config(&bin);

        let images = base.join("images");
        let status = build_node_status_with_paths(&config, &images).unwrap();
        let condition = status.conditions.first().expect("condition should exist");

        assert_eq!(condition.r#type, "CniReady");
        assert_eq!(condition.status, "False");
        assert!(condition.message.contains("loopback"));

        cleanup_test_dir(&base);
    }

    #[test]
    fn build_node_status_discovers_arbitrary_plugins_and_networks() {
        use std::os::unix::fs::PermissionsExt;

        let base = test_dir("dynamic-discovery");
        let bin = base.join("bin");
        let conf = bin.join("config");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::create_dir_all(&conf).unwrap();
        for plugin in ["loopback", "calico", "portmap"] {
            let p = bin.join(plugin);
            std::fs::write(&p, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(
            conf.join("10-calico.conflist"),
            r#"{"cniVersion":"0.3.1","name":"k8s-pod-network","plugins":[{"type":"calico"},{"type":"portmap"}]}"#,
        )
        .unwrap();
        std::fs::write(
            conf.join("20-missing.conflist"),
            r#"{"cniVersion":"1.0.0","name":"cilium-net","plugins":[{"type":"cilium-cni"}]}"#,
        )
        .unwrap();

        let config = test_cni_config(&bin);
        let images = base.join("images");
        let status = build_node_status_with_paths(&config, &images).unwrap();

        assert_eq!(status.conditions[0].status, "True");
        assert_eq!(status.cni_plugins.len(), 3);
        assert_eq!(status.cni_networks.len(), 2);
        let calico = status
            .cni_networks
            .iter()
            .find(|n| n.name == "k8s-pod-network")
            .unwrap();
        assert!(calico.ready);
        let missing = status
            .cni_networks
            .iter()
            .find(|n| n.name == "cilium-net")
            .unwrap();
        assert!(!missing.ready);
        assert!(missing.message.contains("cilium-cni"));

        cleanup_test_dir(&base);
    }

    #[test]
    fn probe_cached_images_reports_legacy_qcow2_entries() {
        let base = test_dir("cached-images-legacy");
        let entry = base.join("sha256-legacy");
        std::fs::create_dir_all(&entry).unwrap();
        std::fs::write(entry.join("reference"), "registry.example/app:qcow2\n").unwrap();
        std::fs::write(entry.join("disk.qcow2"), b"qcow2-disk").unwrap();

        let images = probe_cached_images(&base).unwrap();

        assert_eq!(images.len(), 1);
        assert_eq!(images[0].image, "registry.example/app:qcow2");
        assert_eq!(images[0].size_bytes, Some(10));
        cleanup_test_dir(&base);
    }

    #[test]
    fn probe_cached_images_reports_metadata_entries_for_each_format() {
        let base = test_dir("cached-images-metadata");
        create_cached_image_metadata(
            &base.join("sha256-qcow2"),
            "registry.example/app:qcow2",
            "qcow2",
            "disk.qcow2",
            b"qcow2-disk",
        );
        create_cached_image_metadata(
            &base.join("sha256-raw"),
            "registry.example/app:raw",
            "raw",
            "disk.raw",
            b"raw-disk",
        );

        let images = probe_cached_images(&base).unwrap();

        assert_eq!(
            images
                .iter()
                .map(|image| (image.image.as_str(), image.size_bytes))
                .collect::<Vec<_>>(),
            vec![
                ("registry.example/app:qcow2", Some(10)),
                ("registry.example/app:raw", Some(8)),
            ]
        );
        cleanup_test_dir(&base);
    }

    #[test]
    fn probe_cached_images_ignores_broken_metadata_and_missing_disks() {
        let base = test_dir("cached-images-broken");
        let invalid_json = base.join("invalid-json");
        std::fs::create_dir_all(&invalid_json).unwrap();
        std::fs::write(invalid_json.join("metadata.json"), "{not-json").unwrap();

        let unsupported_format = base.join("unsupported-format");
        std::fs::create_dir_all(&unsupported_format).unwrap();
        std::fs::write(
            unsupported_format.join("metadata.json"),
            r#"{"image":"registry.example/app:vmdk","format":"vmdk","disk":"disk.vmdk"}"#,
        )
        .unwrap();

        let missing_disk = base.join("missing-disk");
        std::fs::create_dir_all(&missing_disk).unwrap();
        std::fs::write(
            missing_disk.join("metadata.json"),
            r#"{"image":"registry.example/app:raw","format":"raw","disk":"disk.raw"}"#,
        )
        .unwrap();

        let dot_disk = base.join("dot-disk");
        std::fs::create_dir_all(&dot_disk).unwrap();
        std::fs::write(
            dot_disk.join("metadata.json"),
            r#"{"image":"registry.example/app:dot","format":"raw","disk":"."}"#,
        )
        .unwrap();

        let directory_disk = base.join("directory-disk");
        std::fs::create_dir_all(directory_disk.join("disk.raw")).unwrap();
        std::fs::write(
            directory_disk.join("metadata.json"),
            r#"{"image":"registry.example/app:dir","format":"raw","disk":"disk.raw"}"#,
        )
        .unwrap();

        let legacy_missing_disk = base.join("legacy-missing-disk");
        std::fs::create_dir_all(&legacy_missing_disk).unwrap();
        std::fs::write(
            legacy_missing_disk.join("reference"),
            "registry.example/app:legacy\n",
        )
        .unwrap();

        let images = probe_cached_images(&base).unwrap();

        assert!(images.is_empty());
        cleanup_test_dir(&base);
    }

    fn test_cni_config(bin_dir: &Path) -> CniOperatorConfig {
        toml::from_str(&format!(
            r#"[location]
bin = "{}"
config = "{}"
netns = "{}"
"#,
            bin_dir.display(),
            bin_dir.join("config").display(),
            bin_dir.join("netns").display()
        ))
        .unwrap()
    }

    fn create_cached_image_metadata(
        entry: &Path,
        image: &str,
        format: &str,
        disk: &str,
        disk_content: &[u8],
    ) {
        std::fs::create_dir_all(entry).unwrap();
        std::fs::write(entry.join(disk), disk_content).unwrap();
        std::fs::write(
            entry.join("metadata.json"),
            format!(r#"{{"image":"{image}","format":"{format}","disk":"{disk}"}}"#),
        )
        .unwrap();
    }

    fn test_dir(name: &str) -> PathBuf {
        let unique = format!(
            "tugboat-node-registration-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        std::env::temp_dir().join(unique)
    }

    fn cleanup_test_dir(path: &Path) {
        let _ = std::fs::remove_dir_all(path);
    }
}
