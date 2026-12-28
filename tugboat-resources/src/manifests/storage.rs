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

pub mod v1 {
    use crate::ObjectMetaResource;
    use crate::validators::{NameValidator, NamespaceProhibitedValidator, Validator};
    use crate::{apply_resource, apply_validators, resource_api};
    use sha2::{Digest, Sha256};

    include!(concat!(env!("OUT_DIR"), "/tugboat.storage.v1.rs"));

    /// Computes the deterministic `VolumeAttachment` name for a
    /// `(node_name, attacher, pv_name)` triple.
    pub fn deterministic_attachment_name(node_name: &str, attacher: &str, pv_name: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(node_name.as_bytes());
        hasher.update(*b"\0");
        hasher.update(attacher.as_bytes());
        hasher.update(*b"\0");
        hasher.update(pv_name.as_bytes());
        let digest = hasher.finalize();
        let mut out = String::with_capacity(4 + 32);
        out.push_str("csi-");
        for byte in &digest[..16] {
            out.push_str(&format!("{byte:02x}"));
        }
        out
    }

    apply_resource!(CsiDriver, resource_api::CSI_DRIVER, cluster);
    apply_resource!(CsiNode, resource_api::CSI_NODE, cluster);
    apply_resource!(VolumeAttachment, resource_api::VOLUME_ATTACHMENT, cluster);

    apply_validators!(
        CsiDriver,
        validators CsiDriverNameValidator,
        NamespaceProhibitedValidator,
        CsiDriverSpecValidator
    );
    apply_validators!(
        CsiNode,
        validators CsiDriverNameValidator,
        NamespaceProhibitedValidator,
        CsiNodeSpecValidator
    );
    apply_validators!(
        VolumeAttachment,
        validators NameValidator,
        NamespaceProhibitedValidator,
        VolumeAttachmentSpecValidator
    );

    pub struct CsiDriverNameValidator;
    impl<T: ObjectMetaResource> Validator<T> for CsiDriverNameValidator {
        fn validate(&self, value: &T) -> bool {
            let Some(meta) = value.object_meta() else {
                return false;
            };
            meta.name
                .as_deref()
                .is_some_and(NameValidator::is_valid_dns_subdomain)
        }
    }

    pub struct CsiDriverSpecValidator;
    impl Validator<CsiDriver> for CsiDriverSpecValidator {
        fn validate(&self, value: &CsiDriver) -> bool {
            let Some(spec) = value.spec.as_ref() else {
                return true;
            };
            if let Some(policy) = spec.fs_group_policy.as_deref()
                && !matches!(policy, "ReadWriteOnceWithFSType" | "File" | "None")
            {
                return false;
            }
            spec.volume_lifecycle_modes
                .iter()
                .all(|mode| matches!(mode.as_str(), "Persistent" | "Ephemeral"))
        }
    }

    pub struct CsiNodeSpecValidator;
    impl Validator<CsiNode> for CsiNodeSpecValidator {
        fn validate(&self, value: &CsiNode) -> bool {
            let Some(spec) = value.spec.as_ref() else {
                return true;
            };
            let mut seen = std::collections::HashSet::new();
            spec.drivers.iter().all(|driver| {
                !driver.name.trim().is_empty()
                    && !driver.node_id.trim().is_empty()
                    && seen.insert(driver.name.as_str())
                    && driver
                        .allocatable
                        .as_ref()
                        .and_then(|alloc| alloc.count)
                        .is_none_or(|count| count >= 0)
            })
        }
    }

    pub struct VolumeAttachmentSpecValidator;
    impl Validator<VolumeAttachment> for VolumeAttachmentSpecValidator {
        fn validate(&self, value: &VolumeAttachment) -> bool {
            let Some(spec) = value.spec.as_ref() else {
                return false;
            };
            if spec.attacher.trim().is_empty() || spec.node_name.trim().is_empty() {
                return false;
            }
            spec.source
                .as_ref()
                .and_then(|source| source.persistent_volume_name.as_deref())
                .is_some_and(|pv| !pv.trim().is_empty())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::manifests::meta::v1::ObjectMeta;
        use crate::validators::Validatable;

        #[test]
        fn csi_driver_validates_policy_and_lifecycle_modes() {
            let driver = CsiDriver {
                object_meta: Some(ObjectMeta {
                    name: Some("nfs.csi.k8s.io".to_string()),
                    ..Default::default()
                }),
                spec: Some(CsiDriverSpec {
                    attach_required: Some(false),
                    fs_group_policy: Some("File".to_string()),
                    volume_lifecycle_modes: vec!["Persistent".to_string()],
                    ..Default::default()
                }),
                ..Default::default()
            };
            assert!(driver.validate());

            let mut invalid = driver;
            invalid.spec.as_mut().unwrap().fs_group_policy = Some("Invalid".to_string());
            assert!(!invalid.validate());
        }

        #[test]
        fn csi_node_rejects_empty_node_id() {
            let node = CsiNode {
                object_meta: Some(ObjectMeta {
                    name: Some("node-a".to_string()),
                    ..Default::default()
                }),
                spec: Some(CsiNodeSpec {
                    drivers: vec![CsiNodeDriver {
                        name: "hostpath.csi.k8s.io".to_string(),
                        node_id: String::new(),
                        ..Default::default()
                    }],
                }),
                ..Default::default()
            };
            assert!(!node.validate());
        }

        #[test]
        fn csi_node_rejects_negative_allocatable_count() {
            let node = CsiNode {
                object_meta: Some(ObjectMeta {
                    name: Some("node-a".to_string()),
                    ..Default::default()
                }),
                spec: Some(CsiNodeSpec {
                    drivers: vec![CsiNodeDriver {
                        name: "hostpath.csi.k8s.io".to_string(),
                        node_id: "node-a".to_string(),
                        allocatable: Some(VolumeNodeResources { count: Some(-1) }),
                        ..Default::default()
                    }],
                }),
                ..Default::default()
            };
            assert!(!node.validate());
        }

        #[test]
        fn csi_node_rejects_duplicate_driver_names() {
            let node = CsiNode {
                object_meta: Some(ObjectMeta {
                    name: Some("node-a".to_string()),
                    ..Default::default()
                }),
                spec: Some(CsiNodeSpec {
                    drivers: vec![
                        CsiNodeDriver {
                            name: "hostpath.csi.k8s.io".to_string(),
                            node_id: "node-a".to_string(),
                            ..Default::default()
                        },
                        CsiNodeDriver {
                            name: "hostpath.csi.k8s.io".to_string(),
                            node_id: "node-b".to_string(),
                            ..Default::default()
                        },
                    ],
                }),
                ..Default::default()
            };
            assert!(!node.validate());
        }

        #[test]
        fn deterministic_attachment_name_uses_nul_delimiter() {
            let a = deterministic_attachment_name("node-a", "ebs.csi.aws.com", "pv-1");
            let b = deterministic_attachment_name("node-a", "ebs.csi.aws.com", "pv-1");
            let c = deterministic_attachment_name("node-a|ebs", ".csi.aws.com", "pv-1");
            assert_eq!(a, b);
            assert_ne!(a, c);
            assert!(a.starts_with("csi-"));
            assert_eq!(a.len(), 36);
        }

        #[test]
        fn volume_attachment_requires_attacher_node_and_pv() {
            let va = VolumeAttachment {
                object_meta: Some(ObjectMeta {
                    name: Some("csi-0123456789abcdef0123456789abcdef".to_string()),
                    ..Default::default()
                }),
                spec: Some(VolumeAttachmentSpec {
                    attacher: "ebs.csi.aws.com".to_string(),
                    node_name: "node-a".to_string(),
                    source: Some(VolumeAttachmentSource {
                        persistent_volume_name: Some("pv-1".to_string()),
                    }),
                }),
                ..Default::default()
            };
            assert!(va.validate());

            let mut bad = va;
            bad.spec.as_mut().unwrap().source = Some(VolumeAttachmentSource {
                persistent_volume_name: Some("".to_string()),
            });
            assert!(!bad.validate());
        }
    }
}
