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

//! Automatic CSI plugin socket discovery, health probing, and `CsiNode` registration.

use crate::csi::CsiDrivers;
use std::collections::HashMap;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;
use tracing::{debug, info, warn};
use tugboat_client::{Api, TugboatClient};
use tugboat_csi_operator::{CsiEndpoint, NodeCapability, ProbeState, TugboatCsiOperator};
use tugboat_resources::manifests::core::v1::Node;
use tugboat_resources::manifests::meta::v1::{ObjectMeta, Time};
use tugboat_resources::manifests::storage::v1::{
    CsiNode, CsiNodeDriver, CsiNodeDriverStatus, CsiNodeSpec, CsiNodeStatus, VolumeNodeResources,
};

/// Verify that a CSI registration directory is root-owned and not group/other writable.
pub(crate) fn is_secure_registration_dir(dir: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return false;
    };
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return false;
    }
    let mode = meta.permissions().mode() & 0o777;
    meta.uid() == 0 && (mode & 0o022) == 0
}

/// Verify that a discovered CSI socket entry is a root-owned socket and not a symlink.
pub(crate) fn is_secure_socket_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    !meta.file_type().is_symlink() && meta.file_type().is_socket() && meta.uid() == 0
}

/// Discover `*.sock` files inside `registration_dir` and one level nested subdirectories
/// (supporting `{plugin_dir}/{driver_name}/csi.sock`).
pub(crate) fn scan_socket_files(registration_dir: &Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(registration_dir) else {
        return Vec::new();
    };
    let mut sockets = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("sock") {
            sockets.push(path);
        } else if let Ok(meta) = std::fs::symlink_metadata(&path)
            && meta.is_dir()
            && !meta.file_type().is_symlink()
            && is_secure_registration_dir(&path)
            && let Ok(sub_entries) = std::fs::read_dir(&path)
        {
            for sub in sub_entries.flatten() {
                let sub_path = sub.path();
                if sub_path.extension().and_then(|e| e.to_str()) == Some("sock") {
                    sockets.push(sub_path);
                }
            }
        }
    }
    sockets.sort();
    sockets
}

fn node_capability_name(cap: NodeCapability) -> &'static str {
    match cap {
        NodeCapability::StageUnstageVolume => "STAGE_UNSTAGE_VOLUME",
        NodeCapability::GetVolumeStats => "GET_VOLUME_STATS",
        NodeCapability::ExpandVolume => "EXPAND_VOLUME",
        NodeCapability::VolumeCondition => "VOLUME_CONDITION",
        NodeCapability::SingleNodeMultiWriter => "SINGLE_NODE_MULTI_WRITER",
        NodeCapability::VolumeMountGroup => "VOLUME_MOUNT_GROUP",
    }
}

pub(crate) async fn refresh_csi_node_once(
    client: &TugboatClient,
    csi_operator: &TugboatCsiOperator,
    node_name: &str,
    configured_drivers: &HashMap<String, String>,
    shared_drivers: &CsiDrivers,
    registration_dir: Option<&Path>,
) {
    let mut driver_sockets: HashMap<String, String> = configured_drivers.clone();

    if let Some(dir) = registration_dir {
        if !is_secure_registration_dir(dir) {
            warn!(
                "Skipping CSI registration dir '{}': must be a root-owned directory with mode 0700 or 0750",
                dir.display()
            );
        } else {
            for sock in scan_socket_files(dir) {
                if !is_secure_socket_file(&sock) {
                    warn!(
                        "Skipping insecure CSI socket '{}': must be a root-owned non-symlink socket",
                        sock.display()
                    );
                    continue;
                }
                let sock_str = sock.to_string_lossy().to_string();
                let ep = CsiEndpoint::unix(&sock_str);
                match csi_operator.get_plugin_info(&ep).await {
                    Ok(info) if !info.name.trim().is_empty() => {
                        driver_sockets.entry(info.name).or_insert(sock_str);
                    }
                    Ok(_) => {}
                    Err(err) => {
                        debug!(
                            "Ignoring CSI socket '{}' during discovery: {err}",
                            sock.display()
                        );
                    }
                }
            }
        }
    }

    let mut drivers = Vec::new();
    let mut driver_statuses = Vec::new();
    let mut topology_labels: HashMap<String, String> = HashMap::new();
    let mut verified_drivers: HashMap<String, String> = HashMap::new();

    for (name, socket) in &driver_sockets {
        let ep = CsiEndpoint::unix(socket);
        if configured_drivers.contains_key(name) {
            match csi_operator.get_plugin_info(&ep).await {
                Ok(info) if info.name.trim().is_empty() || info.name != *name => {
                    driver_statuses.push(CsiNodeDriverStatus {
                        name: name.clone(),
                        ready: false,
                        probe_timestamp: Some(Time::now()),
                        node_capabilities: Vec::new(),
                        message: format!(
                            "GetPluginInfo returned mismatched or empty driver name '{}' (expected '{name}')",
                            info.name
                        ),
                    });
                    continue;
                }
                Ok(_) => {}
                Err(err) => {
                    // Keep statically configured drivers in `verified_drivers` so transient
                    // plugin restarts do not trigger DriverNotFound during publish/unpublish.
                    verified_drivers.insert(name.clone(), socket.clone());
                    driver_statuses.push(CsiNodeDriverStatus {
                        name: name.clone(),
                        ready: false,
                        probe_timestamp: Some(Time::now()),
                        node_capabilities: Vec::new(),
                        message: format!("GetPluginInfo failed: {err}"),
                    });
                    continue;
                }
            }
        }
        verified_drivers.insert(name.clone(), socket.clone());
        let ready = matches!(csi_operator.probe(&ep).await, Ok(ProbeState::Ready));
        let node_caps = csi_operator
            .node_capabilities(socket)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|c| node_capability_name(c).to_string())
            .collect();

        match csi_operator.node_get_info(socket).await {
            Ok(info) if info.node_id.trim().is_empty() => {
                driver_statuses.push(CsiNodeDriverStatus {
                    name: name.clone(),
                    ready: false,
                    probe_timestamp: Some(Time::now()),
                    node_capabilities: node_caps,
                    message: "NodeGetInfo returned empty node_id".to_string(),
                });
            }
            Ok(info) => {
                let mut topology_keys: Vec<String> =
                    info.accessible_topology.keys().cloned().collect();
                topology_keys.sort();
                for (k, v) in info.accessible_topology {
                    topology_labels.insert(k, v);
                }
                let allocatable = (info.max_volumes_per_node > 0).then(|| VolumeNodeResources {
                    count: i32::try_from(info.max_volumes_per_node).ok(),
                });
                drivers.push(CsiNodeDriver {
                    name: name.clone(),
                    node_id: info.node_id,
                    topology_keys,
                    allocatable,
                });
                driver_statuses.push(CsiNodeDriverStatus {
                    name: name.clone(),
                    ready,
                    probe_timestamp: Some(Time::now()),
                    node_capabilities: node_caps,
                    message: if ready {
                        "Ready".to_string()
                    } else {
                        "Driver probe returned not ready".to_string()
                    },
                });
            }
            Err(err) => {
                driver_statuses.push(CsiNodeDriverStatus {
                    name: name.clone(),
                    ready: false,
                    probe_timestamp: Some(Time::now()),
                    node_capabilities: node_caps,
                    message: format!("NodeGetInfo failed: {err}"),
                });
            }
        }
    }

    shared_drivers.sync_from(&verified_drivers);
    drivers.sort_by(|a, b| a.name.cmp(&b.name));
    driver_statuses.sort_by(|a, b| a.name.cmp(&b.name));

    let csi_node_api: Api<CsiNode> = Api::all(client.clone());
    let desired = CsiNode {
        type_meta: None,
        object_meta: Some(ObjectMeta {
            name: Some(node_name.to_string()),
            ..Default::default()
        }),
        spec: Some(CsiNodeSpec { drivers }),
        status: Some(CsiNodeStatus {
            drivers: driver_statuses,
        }),
    };

    match csi_node_api.get(node_name).await {
        Ok(Some(mut existing)) => {
            existing.spec = desired.spec;
            let status = desired.status;
            if let Err(err) = csi_node_api.replace(node_name, existing).await {
                warn!("Failed to update CsiNode '{node_name}': {err}");
            } else if let Some(s) = status
                && let Err(err) = csi_node_api
                    .patch_status(node_name, serde_json::json!({ "status": s }))
                    .await
            {
                warn!("Failed to patch CsiNode status '{node_name}': {err}");
            }
        }
        Ok(None) => {
            if let Err(err) = csi_node_api.create(desired).await {
                warn!("Failed to create CsiNode '{node_name}': {err}");
            } else {
                info!("Created CsiNode '{node_name}'");
            }
        }
        Err(err) => warn!("Failed to get CsiNode '{node_name}': {err}"),
    }

    if !topology_labels.is_empty() {
        let node_api: Api<Node> = Api::all(client.clone());
        let patch = serde_json::json!({
            "metadata": {
                "labels": topology_labels,
            }
        });
        if let Err(err) = node_api.patch(node_name, patch).await {
            warn!("Failed to sync CSI topology labels onto Node '{node_name}': {err}");
        }
    }
}

pub(crate) async fn run_csi_discovery_loop(
    client: TugboatClient,
    csi_operator: TugboatCsiOperator,
    node_name: String,
    configured_drivers: HashMap<String, String>,
    shared_drivers: CsiDrivers,
    registration_dir: Option<String>,
    interval: Duration,
) {
    let dir_path = registration_dir
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(Path::new);
    loop {
        refresh_csi_node_once(
            &client,
            &csi_operator,
            &node_name,
            &configured_drivers,
            &shared_drivers,
            dir_path,
        )
        .await;
        tokio::time::sleep(interval).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_socket_files_returns_sorted_sock_entries() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("z.sock"), "").unwrap();
        std::fs::write(dir.path().join("a.sock"), "").unwrap();
        std::fs::write(dir.path().join("ignore.txt"), "").unwrap();

        let found = scan_socket_files(dir.path());
        assert_eq!(found.len(), 2);
        assert!(found[0].ends_with("a.sock"));
        assert!(found[1].ends_with("z.sock"));
    }

    #[test]
    fn insecure_registration_dir_permissions_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(!is_secure_registration_dir(dir.path()));
    }
}
