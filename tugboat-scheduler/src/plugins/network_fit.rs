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

use crate::framework::{FilterPlugin, FilterResult, SchedulingContext};
use std::collections::BTreeSet;
use tugboat_resources::manifests::core::v1::{
    NetworkClassSpec, Node, NodeCniPluginStatus, ShipNetworkClassReference,
};

/// Filter plugin: reject nodes that do not advertise the CNI plugins required
/// by the Ship's requested NetworkClass / ClusterNetworkClass references.
pub struct NetworkFitFilter;

impl FilterPlugin for NetworkFitFilter {
    fn name(&self) -> &str {
        "NetworkFit"
    }

    fn filter(&self, ctx: &SchedulingContext, node: &Node) -> FilterResult {
        let Some(status) = node.status.as_ref() else {
            return FilterResult::Reject("node has no published network status".to_string());
        };

        let mut required_plugins = BTreeSet::from(["loopback".to_string()]);
        let network_refs = ctx
            .ship
            .spec
            .as_ref()
            .map(|spec| spec.network_class_ref.as_slice())
            .unwrap_or(&[]);

        for network_ref in network_refs {
            let resolved = match resolve_network_class(ctx, network_ref) {
                Ok(resolved) => resolved,
                Err(reason) => return FilterResult::Reject(reason),
            };
            if let Err(reason) =
                collect_required_plugins(&mut required_plugins, resolved.spec, node, network_ref)
            {
                return FilterResult::Reject(reason);
            }

            if let Err(reason) = require_node_in_ready_nodes(node, &resolved, network_ref) {
                return FilterResult::Reject(reason);
            }
        }

        for plugin in required_plugins {
            if let Err(reason) = require_plugin_ready(&status.cni_plugins, &plugin) {
                return FilterResult::Reject(reason);
            }
        }

        FilterResult::Accept
    }
}

struct ResolvedNetworkClass<'a> {
    spec: &'a NetworkClassSpec,
    ready_nodes: Option<&'a [String]>,
}

fn resolve_network_class<'a>(
    ctx: &'a SchedulingContext,
    network_ref: &ShipNetworkClassReference,
) -> Result<ResolvedNetworkClass<'a>, String> {
    if network_ref.api_group != "core" && !network_ref.api_group.is_empty() {
        return Err(format!(
            "network reference '{}' uses unsupported apiGroup '{}'",
            network_class_ref_name(ctx, network_ref),
            network_ref.api_group
        ));
    }

    match network_ref.kind.as_str() {
        "ClusterNetworkClass" => ctx
            .find_cluster_network_class(&network_ref.name)
            .and_then(|network_class| {
                network_class
                    .spec
                    .as_ref()
                    .map(|spec| ResolvedNetworkClass {
                        spec,
                        ready_nodes: network_class
                            .status
                            .as_ref()
                            .map(|status| status.ready_nodes.as_slice()),
                    })
            })
            .ok_or_else(|| format!("cluster network class '{}' was not found", network_ref.name)),
        "NetworkClass" => ctx
            .find_network_class(ctx.ship_namespace(), &network_ref.name)
            .and_then(|network_class| {
                network_class
                    .spec
                    .as_ref()
                    .map(|spec| ResolvedNetworkClass {
                        spec,
                        ready_nodes: network_class
                            .status
                            .as_ref()
                            .map(|status| status.ready_nodes.as_slice()),
                    })
            })
            .ok_or_else(|| {
                format!(
                    "network class '{}/{}' was not found",
                    ctx.ship_namespace(),
                    network_ref.name
                )
            }),
        _ => Err(format!(
            "network reference '{}' uses unsupported kind '{}'",
            network_class_ref_name(ctx, network_ref),
            network_ref.kind
        )),
    }
}

fn require_node_in_ready_nodes(
    node: &Node,
    network_class: &ResolvedNetworkClass<'_>,
    network_ref: &ShipNetworkClassReference,
) -> Result<(), String> {
    let Some(ready_nodes) = network_class.ready_nodes else {
        return Ok(());
    };

    if ready_nodes.is_empty() {
        return Err(format!(
            "network reference '{}' has no ready nodes",
            network_ref.name
        ));
    }

    let Some(node_name) = node
        .object_meta
        .as_ref()
        .and_then(|meta| meta.name.as_ref())
    else {
        return Err("node has no metadata.name".to_string());
    };

    if ready_nodes.iter().any(|ready| ready == node_name) {
        Ok(())
    } else {
        Err(format!(
            "network reference '{}' is not ready on node '{}'",
            network_ref.name, node_name
        ))
    }
}

fn collect_required_plugins(
    required_plugins: &mut BTreeSet<String>,
    spec: &NetworkClassSpec,
    node: &Node,
    network_ref: &ShipNetworkClassReference,
) -> Result<(), String> {
    let plugins = tugboat_resources::cni::extract_required_plugins(spec, Some(node))
        .map_err(|reason| format!("network reference '{}' failed: {reason}", network_ref.name))?;
    for plugin in plugins {
        required_plugins.insert(plugin);
    }
    Ok(())
}

fn require_plugin_ready(statuses: &[NodeCniPluginStatus], plugin: &str) -> Result<(), String> {
    let Some(status) = statuses.iter().find(|status| status.name == plugin) else {
        return Err(format!(
            "node does not advertise required CNI plugin '{}'",
            plugin
        ));
    };

    if status.ready.unwrap_or(false) {
        Ok(())
    } else if status.message.is_empty() {
        Err(format!("required CNI plugin '{}' is not ready", plugin))
    } else {
        Err(format!(
            "required CNI plugin '{}' is not ready: {}",
            plugin, status.message
        ))
    }
}

fn network_class_ref_name(
    ctx: &SchedulingContext,
    network_ref: &ShipNetworkClassReference,
) -> String {
    match network_ref.kind.as_str() {
        "NetworkClass" => format!("{}/{}", ctx.ship_namespace(), network_ref.name),
        _ => network_ref.name.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framework::SchedulingContext;
    use tugboat_resources::manifests::core::v1::{
        BridgeNetworkSpec, ClusterNetworkClass, NetworkClass, NetworkClassStatus, NodeStatus, Ship,
        ShipClass, ShipSpec,
    };
    use tugboat_resources::manifests::meta::v1::ObjectMeta;

    #[test]
    fn accepts_ship_without_network_classes_when_loopback_is_ready() {
        let filter = NetworkFitFilter;
        let ctx = scheduling_context(vec![], vec![], ship(vec![]));
        let node = node_with_plugins(&[("loopback", true, "ready")]);

        assert!(matches!(filter.filter(&ctx, &node), FilterResult::Accept));
    }

    #[test]
    fn rejects_node_missing_bridge_for_bridge_network_class() {
        let filter = NetworkFitFilter;
        let ctx = scheduling_context(
            vec![network_class("default", "frontend")],
            vec![],
            ship(vec![network_ref("NetworkClass", "frontend")]),
        );
        let node = node_with_plugins(&[("loopback", true, "ready")]);

        match filter.filter(&ctx, &node) {
            FilterResult::Reject(reason) => assert!(reason.contains("bridge")),
            FilterResult::Accept => panic!("expected node to be rejected"),
        }
    }

    #[test]
    fn rejects_raw_cni_config_when_portmap_is_not_ready() {
        let filter = NetworkFitFilter;
        let ctx = scheduling_context(
            vec![],
            vec![cluster_network_class("overlay", true)],
            ship(vec![network_ref("ClusterNetworkClass", "overlay")]),
        );
        let node = node_with_plugins(&[
            ("loopback", true, "ready"),
            ("bridge", true, "ready"),
            ("flannel", true, "ready"),
            ("host-local", true, "ready"),
            ("portmap", false, "missing"),
        ]);

        match filter.filter(&ctx, &node) {
            FilterResult::Reject(reason) => assert!(reason.contains("portmap")),
            FilterResult::Accept => panic!("expected node to be rejected"),
        }
    }

    #[test]
    fn accepts_raw_cni_config_when_all_required_plugins_are_ready() {
        let filter = NetworkFitFilter;
        let ctx = scheduling_context(
            vec![],
            vec![cluster_network_class("overlay", false)],
            ship(vec![network_ref("ClusterNetworkClass", "overlay")]),
        );
        let node = node_with_plugins(&[
            ("loopback", true, "ready"),
            ("bridge", true, "ready"),
            ("flannel", true, "ready"),
            ("host-local", true, "ready"),
        ]);

        assert!(matches!(filter.filter(&ctx, &node), FilterResult::Accept));
    }

    #[test]
    fn rejects_node_not_in_networkclass_ready_nodes() {
        let filter = NetworkFitFilter;
        let ctx = scheduling_context(
            vec![NetworkClass {
                object_meta: Some(ObjectMeta {
                    name: Some("frontend".to_string()),
                    namespace: Some("default".to_string()),
                    ..Default::default()
                }),
                spec: Some(NetworkClassSpec {
                    bridge: Some(BridgeNetworkSpec {
                        subnet: "10.42.0.0/24".to_string(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                status: Some(NetworkClassStatus {
                    ready_nodes: vec!["node-b".to_string()],
                    ..Default::default()
                }),
                ..Default::default()
            }],
            vec![],
            ship(vec![network_ref("NetworkClass", "frontend")]),
        );
        let node = node_with_plugins(&[
            ("loopback", true, "ready"),
            ("bridge", true, "ready"),
            ("host-local", true, "ready"),
        ]);

        match filter.filter(&ctx, &node) {
            FilterResult::Reject(reason) => assert!(reason.contains("not ready on node")),
            FilterResult::Accept => panic!("expected node to be rejected"),
        }
    }

    fn scheduling_context(
        network_classes: Vec<NetworkClass>,
        cluster_network_classes: Vec<ClusterNetworkClass>,
        ship: Ship,
    ) -> SchedulingContext {
        SchedulingContext {
            ship,
            ship_class: ShipClass::default(),
            all_cluster_network_classes: cluster_network_classes,
            all_network_classes: network_classes,
            all_runtime_classes: Vec::new(),
            all_ships: Vec::new(),
            all_nodes: Vec::new(),
            all_ship_classes: Vec::new(),
            all_persistent_volume_claims: Vec::new(),
            all_persistent_volumes: Vec::new(),
            all_storage_classes: Vec::new(),
            all_csi_nodes: Vec::new(),
            all_csi_drivers: Vec::new(),
            all_volume_attachments: Vec::new(),
        }
    }

    fn ship(network_class_ref: Vec<ShipNetworkClassReference>) -> Ship {
        Ship {
            object_meta: Some(ObjectMeta {
                name: Some("ship-a".to_string()),
                namespace: Some("default".to_string()),
                ..Default::default()
            }),
            spec: Some(ShipSpec {
                ship_class: "small".to_string(),
                network_class_ref,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn network_ref(kind: &str, name: &str) -> ShipNetworkClassReference {
        ShipNetworkClassReference {
            kind: kind.to_string(),
            name: name.to_string(),
            api_group: "core".to_string(),
        }
    }

    fn network_class(namespace: &str, name: &str) -> NetworkClass {
        NetworkClass {
            object_meta: Some(ObjectMeta {
                name: Some(name.to_string()),
                namespace: Some(namespace.to_string()),
                ..Default::default()
            }),
            spec: Some(NetworkClassSpec {
                bridge: Some(BridgeNetworkSpec {
                    subnet: "10.42.0.0/24".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn cluster_network_class(name: &str, port_mappings: bool) -> ClusterNetworkClass {
        let raw = if port_mappings {
            r#"{"cniVersion":"1.0.0","name":"overlay","plugins":[{"type":"flannel","delegate":{"type":"bridge","ipam":{"type":"host-local"}}},{"type":"portmap"}]}"#
        } else {
            r#"{"cniVersion":"1.0.0","name":"overlay","plugins":[{"type":"flannel","delegate":{"type":"bridge","ipam":{"type":"host-local"}}}]}"#
        };
        ClusterNetworkClass {
            object_meta: Some(ObjectMeta {
                name: Some(name.to_string()),
                ..Default::default()
            }),
            spec: Some(NetworkClassSpec {
                cni_config: Some(raw.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn node_with_plugins(plugins: &[(&str, bool, &str)]) -> Node {
        Node {
            object_meta: Some(ObjectMeta {
                name: Some("node-a".to_string()),
                ..Default::default()
            }),
            status: Some(NodeStatus {
                cni_plugins: plugins
                    .iter()
                    .map(|(name, ready, message)| NodeCniPluginStatus {
                        name: (*name).to_string(),
                        ready: Some(*ready),
                        message: (*message).to_string(),
                    })
                    .collect(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
}
