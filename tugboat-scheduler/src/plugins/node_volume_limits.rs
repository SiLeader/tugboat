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

use std::collections::{HashMap, HashSet};

use crate::framework::{FilterPlugin, FilterResult, SchedulingContext};
use tugboat_resources::manifests::core::v1::Node;

/// Rejects nodes where attaching the Ship's CSI volumes would exceed the
/// `allocatable.count` reported in `CsiNode.spec.drivers[]`.
pub struct NodeVolumeLimitsFilter;

impl FilterPlugin for NodeVolumeLimitsFilter {
    fn name(&self) -> &str {
        "NodeVolumeLimits"
    }

    fn filter(&self, ctx: &SchedulingContext, node: &Node) -> FilterResult {
        let node_name = node
            .object_meta
            .as_ref()
            .and_then(|meta| meta.name.as_deref())
            .unwrap_or("");
        let Some(csi_node) = ctx.find_csi_node(node_name) else {
            return FilterResult::Accept;
        };
        let Some(spec) = csi_node.spec.as_ref() else {
            return FilterResult::Accept;
        };

        let mut limits: HashMap<&str, usize> = HashMap::new();
        for driver in &spec.drivers {
            if let Some(count) = driver
                .allocatable
                .as_ref()
                .and_then(|alloc| alloc.count)
                .filter(|&count| count >= 0)
            {
                limits.insert(driver.name.as_str(), count as usize);
            }
        }
        if limits.is_empty() {
            return FilterResult::Accept;
        }

        // Track existing VolumeAttachments on this node per driver.
        let mut attached_by_driver: HashMap<&str, usize> = HashMap::new();
        let mut already_attached_pvs: HashSet<&str> = HashSet::new();
        let pv_by_name: HashMap<&str, _> = ctx
            .all_persistent_volumes
            .iter()
            .filter_map(|pv| {
                pv.object_meta
                    .as_ref()
                    .and_then(|m| m.name.as_deref())
                    .map(|name| (name, pv))
            })
            .collect();

        for va in &ctx.all_volume_attachments {
            let Some(va_spec) = va.spec.as_ref() else {
                continue;
            };
            if va_spec.node_name != node_name {
                continue;
            }
            if !limits.contains_key(va_spec.attacher.as_str()) {
                continue;
            }
            *attached_by_driver
                .entry(va_spec.attacher.as_str())
                .or_insert(0) += 1;
            if let Some(pv_name) = va_spec
                .source
                .as_ref()
                .and_then(|src| src.persistent_volume_name.as_deref())
                .filter(|name| !name.is_empty())
            {
                already_attached_pvs.insert(pv_name);
            }
        }

        // Also count distinct volumes referenced by Ships already scheduled on or migrating to this node
        // (covers attachRequired=false drivers, AttachDetachController lag, and unbound WFFC PVCs).
        let mut already_counted_wffc: HashSet<(&str, &str)> = HashSet::new();
        for ship in &ctx.all_ships {
            let Some(ship_spec) = ship.spec.as_ref() else {
                continue;
            };
            if ship_spec.node_name.as_deref() != Some(node_name)
                && ship_spec.target_node_name.as_deref() != Some(node_name)
            {
                continue;
            }
            let ship_ns = ship
                .object_meta
                .as_ref()
                .and_then(|m| m.namespace.as_deref())
                .unwrap_or("default");
            let mut claim_names: Vec<&str> = Vec::new();
            for claim_ref in &ship_spec.volume_claim_ref {
                if !claim_ref.name.is_empty() && !claim_names.contains(&claim_ref.name.as_str()) {
                    claim_names.push(claim_ref.name.as_str());
                }
            }
            for vol in &ship_spec.volumes {
                if let Some(pvc_src) = vol.persistent_volume_claim.as_ref()
                    && !pvc_src.claim_name.is_empty()
                    && !claim_names.contains(&pvc_src.claim_name.as_str())
                {
                    claim_names.push(pvc_src.claim_name.as_str());
                }
            }
            for claim_name in claim_names {
                let Some(pvc) = ctx.all_persistent_volume_claims.iter().find(|pvc| {
                    let meta = pvc.object_meta.as_ref();
                    meta.and_then(|m| m.namespace.as_deref()) == Some(ship_ns)
                        && meta.and_then(|m| m.name.as_deref()) == Some(claim_name)
                }) else {
                    continue;
                };
                if let Some(pv_name) = pvc
                    .spec
                    .as_ref()
                    .and_then(|s| s.volume_name.as_deref())
                    .filter(|n| !n.is_empty())
                {
                    if !already_attached_pvs.insert(pv_name) {
                        continue;
                    }
                    if let Some(pv) = pv_by_name.get(pv_name)
                        && let Some(driver) = pv
                            .spec
                            .as_ref()
                            .and_then(|s| s.csi.as_ref())
                            .map(|c| c.driver.as_str())
                        && limits.contains_key(driver)
                    {
                        *attached_by_driver.entry(driver).or_insert(0) += 1;
                    }
                } else if ctx.is_unbound_wffc_claim(pvc)
                    && already_counted_wffc.insert((ship_ns, claim_name))
                    && let Some(sc_name) = pvc
                        .spec
                        .as_ref()
                        .and_then(|s| s.storage_class_name.as_deref())
                        .filter(|name| !name.is_empty())
                    && let Some(provisioner) = ctx
                        .find_storage_class(sc_name)
                        .and_then(|sc| sc.spec.as_ref())
                        .map(|s| s.provisioner.as_str())
                        .filter(|p| !p.is_empty())
                    && limits.contains_key(provisioner)
                {
                    *attached_by_driver.entry(provisioner).or_insert(0) += 1;
                }
            }
        }

        // Count distinct new bound PVs and unbound WFFC PVCs requested by this Ship.
        let mut new_by_driver: HashMap<&str, usize> = HashMap::new();
        let mut seen_pvs: HashSet<&str> = HashSet::new();
        for pv in ctx.ship_bound_persistent_volumes() {
            let Some(pv_name) = pv
                .object_meta
                .as_ref()
                .and_then(|meta| meta.name.as_deref())
            else {
                continue;
            };
            if !seen_pvs.insert(pv_name) || already_attached_pvs.contains(pv_name) {
                continue;
            }
            let Some(driver) = pv
                .spec
                .as_ref()
                .and_then(|spec| spec.csi.as_ref())
                .map(|csi| csi.driver.as_str())
                .filter(|driver| !driver.is_empty())
            else {
                continue;
            };
            if limits.contains_key(driver) {
                *new_by_driver.entry(driver).or_insert(0) += 1;
            }
        }

        let mut seen_wffc: HashSet<(&str, &str)> = HashSet::new();
        for pvc in ctx.ship_persistent_volume_claims() {
            if !ctx.is_unbound_wffc_claim(pvc) {
                continue;
            }
            let meta = pvc.object_meta.as_ref();
            let ns = meta.and_then(|m| m.namespace.as_deref()).unwrap_or("");
            let name = meta.and_then(|m| m.name.as_deref()).unwrap_or("");
            if !seen_wffc.insert((ns, name)) || already_counted_wffc.contains(&(ns, name)) {
                continue;
            }
            let Some(sc_name) = pvc
                .spec
                .as_ref()
                .and_then(|spec| spec.storage_class_name.as_deref())
                .filter(|name| !name.is_empty())
            else {
                continue;
            };
            let Some(provisioner) = ctx
                .find_storage_class(sc_name)
                .and_then(|sc| sc.spec.as_ref())
                .map(|spec| spec.provisioner.as_str())
                .filter(|provisioner| !provisioner.is_empty())
            else {
                continue;
            };
            if limits.contains_key(provisioner) {
                *new_by_driver.entry(provisioner).or_insert(0) += 1;
            }
        }

        for (driver, requested) in new_by_driver {
            let limit = limits[driver];
            let current = attached_by_driver.get(driver).copied().unwrap_or(0);
            if current.saturating_add(requested) > limit {
                return FilterResult::Reject(format!(
                    "Node '{node_name}' exceeds volume limit for CSI driver '{driver}' ({current} attached + {requested} requested > {limit})"
                ));
            }
        }

        FilterResult::Accept
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tugboat_resources::manifests::core::v1::{
        CsiPersistentVolumeSource, PersistentVolume, PersistentVolumeClaim,
        PersistentVolumeClaimSpec, PersistentVolumeClaimVolumeSource, PersistentVolumeSpec, Ship,
        ShipClass, ShipSpec, ShipVolume,
    };
    use tugboat_resources::manifests::meta::v1::ObjectMeta;
    use tugboat_resources::manifests::storage::v1::{
        CsiNode, CsiNodeDriver, CsiNodeSpec, VolumeAttachment, VolumeAttachmentSource,
        VolumeAttachmentSpec, VolumeNodeResources,
    };

    fn make_node(name: &str) -> Node {
        Node {
            object_meta: Some(ObjectMeta {
                name: Some(name.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn make_csi_node_with_limit(node: &str, driver: &str, limit: i32) -> CsiNode {
        CsiNode {
            object_meta: Some(ObjectMeta {
                name: Some(node.to_string()),
                ..Default::default()
            }),
            spec: Some(CsiNodeSpec {
                drivers: vec![CsiNodeDriver {
                    name: driver.to_string(),
                    node_id: node.to_string(),
                    allocatable: Some(VolumeNodeResources { count: Some(limit) }),
                    ..Default::default()
                }],
            }),
            ..Default::default()
        }
    }

    fn make_va(node: &str, driver: &str, pv_name: &str) -> VolumeAttachment {
        VolumeAttachment {
            object_meta: Some(ObjectMeta {
                name: Some(format!("va-{pv_name}")),
                ..Default::default()
            }),
            spec: Some(VolumeAttachmentSpec {
                attacher: driver.to_string(),
                node_name: node.to_string(),
                source: Some(VolumeAttachmentSource {
                    persistent_volume_name: Some(pv_name.to_string()),
                }),
            }),
            ..Default::default()
        }
    }

    fn make_pv_pvc(
        name: &str,
        driver: &str,
    ) -> (PersistentVolumeClaim, PersistentVolume, ShipVolume) {
        let pv = PersistentVolume {
            object_meta: Some(ObjectMeta {
                name: Some(format!("pv-{name}")),
                ..Default::default()
            }),
            spec: Some(PersistentVolumeSpec {
                csi: Some(CsiPersistentVolumeSource {
                    driver: driver.to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let pvc = PersistentVolumeClaim {
            object_meta: Some(ObjectMeta {
                name: Some(format!("pvc-{name}")),
                namespace: Some("default".to_string()),
                ..Default::default()
            }),
            spec: Some(PersistentVolumeClaimSpec {
                volume_name: Some(format!("pv-{name}")),
                ..Default::default()
            }),
            ..Default::default()
        };
        let vol = ShipVolume {
            name: name.to_string(),
            persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                claim_name: format!("pvc-{name}"),
            }),
            ..Default::default()
        };
        (pvc, pv, vol)
    }

    #[test]
    fn rejects_when_existing_plus_requested_exceeds_limit() {
        let (pvc, pv, vol) = make_pv_pvc("new", "ebs.csi.aws.com");
        let ctx = SchedulingContext {
            ship: Ship {
                object_meta: Some(ObjectMeta {
                    namespace: Some("default".to_string()),
                    ..Default::default()
                }),
                spec: Some(ShipSpec {
                    volumes: vec![vol],
                    ..Default::default()
                }),
                ..Default::default()
            },
            ship_class: ShipClass::default(),
            all_cluster_network_classes: Vec::new(),
            all_network_classes: Vec::new(),
            all_runtime_classes: Vec::new(),
            all_ships: Vec::new(),
            all_nodes: Vec::new(),
            all_ship_classes: Vec::new(),
            all_persistent_volume_claims: vec![pvc],
            all_persistent_volumes: vec![pv],
            all_storage_classes: Vec::new(),
            all_csi_nodes: vec![make_csi_node_with_limit("node-a", "ebs.csi.aws.com", 2)],
            all_csi_drivers: Vec::new(),
            all_volume_attachments: vec![
                make_va("node-a", "ebs.csi.aws.com", "pv-old-1"),
                make_va("node-a", "ebs.csi.aws.com", "pv-old-2"),
            ],
        };

        assert!(matches!(
            NodeVolumeLimitsFilter.filter(&ctx, &make_node("node-a")),
            FilterResult::Reject(msg) if msg.contains("exceeds volume limit")
        ));
    }

    #[test]
    fn accepts_already_attached_pv_at_limit() {
        let (pvc, pv, vol) = make_pv_pvc("old-1", "ebs.csi.aws.com");
        let ctx = SchedulingContext {
            ship: Ship {
                object_meta: Some(ObjectMeta {
                    namespace: Some("default".to_string()),
                    ..Default::default()
                }),
                spec: Some(ShipSpec {
                    volumes: vec![vol],
                    ..Default::default()
                }),
                ..Default::default()
            },
            ship_class: ShipClass::default(),
            all_cluster_network_classes: Vec::new(),
            all_network_classes: Vec::new(),
            all_runtime_classes: Vec::new(),
            all_ships: Vec::new(),
            all_nodes: Vec::new(),
            all_ship_classes: Vec::new(),
            all_persistent_volume_claims: vec![pvc],
            all_persistent_volumes: vec![pv],
            all_storage_classes: Vec::new(),
            all_csi_nodes: vec![make_csi_node_with_limit("node-a", "ebs.csi.aws.com", 1)],
            all_csi_drivers: Vec::new(),
            all_volume_attachments: vec![make_va("node-a", "ebs.csi.aws.com", "pv-old-1")],
        };

        assert!(matches!(
            NodeVolumeLimitsFilter.filter(&ctx, &make_node("node-a")),
            FilterResult::Accept
        ));
    }
}
