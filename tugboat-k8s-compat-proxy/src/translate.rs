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

use serde_json::{Map, Value, json};
use tugboat_resources::manifests::core::v1::{Node, Ship, StorageClass};
use tugboat_resources::manifests::meta::v1::ObjectMeta;
use tugboat_resources::manifests::storage::v1::{CsiDriver, CsiNode, VolumeAttachment};

/// Extracts a bearer token from an HTTP `Authorization` header value.
///
/// Rejects missing, non-Bearer, or empty tokens so the proxy never falls back
/// to a shared over-privileged credential.
pub fn extract_bearer_token(header_value: Option<&str>) -> Option<&str> {
    let raw = header_value?.trim();
    let (scheme, token) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("Bearer") {
        return None;
    }
    let token = token.trim();
    if token.is_empty() { None } else { Some(token) }
}

pub fn k8s_status(code: u16, reason: &str, message: &str) -> Value {
    json!({
        "kind": "Status",
        "apiVersion": "v1",
        "metadata": {},
        "status": if (200..300).contains(&code) { "Success" } else { "Failure" },
        "message": message,
        "reason": reason,
        "code": code,
    })
}

pub fn k8s_list(api_version: &str, kind: &str, items: Vec<Value>) -> Value {
    k8s_list_with_rv(api_version, kind, None, items)
}

pub fn k8s_list_with_rv(
    api_version: &str,
    kind: &str,
    resource_version: Option<&str>,
    items: Vec<Value>,
) -> Value {
    let mut metadata = Map::new();
    if let Some(rv) = resource_version.filter(|s| !s.is_empty()) {
        metadata.insert("resourceVersion".to_string(), Value::String(rv.to_string()));
    }
    json!({
        "apiVersion": api_version,
        "kind": kind,
        "metadata": Value::Object(metadata),
        "items": items,
    })
}

fn translate_metadata(meta: Option<&ObjectMeta>) -> Value {
    let mut obj = Map::new();
    let Some(meta) = meta else {
        return Value::Object(obj);
    };
    if let Some(name) = &meta.name {
        obj.insert("name".to_string(), Value::String(name.clone()));
    }
    if let Some(namespace) = &meta.namespace {
        obj.insert("namespace".to_string(), Value::String(namespace.clone()));
    }
    if let Some(uid) = &meta.uid {
        obj.insert("uid".to_string(), Value::String(uid.clone()));
    }
    if let Some(rv) = &meta.resource_version {
        obj.insert("resourceVersion".to_string(), Value::String(rv.clone()));
    }
    if !meta.labels.is_empty() {
        let labels = meta
            .labels
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect();
        obj.insert("labels".to_string(), Value::Object(labels));
    }
    if !meta.annotations.is_empty() {
        let annotations = meta
            .annotations
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect();
        obj.insert("annotations".to_string(), Value::Object(annotations));
    }
    if !meta.finalizers.is_empty() {
        obj.insert(
            "finalizers".to_string(),
            Value::Array(meta.finalizers.iter().cloned().map(Value::String).collect()),
        );
    }
    if let Some(deletion_timestamp) = &meta.deletion_timestamp
        && let Ok(val) = serde_json::to_value(deletion_timestamp)
    {
        obj.insert("deletionTimestamp".to_string(), val);
    }
    Value::Object(obj)
}

pub fn translate_node(node: &Node) -> Value {
    let mut spec = Map::new();
    if let Some(node_spec) = &node.spec {
        if let Some(unschedulable) = node_spec.unschedulable {
            spec.insert("unschedulable".to_string(), Value::Bool(unschedulable));
        }
        if !node_spec.taints.is_empty() {
            let taints = node_spec
                .taints
                .iter()
                .map(|t| {
                    json!({
                        "key": t.key,
                        "value": t.value,
                        "effect": t.effect,
                    })
                })
                .collect();
            spec.insert("taints".to_string(), Value::Array(taints));
        }
    }

    let mut addresses = Vec::new();
    if let Some(node_spec) = &node.spec {
        for ip in &node_spec.ips {
            addresses.push(json!({
                "type": "InternalIP",
                "address": ip,
            }));
        }
    }

    let conditions = node
        .status
        .as_ref()
        .map(|s| {
            s.conditions
                .iter()
                .map(|c| {
                    json!({
                        "type": c.r#type,
                        "status": c.status,
                        "message": c.message,
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    json!({
        "apiVersion": "v1",
        "kind": "Node",
        "metadata": translate_metadata(node.object_meta.as_ref()),
        "spec": Value::Object(spec),
        "status": {
            "addresses": addresses,
            "conditions": conditions,
        }
    })
}

pub fn translate_ship_to_pod(ship: &Ship) -> Value {
    let mut spec = Map::new();
    let mut containers = Vec::new();
    if let Some(ship_spec) = &ship.spec {
        if let Some(node_name) = &ship_spec.node_name {
            spec.insert("nodeName".to_string(), Value::String(node_name.clone()));
        }
        if let Some(sa) = &ship_spec.service_account_name {
            spec.insert("serviceAccountName".to_string(), Value::String(sa.clone()));
        }
        containers.push(json!({
            "name": "ship",
            "image": ship_spec.image,
        }));
    }
    spec.insert("containers".to_string(), Value::Array(containers));

    let mut status = Map::new();
    if let Some(ship_status) = &ship.status {
        let mut pod_ips = Vec::new();
        for ip in &ship_status.ips {
            if let Some(v4) = &ip.ipv4
                && !v4.is_empty()
            {
                pod_ips.push(json!({ "ip": v4 }));
            }
            if let Some(v6) = &ip.ipv6
                && !v6.is_empty()
            {
                pod_ips.push(json!({ "ip": v6 }));
            }
        }
        if let Some(first_ip) = pod_ips.first().and_then(|v| v.get("ip")).cloned() {
            status.insert("podIP".to_string(), first_ip);
        }
        if !pod_ips.is_empty() {
            status.insert("podIPs".to_string(), Value::Array(pod_ips));
        }

        if let Some(last) = ship_status.conditions.last() {
            status.insert("phase".to_string(), Value::String(last.status.clone()));
        }
    }

    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": translate_metadata(ship.object_meta.as_ref()),
        "spec": Value::Object(spec),
        "status": Value::Object(status),
    })
}

pub fn translate_csi_driver(driver: &CsiDriver) -> Value {
    let mut spec = Map::new();
    if let Some(d_spec) = &driver.spec {
        if let Some(v) = d_spec.attach_required {
            spec.insert("attachRequired".to_string(), Value::Bool(v));
        }
        if let Some(v) = d_spec.pod_info_on_mount {
            spec.insert("podInfoOnMount".to_string(), Value::Bool(v));
        }
        if let Some(v) = &d_spec.fs_group_policy {
            spec.insert("fsGroupPolicy".to_string(), Value::String(v.clone()));
        }
        if !d_spec.volume_lifecycle_modes.is_empty() {
            spec.insert(
                "volumeLifecycleModes".to_string(),
                Value::Array(
                    d_spec
                        .volume_lifecycle_modes
                        .iter()
                        .cloned()
                        .map(Value::String)
                        .collect(),
                ),
            );
        }
        if let Some(v) = d_spec.storage_capacity {
            spec.insert("storageCapacity".to_string(), Value::Bool(v));
        }
        if let Some(v) = d_spec.requires_republish {
            spec.insert("requiresRepublish".to_string(), Value::Bool(v));
        }
    }

    json!({
        "apiVersion": "storage.k8s.io/v1",
        "kind": "CSIDriver",
        "metadata": translate_metadata(driver.object_meta.as_ref()),
        "spec": Value::Object(spec),
    })
}

pub fn translate_csi_node(csi_node: &CsiNode) -> Value {
    let drivers = csi_node
        .spec
        .as_ref()
        .map(|s| {
            s.drivers
                .iter()
                .map(|d| {
                    let mut item = json!({
                        "name": d.name,
                        "nodeID": d.node_id,
                        "topologyKeys": d.topology_keys,
                    });
                    if let Some(count) = d.allocatable.as_ref().and_then(|a| a.count) {
                        item["allocatable"] = json!({ "count": count });
                    }
                    item
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    json!({
        "apiVersion": "storage.k8s.io/v1",
        "kind": "CSINode",
        "metadata": translate_metadata(csi_node.object_meta.as_ref()),
        "spec": {
            "drivers": drivers,
        }
    })
}

pub fn translate_volume_attachment(va: &VolumeAttachment) -> Value {
    let mut spec = Map::new();
    if let Some(va_spec) = &va.spec {
        spec.insert(
            "attacher".to_string(),
            Value::String(va_spec.attacher.clone()),
        );
        spec.insert(
            "nodeName".to_string(),
            Value::String(va_spec.node_name.clone()),
        );
        let mut source = Map::new();
        if let Some(pv_name) = va_spec
            .source
            .as_ref()
            .and_then(|s| s.persistent_volume_name.as_ref())
        {
            source.insert(
                "persistentVolumeName".to_string(),
                Value::String(pv_name.clone()),
            );
        }
        spec.insert("source".to_string(), Value::Object(source));
    }

    let mut status = Map::new();
    if let Some(va_status) = &va.status {
        status.insert("attached".to_string(), Value::Bool(va_status.attached));
        if !va_status.attachment_metadata.is_empty() {
            let meta = va_status
                .attachment_metadata
                .iter()
                .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                .collect();
            status.insert("attachmentMetadata".to_string(), Value::Object(meta));
        }
        if let Some(err) = &va_status.attach_error {
            status.insert("attachError".to_string(), json!({ "message": err.message }));
        }
        if let Some(err) = &va_status.detach_error {
            status.insert("detachError".to_string(), json!({ "message": err.message }));
        }
    }

    json!({
        "apiVersion": "storage.k8s.io/v1",
        "kind": "VolumeAttachment",
        "metadata": translate_metadata(va.object_meta.as_ref()),
        "spec": Value::Object(spec),
        "status": Value::Object(status),
    })
}

pub fn translate_storage_class(sc: &StorageClass) -> Value {
    let mut obj = json!({
        "apiVersion": "storage.k8s.io/v1",
        "kind": "StorageClass",
        "metadata": translate_metadata(sc.object_meta.as_ref()),
    });

    if let Some(sc_spec) = &sc.spec {
        obj["provisioner"] = Value::String(sc_spec.provisioner.clone());
        if !sc_spec.parameters.is_empty() {
            let params = sc_spec
                .parameters
                .iter()
                .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                .collect();
            obj["parameters"] = Value::Object(params);
        }
        if let Some(rp) = &sc_spec.reclaim_policy {
            obj["reclaimPolicy"] = Value::String(rp.clone());
        }
        if let Some(allow) = sc_spec.allow_volume_expansion {
            obj["allowVolumeExpansion"] = Value::Bool(allow);
        }
        if let Some(mode) = &sc_spec.volume_binding_mode {
            obj["volumeBindingMode"] = Value::String(mode.clone());
        }
        if !sc_spec.mount_options.is_empty() {
            obj["mountOptions"] = Value::Array(
                sc_spec
                    .mount_options
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            );
        }
    }

    obj
}

#[cfg(test)]
mod tests_re_review {
    use super::*;
    use tugboat_resources::manifests::meta::v1::{ObjectMeta, Time};

    #[test]
    fn translate_metadata_includes_deletion_timestamp() {
        let meta = ObjectMeta {
            name: Some("va-1".to_string()),
            deletion_timestamp: Some(Time {
                seconds: 1_700_000_000,
                nanos: 0,
            }),
            ..Default::default()
        };
        let translated = translate_metadata(Some(&meta));
        assert!(translated.get("deletionTimestamp").is_some());
        assert_eq!(translated.get("name").and_then(Value::as_str), Some("va-1"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tugboat_resources::manifests::core::v1::{
        NodeCondition, NodeSpec, NodeStatus, ShipCondition, ShipIp, ShipSpec, ShipStatus,
        StorageClassSpec,
    };
    use tugboat_resources::manifests::storage::v1::{
        CsiDriverSpec, CsiNodeDriver, CsiNodeSpec, VolumeAttachmentSource, VolumeAttachmentSpec,
        VolumeAttachmentStatus, VolumeError, VolumeNodeResources,
    };

    #[test]
    fn extracts_bearer_token_strictly() {
        assert_eq!(extract_bearer_token(None), None);
        assert_eq!(extract_bearer_token(Some("")), None);
        assert_eq!(extract_bearer_token(Some("Basic abc")), None);
        assert_eq!(extract_bearer_token(Some("Bearer   ")), None);
        assert_eq!(
            extract_bearer_token(Some("Bearer my-token-123")),
            Some("my-token-123")
        );
        assert_eq!(
            extract_bearer_token(Some("bearer lower-case-token")),
            Some("lower-case-token")
        );
    }

    #[test]
    fn translates_node_to_k8s_v1_node() {
        let node = Node {
            object_meta: Some(ObjectMeta {
                name: Some("worker-1".to_string()),
                labels: HashMap::from([(
                    "topology.tugboat.cloud/zone".to_string(),
                    "z1".to_string(),
                )]),
                ..Default::default()
            }),
            spec: Some(NodeSpec {
                ips: vec!["10.0.0.10".to_string()],
                unschedulable: Some(false),
                ..Default::default()
            }),
            status: Some(NodeStatus {
                conditions: vec![NodeCondition {
                    r#type: "Ready".to_string(),
                    status: "True".to_string(),
                    message: "ok".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };

        let translated = translate_node(&node);
        assert_eq!(translated["apiVersion"], "v1");
        assert_eq!(translated["kind"], "Node");
        assert_eq!(translated["metadata"]["name"], "worker-1");
        assert_eq!(translated["status"]["addresses"][0]["address"], "10.0.0.10");
        assert_eq!(translated["status"]["conditions"][0]["type"], "Ready");
    }

    #[test]
    fn translates_ship_to_k8s_v1_pod() {
        let ship = Ship {
            object_meta: Some(ObjectMeta {
                name: Some("vm-1".to_string()),
                namespace: Some("default".to_string()),
                ..Default::default()
            }),
            spec: Some(ShipSpec {
                image: "ghcr.io/example/vm:latest".to_string(),
                node_name: Some("worker-1".to_string()),
                service_account_name: Some("app-sa".to_string()),
                ..Default::default()
            }),
            status: Some(ShipStatus {
                ips: vec![ShipIp {
                    nic: "eth0".to_string(),
                    ipv4: Some("10.244.0.5".to_string()),
                    ipv6: Some("fd00::5".to_string()),
                }],
                conditions: vec![ShipCondition {
                    status: "Running".to_string(),
                    message: "started".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };

        let translated = translate_ship_to_pod(&ship);
        assert_eq!(translated["apiVersion"], "v1");
        assert_eq!(translated["kind"], "Pod");
        assert_eq!(translated["metadata"]["namespace"], "default");
        assert_eq!(translated["spec"]["nodeName"], "worker-1");
        assert_eq!(translated["spec"]["serviceAccountName"], "app-sa");
        assert_eq!(translated["status"]["podIP"], "10.244.0.5");
        assert_eq!(translated["status"]["podIPs"][1]["ip"], "fd00::5");
        assert_eq!(translated["status"]["phase"], "Running");
    }

    #[test]
    fn translates_storage_v1_resources() {
        let driver = CsiDriver {
            object_meta: Some(ObjectMeta {
                name: Some("nfs.csi.k8s.io".to_string()),
                ..Default::default()
            }),
            spec: Some(CsiDriverSpec {
                attach_required: Some(false),
                pod_info_on_mount: Some(true),
                fs_group_policy: Some("File".to_string()),
                volume_lifecycle_modes: vec!["Persistent".to_string()],
                storage_capacity: Some(false),
                requires_republish: Some(false),
            }),
            ..Default::default()
        };
        let d_json = translate_csi_driver(&driver);
        assert_eq!(d_json["apiVersion"], "storage.k8s.io/v1");
        assert_eq!(d_json["kind"], "CSIDriver");
        assert_eq!(d_json["spec"]["attachRequired"], false);

        let csi_node = CsiNode {
            object_meta: Some(ObjectMeta {
                name: Some("worker-1".to_string()),
                ..Default::default()
            }),
            spec: Some(CsiNodeSpec {
                drivers: vec![CsiNodeDriver {
                    name: "nfs.csi.k8s.io".to_string(),
                    node_id: "worker-1".to_string(),
                    topology_keys: vec!["topology.tugboat.cloud/zone".to_string()],
                    allocatable: Some(VolumeNodeResources { count: Some(32) }),
                }],
            }),
            ..Default::default()
        };
        let n_json = translate_csi_node(&csi_node);
        assert_eq!(n_json["kind"], "CSINode");
        assert_eq!(n_json["spec"]["drivers"][0]["nodeID"], "worker-1");
        assert_eq!(n_json["spec"]["drivers"][0]["allocatable"]["count"], 32);

        let va = VolumeAttachment {
            object_meta: Some(ObjectMeta {
                name: Some("csi-abc".to_string()),
                ..Default::default()
            }),
            spec: Some(VolumeAttachmentSpec {
                attacher: "ebs.csi.aws.com".to_string(),
                node_name: "worker-1".to_string(),
                source: Some(VolumeAttachmentSource {
                    persistent_volume_name: Some("pv-1".to_string()),
                }),
            }),
            status: Some(VolumeAttachmentStatus {
                attached: true,
                attachment_metadata: HashMap::from([(
                    "dev".to_string(),
                    "/dev/nvme1n1".to_string(),
                )]),
                attach_error: Some(VolumeError {
                    message: "transient".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let va_json = translate_volume_attachment(&va);
        assert_eq!(va_json["kind"], "VolumeAttachment");
        assert_eq!(va_json["spec"]["source"]["persistentVolumeName"], "pv-1");
        assert_eq!(va_json["status"]["attached"], true);
        assert_eq!(
            va_json["status"]["attachmentMetadata"]["dev"],
            "/dev/nvme1n1"
        );

        let sc = StorageClass {
            object_meta: Some(ObjectMeta {
                name: Some("fast".to_string()),
                ..Default::default()
            }),
            spec: Some(StorageClassSpec {
                provisioner: "ebs.csi.aws.com".to_string(),
                reclaim_policy: Some("Delete".to_string()),
                allow_volume_expansion: Some(true),
                volume_binding_mode: Some("WaitForFirstConsumer".to_string()),
                parameters: HashMap::from([("type".to_string(), "gp3".to_string())]),
                mount_options: vec!["noatime".to_string()],
                ..Default::default()
            }),
            ..Default::default()
        };
        let sc_json = translate_storage_class(&sc);
        assert_eq!(sc_json["kind"], "StorageClass");
        assert_eq!(sc_json["provisioner"], "ebs.csi.aws.com");
        assert_eq!(sc_json["allowVolumeExpansion"], true);
        assert_eq!(sc_json["parameters"]["type"], "gp3");
    }
}
