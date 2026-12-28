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

use std::collections::BTreeSet;

use crate::framework::{FilterPlugin, FilterResult, SchedulingContext};
use tugboat_resources::manifests::core::v1::Node;

/// Rejects nodes that do not register and report healthy status for every CSI
/// driver required by a Ship's bound PersistentVolumes and unbound
/// WaitForFirstConsumer PersistentVolumeClaims.
///
/// If the cluster has no `CsiNode` resources reported yet, every node is
/// accepted so minimal or non-CSI deployments remain schedulable.
pub struct CsiDriverFitFilter;

impl FilterPlugin for CsiDriverFitFilter {
    fn name(&self) -> &str {
        "CsiDriverFit"
    }

    fn filter(&self, ctx: &SchedulingContext, node: &Node) -> FilterResult {
        if ctx.all_csi_nodes.is_empty() {
            return FilterResult::Accept;
        }

        let required_drivers = collect_required_drivers(ctx);
        if required_drivers.is_empty() {
            return FilterResult::Accept;
        }

        let node_name = node
            .object_meta
            .as_ref()
            .and_then(|meta| meta.name.as_deref())
            .unwrap_or("");
        let Some(csi_node) = ctx.find_csi_node(node_name) else {
            return FilterResult::Reject(format!(
                "Node '{node_name}' has no CsiNode registration for required CSI driver(s)"
            ));
        };

        let spec_drivers = csi_node
            .spec
            .as_ref()
            .map(|spec| spec.drivers.as_slice())
            .unwrap_or(&[]);
        let status_drivers = csi_node
            .status
            .as_ref()
            .map(|status| status.drivers.as_slice())
            .unwrap_or(&[]);

        for driver in required_drivers {
            if !spec_drivers.iter().any(|item| item.name == driver) {
                return FilterResult::Reject(format!(
                    "Node '{node_name}' does not have CSI driver '{driver}' registered"
                ));
            }
            if !status_drivers.is_empty() {
                match status_drivers.iter().find(|item| item.name == driver) {
                    Some(driver_status) if driver_status.ready => {}
                    Some(_) => {
                        return FilterResult::Reject(format!(
                            "Node '{node_name}' reports CSI driver '{driver}' is not ready"
                        ));
                    }
                    None => {
                        return FilterResult::Reject(format!(
                            "Node '{node_name}' has no readiness status for CSI driver '{driver}'"
                        ));
                    }
                }
            }
        }

        FilterResult::Accept
    }
}

fn collect_required_drivers(ctx: &SchedulingContext) -> BTreeSet<String> {
    let mut drivers = BTreeSet::new();

    for pv in ctx.ship_bound_persistent_volumes() {
        if let Some(driver) = pv
            .spec
            .as_ref()
            .and_then(|spec| spec.csi.as_ref())
            .map(|csi| csi.driver.trim())
            .filter(|driver| !driver.is_empty())
        {
            drivers.insert(driver.to_string());
        }
    }

    for pvc in ctx.ship_persistent_volume_claims() {
        if !ctx.is_unbound_wffc_claim(pvc) {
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
        if let Some(provisioner) = ctx
            .find_storage_class(sc_name)
            .and_then(|sc| sc.spec.as_ref())
            .map(|spec| spec.provisioner.trim())
            .filter(|provisioner| !provisioner.is_empty())
        {
            drivers.insert(provisioner.to_string());
        }
    }

    drivers
}

#[cfg(test)]
mod tests {
    use super::*;
    use tugboat_resources::manifests::core::v1::{
        CsiPersistentVolumeSource, PersistentVolume, PersistentVolumeClaim,
        PersistentVolumeClaimSpec, PersistentVolumeClaimVolumeSource, PersistentVolumeSpec, Ship,
        ShipClass, ShipSpec, ShipVolume, StorageClass, StorageClassSpec,
    };
    use tugboat_resources::manifests::meta::v1::ObjectMeta;
    use tugboat_resources::manifests::storage::v1::{
        CsiNode, CsiNodeDriver, CsiNodeDriverStatus, CsiNodeSpec, CsiNodeStatus,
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

    fn make_csi_node(name: &str, driver: &str, ready: Option<bool>) -> CsiNode {
        CsiNode {
            object_meta: Some(ObjectMeta {
                name: Some(name.to_string()),
                ..Default::default()
            }),
            spec: Some(CsiNodeSpec {
                drivers: vec![CsiNodeDriver {
                    name: driver.to_string(),
                    node_id: name.to_string(),
                    ..Default::default()
                }],
            }),
            status: ready.map(|is_ready| CsiNodeStatus {
                drivers: vec![CsiNodeDriverStatus {
                    name: driver.to_string(),
                    ready: is_ready,
                    ..Default::default()
                }],
            }),
            ..Default::default()
        }
    }

    fn base_ctx(
        pvcs: Vec<PersistentVolumeClaim>,
        pvs: Vec<PersistentVolume>,
        storage_classes: Vec<StorageClass>,
        csi_nodes: Vec<CsiNode>,
    ) -> SchedulingContext {
        SchedulingContext {
            ship: Ship {
                object_meta: Some(ObjectMeta {
                    namespace: Some("default".to_string()),
                    ..Default::default()
                }),
                spec: Some(ShipSpec {
                    volumes: vec![ShipVolume {
                        name: "data".to_string(),
                        persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                            claim_name: "pvc-1".to_string(),
                        }),
                        ..Default::default()
                    }],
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
            all_persistent_volume_claims: pvcs,
            all_persistent_volumes: pvs,
            all_storage_classes: storage_classes,
            all_csi_nodes: csi_nodes,
            all_csi_drivers: Vec::new(),
            all_volume_attachments: Vec::new(),
        }
    }

    #[test]
    fn accepts_when_no_csi_nodes_exist_in_cluster() {
        let pv = PersistentVolume {
            object_meta: Some(ObjectMeta {
                name: Some("pv-1".to_string()),
                ..Default::default()
            }),
            spec: Some(PersistentVolumeSpec {
                csi: Some(CsiPersistentVolumeSource {
                    driver: "nfs.csi.k8s.io".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let pvc = PersistentVolumeClaim {
            object_meta: Some(ObjectMeta {
                name: Some("pvc-1".to_string()),
                namespace: Some("default".to_string()),
                ..Default::default()
            }),
            spec: Some(PersistentVolumeClaimSpec {
                volume_name: Some("pv-1".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = base_ctx(vec![pvc], vec![pv], Vec::new(), Vec::new());
        assert!(matches!(
            CsiDriverFitFilter.filter(&ctx, &make_node("node-a")),
            FilterResult::Accept
        ));
    }

    #[test]
    fn rejects_node_missing_required_driver_for_bound_pv() {
        let pv = PersistentVolume {
            object_meta: Some(ObjectMeta {
                name: Some("pv-1".to_string()),
                ..Default::default()
            }),
            spec: Some(PersistentVolumeSpec {
                csi: Some(CsiPersistentVolumeSource {
                    driver: "nfs.csi.k8s.io".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let pvc = PersistentVolumeClaim {
            object_meta: Some(ObjectMeta {
                name: Some("pvc-1".to_string()),
                namespace: Some("default".to_string()),
                ..Default::default()
            }),
            spec: Some(PersistentVolumeClaimSpec {
                volume_name: Some("pv-1".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = base_ctx(
            vec![pvc],
            vec![pv],
            Vec::new(),
            vec![make_csi_node("node-a", "other.csi.k8s.io", Some(true))],
        );
        assert!(matches!(
            CsiDriverFitFilter.filter(&ctx, &make_node("node-a")),
            FilterResult::Reject(msg) if msg.contains("nfs.csi.k8s.io")
        ));
    }

    #[test]
    fn rejects_node_with_unready_driver_for_wffc_pvc() {
        let pvc = PersistentVolumeClaim {
            object_meta: Some(ObjectMeta {
                name: Some("pvc-1".to_string()),
                namespace: Some("default".to_string()),
                ..Default::default()
            }),
            spec: Some(PersistentVolumeClaimSpec {
                storage_class_name: Some("fast".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let sc = StorageClass {
            object_meta: Some(ObjectMeta {
                name: Some("fast".to_string()),
                ..Default::default()
            }),
            spec: Some(StorageClassSpec {
                provisioner: "ebs.csi.aws.com".to_string(),
                volume_binding_mode: Some("WaitForFirstConsumer".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = base_ctx(
            vec![pvc],
            Vec::new(),
            vec![sc],
            vec![make_csi_node("node-a", "ebs.csi.aws.com", Some(false))],
        );
        assert!(matches!(
            CsiDriverFitFilter.filter(&ctx, &make_node("node-a")),
            FilterResult::Reject(msg) if msg.contains("not ready")
        ));
    }

    #[test]
    fn accepts_node_when_driver_registered_and_ready() {
        let pv = PersistentVolume {
            object_meta: Some(ObjectMeta {
                name: Some("pv-1".to_string()),
                ..Default::default()
            }),
            spec: Some(PersistentVolumeSpec {
                csi: Some(CsiPersistentVolumeSource {
                    driver: "nfs.csi.k8s.io".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let pvc = PersistentVolumeClaim {
            object_meta: Some(ObjectMeta {
                name: Some("pvc-1".to_string()),
                namespace: Some("default".to_string()),
                ..Default::default()
            }),
            spec: Some(PersistentVolumeClaimSpec {
                volume_name: Some("pv-1".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = base_ctx(
            vec![pvc],
            vec![pv],
            Vec::new(),
            vec![make_csi_node("node-a", "nfs.csi.k8s.io", Some(true))],
        );
        assert!(matches!(
            CsiDriverFitFilter.filter(&ctx, &make_node("node-a")),
            FilterResult::Accept
        ));
    }
}
