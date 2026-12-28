use crate::config::{ControllerManagerConfig, ProvisionerConfig};
use crate::error::ControllerError;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use std::collections::HashMap;
use tugboat_client::{Api, TugboatClient};
use tugboat_csi_operator::{CsiAccessMode, CsiAccessType};
use tugboat_resources::ObjectMetaResource;
use tugboat_resources::manifests::core::v1::{
    CsiPersistentVolumeSource, NodeSelector, NodeSelectorRequirement, NodeSelectorTerm,
    PersistentVolume, PersistentVolumeClaim, PersistentVolumeClaimReference, PersistentVolumeSpec,
    PersistentVolumeStatus, Secret, SecretReference, StorageClass, StorageClassSpec,
    VolumeNodeAffinity,
};
use tugboat_resources::manifests::meta::v1::ObjectMeta;

pub(crate) const MANAGED_LABEL: &str = "storage.tugboat.cloud/dynamic-provisioned";
pub(crate) const MANAGED_LABEL_VALUE: &str = "true";
pub(crate) const PROVISIONER_ANNOTATION: &str = "storage.tugboat.cloud/provisioner";
pub(crate) const CLAIM_NAMESPACE_ANNOTATION: &str = "storage.tugboat.cloud/claim-namespace";
pub(crate) const CLAIM_NAME_ANNOTATION: &str = "storage.tugboat.cloud/claim-name";
pub(crate) const PV_FINALIZER: &str = "storage.tugboat.cloud/csi-provisioner";

const DEFAULT_VOLUME_MODE: &str = "Block";
const READ_ONLY_MANY: &str = "ReadOnlyMany";
const READ_WRITE_ONCE: &str = "ReadWriteOnce";
const READ_WRITE_MANY: &str = "ReadWriteMany";
const READ_WRITE_ONCE_POD: &str = "ReadWriteOncePod";
const RECLAIM_POLICY_DELETE: &str = "Delete";
pub(crate) const K8S_CSI_PARAM_PREFIX: &str = "csi.storage.k8s.io/";

#[derive(Debug, Clone, Default)]
pub(crate) struct StorageClassCsiConfig {
    pub fs_type: Option<String>,
    pub mount_options: Vec<String>,
    pub allow_volume_expansion: bool,
    pub controller_create_secret_ref: Option<SecretReference>,
    pub controller_delete_secret_ref: Option<SecretReference>,
    pub controller_expand_secret_ref: Option<SecretReference>,
    pub controller_publish_secret_ref: Option<SecretReference>,
    pub node_expand_secret_ref: Option<SecretReference>,
    pub node_publish_secret_ref: Option<SecretReference>,
    pub node_stage_secret_ref: Option<SecretReference>,
}

/// Expand Kubernetes CSI secret templates (`${pvc.name}`, `${pvc.namespace}`, `${pv.name}`).
pub(crate) fn expand_csi_template(
    value: &str,
    pvc_namespace: &str,
    pvc_name: &str,
    pv_name: &str,
) -> String {
    value
        .replace("${pvc.namespace}", pvc_namespace)
        .replace("${pvc.name}", pvc_name)
        .replace("${pv.name}", pv_name)
}

/// Resolve a `csi.storage.k8s.io/{prefix}-secret-{name,namespace}` pair from parameters.
pub(crate) fn resolve_k8s_secret_ref(
    params: &HashMap<String, String>,
    prefix: &str,
    pvc_namespace: &str,
    pvc_name: &str,
    pv_name: &str,
) -> Option<SecretReference> {
    let name_key = format!("{K8S_CSI_PARAM_PREFIX}{prefix}-secret-name");
    let ns_key = format!("{K8S_CSI_PARAM_PREFIX}{prefix}-secret-namespace");
    let raw_name = params.get(&name_key).map(String::as_str)?.trim();
    if raw_name.is_empty() {
        return None;
    }
    let name = expand_csi_template(raw_name, pvc_namespace, pvc_name, pv_name);
    if name.contains("${") || name.is_empty() {
        return None;
    }
    let raw_ns = params.get(&ns_key).map(|s| s.trim())?;
    if raw_ns.is_empty() {
        return None;
    }
    let namespace = expand_csi_template(raw_ns, pvc_namespace, pvc_name, pv_name);
    if namespace.is_empty() || namespace.contains("${") {
        return None;
    }
    Some(SecretReference { name, namespace })
}

/// Strip `csi.storage.k8s.io/*` meta-parameters before forwarding parameters to CSI plugins.
pub(crate) fn strip_k8s_csi_parameters(
    params: &HashMap<String, String>,
) -> HashMap<String, String> {
    params
        .iter()
        .filter(|(k, _)| !k.starts_with(K8S_CSI_PARAM_PREFIX))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

pub(crate) fn pvc_identity(
    pvc: &PersistentVolumeClaim,
) -> Result<(String, String, Option<String>), ControllerError> {
    let namespace = pvc
        .namespace()
        .ok_or(ControllerError::MissingNamespace("PersistentVolumeClaim"))?
        .to_string();
    let name = pvc
        .name()
        .ok_or(ControllerError::MissingName("PersistentVolumeClaim"))?
        .to_string();
    let uid = pvc.object_meta().as_ref().and_then(|meta| meta.uid.clone());
    Ok((namespace, name, uid))
}

pub(crate) fn provisioner_config<'a>(
    config: &'a ControllerManagerConfig,
    provisioner: &str,
) -> Option<&'a ProvisionerConfig> {
    config.csi.provisioners.get(provisioner)
}

pub(crate) fn storage_class_provisioner(
    storage_class: &StorageClass,
) -> Result<(String, HashMap<String, String>), ControllerError> {
    let name = storage_class
        .name()
        .ok_or(ControllerError::MissingName("StorageClass"))?
        .to_string();
    let spec = storage_class
        .spec
        .as_ref()
        .ok_or_else(|| ControllerError::MissingStorageClassSpec { name: name.clone() })?;
    if spec.provisioner.is_empty() {
        return Err(ControllerError::MissingProvisioner { name });
    }
    Ok((spec.provisioner.clone(), spec.parameters.clone()))
}

#[cfg(test)]
pub(crate) fn storage_class_csi_config(
    storage_class: &StorageClass,
) -> Result<StorageClassCsiConfig, ControllerError> {
    storage_class_csi_config_for_context(storage_class, "", "", "")
}

pub(crate) fn storage_class_csi_config_for_context(
    storage_class: &StorageClass,
    pvc_namespace: &str,
    pvc_name: &str,
    pv_name: &str,
) -> Result<StorageClassCsiConfig, ControllerError> {
    let spec = storage_class_spec(storage_class)?;
    let resolve_param_secret = |prefix: &str| {
        if pvc_namespace.is_empty() && pvc_name.is_empty() && pv_name.is_empty() {
            let name_key = format!("{K8S_CSI_PARAM_PREFIX}{prefix}-secret-name");
            let ns_key = format!("{K8S_CSI_PARAM_PREFIX}{prefix}-secret-namespace");
            if spec
                .parameters
                .get(&name_key)
                .is_some_and(|v| v.contains("${"))
                || spec
                    .parameters
                    .get(&ns_key)
                    .is_some_and(|v| v.contains("${"))
            {
                return None;
            }
        }
        resolve_k8s_secret_ref(&spec.parameters, prefix, pvc_namespace, pvc_name, pv_name)
    };
    Ok(StorageClassCsiConfig {
        fs_type: spec
            .fs_type
            .clone()
            .filter(|value| !value.is_empty())
            .or_else(|| {
                spec.parameters
                    .get("csi.storage.k8s.io/fstype")
                    .filter(|v| !v.is_empty())
                    .cloned()
            }),
        mount_options: normalize_mount_options(&spec.mount_options),
        allow_volume_expansion: spec.allow_volume_expansion.unwrap_or(false),
        controller_create_secret_ref: spec
            .controller_create_secret_ref
            .clone()
            .or_else(|| resolve_param_secret("provisioner")),
        controller_delete_secret_ref: spec
            .controller_delete_secret_ref
            .clone()
            .or_else(|| resolve_param_secret("provisioner")),
        controller_expand_secret_ref: spec
            .controller_expand_secret_ref
            .clone()
            .or_else(|| resolve_param_secret("controller-expand")),
        controller_publish_secret_ref: spec
            .controller_publish_secret_ref
            .clone()
            .or_else(|| resolve_param_secret("controller-publish")),
        node_expand_secret_ref: spec
            .node_expand_secret_ref
            .clone()
            .or_else(|| resolve_param_secret("node-expand")),
        node_publish_secret_ref: spec
            .node_publish_secret_ref
            .clone()
            .or_else(|| resolve_param_secret("node-publish")),
        node_stage_secret_ref: spec
            .node_stage_secret_ref
            .clone()
            .or_else(|| resolve_param_secret("node-stage")),
    })
}

pub(crate) fn reclaim_policy_from_storage_class(
    storage_class: &StorageClass,
) -> Result<String, ControllerError> {
    let spec = storage_class_spec(storage_class)?;
    Ok(spec
        .reclaim_policy
        .clone()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| RECLAIM_POLICY_DELETE.to_string()))
}

pub(crate) fn claim_access_modes(
    namespace: &str,
    name: &str,
    access_modes: &[String],
) -> Result<Vec<CsiAccessMode>, ControllerError> {
    if access_modes.is_empty() {
        return Err(ControllerError::MissingAccessModes {
            namespace: namespace.to_string(),
            name: name.to_string(),
        });
    }

    let mut resolved = Vec::with_capacity(access_modes.len());
    for mode in access_modes {
        let mode = match mode.as_str() {
            READ_ONLY_MANY => CsiAccessMode::ReadOnlyMany,
            READ_WRITE_ONCE => CsiAccessMode::ReadWriteOnce,
            READ_WRITE_MANY => CsiAccessMode::ReadWriteMany,
            READ_WRITE_ONCE_POD => CsiAccessMode::ReadWriteOncePod,
            _ => {
                return Err(ControllerError::UnsupportedAccessMode {
                    namespace: namespace.to_string(),
                    name: name.to_string(),
                    mode: mode.clone(),
                });
            }
        };
        if !resolved.contains(&mode) {
            resolved.push(mode);
        }
    }

    Ok(resolved)
}

pub(crate) fn claim_access_type(
    namespace: &str,
    name: &str,
    volume_mode: Option<&str>,
) -> Result<CsiAccessType, ControllerError> {
    match volume_mode.unwrap_or(DEFAULT_VOLUME_MODE) {
        DEFAULT_VOLUME_MODE => Ok(CsiAccessType::Block),
        "Filesystem" => Ok(CsiAccessType::Filesystem),
        mode => Err(ControllerError::UnsupportedVolumeMode {
            namespace: namespace.to_string(),
            name: name.to_string(),
            mode: mode.to_string(),
        }),
    }
}

pub(crate) fn requested_capacity_bytes(
    namespace: &str,
    name: &str,
    claim: &tugboat_resources::manifests::core::v1::PersistentVolumeClaimSpec,
) -> Result<Option<i64>, ControllerError> {
    match claim.requested_capacity_bytes {
        Some(capacity_bytes) if capacity_bytes < 0 => {
            Err(ControllerError::InvalidRequestedCapacity {
                namespace: namespace.to_string(),
                name: name.to_string(),
                capacity_bytes,
            })
        }
        Some(0) | None => Ok(None),
        Some(capacity_bytes) => Ok(Some(capacity_bytes)),
    }
}

pub(crate) fn persistent_volume_capacity_bytes(
    pv: &PersistentVolume,
) -> Result<Option<i64>, ControllerError> {
    let name = pv
        .name()
        .ok_or(ControllerError::MissingName("PersistentVolume"))?
        .to_string();
    let spec = pv
        .spec
        .as_ref()
        .ok_or_else(|| ControllerError::MissingPersistentVolumeSpec { name: name.clone() })?;
    match spec.capacity_bytes {
        Some(capacity_bytes) if capacity_bytes < 0 => {
            Err(ControllerError::InvalidPersistentVolumeCapacity {
                name,
                capacity_bytes,
            })
        }
        Some(0) | None => Ok(None),
        Some(capacity_bytes) => Ok(Some(capacity_bytes)),
    }
}

pub(crate) fn dynamic_volume_name(namespace: &str, name: &str, uid: Option<&str>) -> String {
    let base = uid
        .map(|uid| format!("pvc-{uid}"))
        .unwrap_or_else(|| format!("pvc-{namespace}-{name}"));
    sanitize_resource_name(&base)
}

pub(crate) fn managed_pv_label_selector() -> String {
    format!("{MANAGED_LABEL}={MANAGED_LABEL_VALUE}")
}

pub(crate) fn is_managed_pv(pv: &PersistentVolume) -> bool {
    pv.object_meta()
        .as_ref()
        .and_then(|meta| meta.labels.get(MANAGED_LABEL))
        .is_some_and(|value| value == MANAGED_LABEL_VALUE)
}

pub(crate) fn should_delete_backing_volume(pv: &PersistentVolume) -> Result<bool, ControllerError> {
    let name = pv
        .name()
        .ok_or(ControllerError::MissingName("PersistentVolume"))?
        .to_string();
    let spec = pv
        .spec
        .as_ref()
        .ok_or_else(|| ControllerError::MissingPersistentVolumeSpec { name })?;
    Ok(spec
        .persistent_volume_reclaim_policy
        .as_deref()
        .unwrap_or(RECLAIM_POLICY_DELETE)
        == RECLAIM_POLICY_DELETE)
}

pub(crate) fn pv_provisioner(pv: &PersistentVolume) -> Result<String, ControllerError> {
    if let Some(provisioner) = pv
        .object_meta()
        .as_ref()
        .and_then(|meta| meta.annotations.get(PROVISIONER_ANNOTATION))
        .filter(|value| !value.is_empty())
    {
        return Ok(provisioner.clone());
    }

    let name = pv
        .name()
        .ok_or(ControllerError::MissingName("PersistentVolume"))?
        .to_string();
    let spec = pv
        .spec
        .as_ref()
        .ok_or_else(|| ControllerError::MissingPersistentVolumeSpec { name: name.clone() })?;
    let csi = spec
        .csi
        .as_ref()
        .ok_or_else(|| ControllerError::MissingPersistentVolumeCsi { name: name.clone() })?;
    if csi.driver.is_empty() {
        return Err(ControllerError::MissingProvisioner { name });
    }
    Ok(csi.driver.clone())
}

pub(crate) fn existing_pv_matches_claim(
    pv: &PersistentVolume,
    namespace: &str,
    claim: &str,
    storage_class_name: &str,
) -> Result<bool, ControllerError> {
    let name = pv
        .name()
        .ok_or(ControllerError::MissingName("PersistentVolume"))?
        .to_string();
    let spec = pv
        .spec
        .as_ref()
        .ok_or_else(|| ControllerError::MissingPersistentVolumeSpec { name: name.clone() })?;

    let Some(claim_ref) = spec.claim_ref.as_ref() else {
        return Ok(false);
    };

    Ok(is_managed_pv(pv)
        && claim_ref.namespace == namespace
        && claim_ref.name == claim
        && spec.storage_class_name.as_deref() == Some(storage_class_name))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_persistent_volume(
    pv_name: &str,
    claim_namespace: &str,
    claim_name: &str,
    storage_class_name: String,
    provisioner: String,
    reclaim_policy: String,
    access_modes: Vec<String>,
    volume_mode: Option<String>,
    capacity_bytes: Option<i64>,
    csi_config: StorageClassCsiConfig,
    volume_handle: String,
    volume_attributes: HashMap<String, String>,
    accessible_topology: Vec<HashMap<String, String>>,
) -> PersistentVolume {
    let normalized_capacity_bytes = normalize_capacity_bytes(capacity_bytes);
    let node_affinity = accessible_topology_to_node_affinity(accessible_topology);
    PersistentVolume {
        object_meta: Some(ObjectMeta {
            name: Some(pv_name.to_string()),
            labels: HashMap::from([(MANAGED_LABEL.to_string(), MANAGED_LABEL_VALUE.to_string())]),
            annotations: HashMap::from([
                (PROVISIONER_ANNOTATION.to_string(), provisioner.clone()),
                (
                    CLAIM_NAMESPACE_ANNOTATION.to_string(),
                    claim_namespace.to_string(),
                ),
                (CLAIM_NAME_ANNOTATION.to_string(), claim_name.to_string()),
            ]),
            finalizers: vec![PV_FINALIZER.to_string()],
            ..Default::default()
        }),
        spec: Some(PersistentVolumeSpec {
            access_modes,
            persistent_volume_reclaim_policy: Some(reclaim_policy),
            storage_class_name: Some(storage_class_name),
            volume_mode,
            capacity_bytes: normalized_capacity_bytes,
            node_affinity,
            csi: Some(CsiPersistentVolumeSource {
                driver: provisioner,
                controller_create_secret_ref: csi_config.controller_create_secret_ref,
                controller_delete_secret_ref: csi_config.controller_delete_secret_ref,
                controller_expand_secret_ref: csi_config.controller_expand_secret_ref,
                controller_publish_secret_ref: csi_config.controller_publish_secret_ref,
                node_expand_secret_ref: csi_config.node_expand_secret_ref,
                node_publish_secret_ref: csi_config.node_publish_secret_ref,
                node_stage_secret_ref: csi_config.node_stage_secret_ref,
                read_only: false,
                volume_handle,
                fs_type: csi_config.fs_type,
                volume_attributes,
                mount_options: csi_config.mount_options,
            }),
            claim_ref: Some(PersistentVolumeClaimReference {
                name: claim_name.to_string(),
                namespace: claim_namespace.to_string(),
            }),
        }),
        status: Some(PersistentVolumeStatus {
            conditions: Vec::new(),
            phase: Some("Bound".to_string()),
            capacity_bytes: normalized_capacity_bytes,
            node_expansion_required: Some(false),
            attached_node: None,
        }),
        ..Default::default()
    }
}

pub(crate) fn accessible_topology_to_node_affinity(
    accessible_topology: Vec<HashMap<String, String>>,
) -> Option<VolumeNodeAffinity> {
    let node_selector_terms = accessible_topology
        .into_iter()
        .filter(|segments| !segments.is_empty())
        .map(|segments| NodeSelectorTerm {
            match_expressions: segments
                .into_iter()
                .map(|(key, value)| NodeSelectorRequirement {
                    key,
                    operator: "In".to_string(),
                    values: vec![value],
                })
                .collect(),
            match_fields: Vec::new(),
        })
        .collect::<Vec<_>>();

    if node_selector_terms.is_empty() {
        return None;
    }

    Some(VolumeNodeAffinity {
        required: Some(NodeSelector {
            node_selector_terms,
        }),
    })
}

pub(crate) async fn load_secret_reference(
    client: &TugboatClient,
    reference: Option<&SecretReference>,
) -> Result<HashMap<String, String>, ControllerError> {
    let Some(reference) = reference else {
        return Ok(Default::default());
    };
    let api: Api<Secret> = Api::namespaced(client.clone(), &reference.namespace);
    let Some(secret) = api.get(&reference.name).await? else {
        return Err(ControllerError::Client(tugboat_client::Error::Api(
            tugboat_client::ApiStatus {
                status: "Failure".to_string(),
                message: format!(
                    "Secret '{}/{}' referenced by CSI configuration was not found",
                    reference.namespace, reference.name
                ),
                reason: "NotFound".to_string(),
                code: 404,
                details: None,
            },
        )));
    };

    let mut data = HashMap::new();
    for (key, value) in secret.data {
        let decoded =
            BASE64_STANDARD
                .decode(value)
                .map_err(|err| ControllerError::InvalidSecretData {
                    namespace: reference.namespace.clone(),
                    name: reference.name.clone(),
                    key: key.clone(),
                    reason: err.to_string(),
                })?;
        let decoded =
            String::from_utf8(decoded).map_err(|err| ControllerError::InvalidSecretData {
                namespace: reference.namespace.clone(),
                name: reference.name.clone(),
                key: key.clone(),
                reason: err.to_string(),
            })?;
        data.insert(key, decoded);
    }
    data.extend(secret.string_data);
    Ok(data)
}

fn storage_class_spec(storage_class: &StorageClass) -> Result<&StorageClassSpec, ControllerError> {
    let name = storage_class
        .name()
        .ok_or(ControllerError::MissingName("StorageClass"))?
        .to_string();
    storage_class
        .spec
        .as_ref()
        .ok_or(ControllerError::MissingStorageClassSpec { name })
}

fn normalize_capacity_bytes(capacity_bytes: Option<i64>) -> Option<i64> {
    capacity_bytes.filter(|value| *value > 0)
}

fn normalize_mount_options(values: &[String]) -> Vec<String> {
    values
        .iter()
        .filter(|value| !value.is_empty())
        .cloned()
        .collect()
}

fn sanitize_resource_name(input: &str) -> String {
    let mut sanitized = String::with_capacity(input.len());
    let mut previous_was_dash = false;

    for ch in input.chars() {
        let lowered = ch.to_ascii_lowercase();
        if lowered.is_ascii_lowercase() || lowered.is_ascii_digit() {
            sanitized.push(lowered);
            previous_was_dash = false;
        } else if !previous_was_dash && !sanitized.is_empty() {
            sanitized.push('-');
            previous_was_dash = true;
        }
    }

    while sanitized.ends_with('-') {
        sanitized.pop();
    }

    if sanitized.is_empty() {
        sanitized.push_str("pvc-volume");
    }

    if sanitized.len() > 253 {
        sanitized.truncate(253);
        while sanitized.ends_with('-') {
            sanitized.pop();
        }
    }

    if sanitized.is_empty() {
        "pvc-volume".to_string()
    } else {
        sanitized
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MANAGED_LABEL, MANAGED_LABEL_VALUE, StorageClassCsiConfig, build_persistent_volume,
        claim_access_modes, claim_access_type, dynamic_volume_name, is_managed_pv,
        should_delete_backing_volume,
    };
    use std::collections::HashMap;
    use tugboat_csi_operator::{CsiAccessMode, CsiAccessType};

    #[test]
    fn dynamic_volume_name_prefers_uid() {
        assert_eq!(
            dynamic_volume_name("default", "claim-a", Some("1234-uid")),
            "pvc-1234-uid"
        );
    }

    #[test]
    fn dynamic_volume_name_sanitizes_namespace_and_name() {
        assert_eq!(
            dynamic_volume_name("default", "Claim_Name", None),
            "pvc-default-claim-name"
        );
    }

    #[test]
    fn claim_access_modes_map_supported_values() {
        let modes = claim_access_modes(
            "default",
            "claim-a",
            &["ReadWriteOnce".to_string(), "ReadOnlyMany".to_string()],
        )
        .unwrap();

        assert_eq!(
            modes,
            vec![CsiAccessMode::ReadWriteOnce, CsiAccessMode::ReadOnlyMany]
        );
    }

    #[test]
    fn claim_access_type_defaults_to_block() {
        assert_eq!(
            claim_access_type("default", "claim-a", None).unwrap(),
            CsiAccessType::Block
        );
    }

    #[test]
    fn managed_persistent_volume_is_labeled_and_deletes_by_default() {
        let pv = build_persistent_volume(
            "pv-1",
            "default",
            "claim-a",
            "fast".to_string(),
            "example.csi.driver".to_string(),
            "Delete".to_string(),
            vec!["ReadWriteOnce".to_string()],
            Some("Block".to_string()),
            Some(1024),
            StorageClassCsiConfig::default(),
            "volume-1".to_string(),
            HashMap::new(),
            Vec::new(),
        );

        assert!(is_managed_pv(&pv));
        assert_eq!(
            pv.object_meta
                .as_ref()
                .unwrap()
                .labels
                .get(MANAGED_LABEL)
                .map(String::as_str),
            Some(MANAGED_LABEL_VALUE)
        );
        assert!(should_delete_backing_volume(&pv).unwrap());
    }

    #[test]
    fn retain_policy_skips_backing_volume_deletion() {
        let pv = build_persistent_volume(
            "pv-1",
            "default",
            "claim-a",
            "fast".to_string(),
            "example.csi.driver".to_string(),
            "Retain".to_string(),
            vec!["ReadWriteOnce".to_string()],
            Some("Block".to_string()),
            Some(1024),
            StorageClassCsiConfig::default(),
            "volume-1".to_string(),
            HashMap::new(),
            Vec::new(),
        );

        assert!(!should_delete_backing_volume(&pv).unwrap());
    }

    #[test]
    fn storage_class_config_carries_mount_options_and_create_secret() {
        let storage_class = tugboat_resources::manifests::core::v1::StorageClass {
            object_meta: Some(tugboat_resources::manifests::meta::v1::ObjectMeta {
                name: Some("fast".to_string()),
                ..Default::default()
            }),
            spec: Some(tugboat_resources::manifests::core::v1::StorageClassSpec {
                provisioner: "example.csi.driver".to_string(),
                mount_options: vec![
                    "noatime".to_string(),
                    String::new(),
                    "nodiratime".to_string(),
                ],
                controller_create_secret_ref: Some(
                    tugboat_resources::manifests::core::v1::SecretReference {
                        name: "provisioner".to_string(),
                        namespace: "kube-system".to_string(),
                    },
                ),
                ..Default::default()
            }),
            ..Default::default()
        };

        let config =
            super::storage_class_csi_config(&storage_class).expect("config should resolve");
        assert_eq!(config.mount_options, vec!["noatime", "nodiratime"]);
        assert_eq!(
            config
                .controller_create_secret_ref
                .as_ref()
                .map(|r| (&r.namespace, &r.name)),
            Some((&"kube-system".to_string(), &"provisioner".to_string()))
        );
    }

    #[test]
    fn built_pv_carries_mount_options_and_create_secret() {
        let pv = build_persistent_volume(
            "pv-2",
            "default",
            "claim-b",
            "fast".to_string(),
            "example.csi.driver".to_string(),
            "Delete".to_string(),
            vec!["ReadWriteOnce".to_string()],
            Some("Filesystem".to_string()),
            Some(2048),
            StorageClassCsiConfig {
                mount_options: vec!["noatime".to_string(), "nodiratime".to_string()],
                controller_create_secret_ref: Some(
                    tugboat_resources::manifests::core::v1::SecretReference {
                        name: "provisioner".to_string(),
                        namespace: "kube-system".to_string(),
                    },
                ),
                ..Default::default()
            },
            "volume-2".to_string(),
            HashMap::new(),
            Vec::new(),
        );

        let csi = pv
            .spec
            .as_ref()
            .and_then(|spec| spec.csi.as_ref())
            .expect("csi source should exist");
        assert_eq!(csi.mount_options, vec!["noatime", "nodiratime"]);
        assert_eq!(
            csi.controller_create_secret_ref
                .as_ref()
                .map(|r| (&r.namespace, &r.name)),
            Some((&"kube-system".to_string(), &"provisioner".to_string()))
        );
    }

    #[test]
    fn expands_csi_secret_templates_and_strips_k8s_meta_parameters() {
        assert_eq!(
            super::expand_csi_template(
                "${pvc.namespace}-${pvc.name}-${pv.name}",
                "ns-a",
                "claim-1",
                "pv-1"
            ),
            "ns-a-claim-1-pv-1"
        );
        let stripped = super::strip_k8s_csi_parameters(&HashMap::from([
            ("csi.storage.k8s.io/fstype".to_string(), "ext4".to_string()),
            ("type".to_string(), "gp3".to_string()),
        ]));
        assert_eq!(stripped.len(), 1);
        assert_eq!(stripped.get("type").map(String::as_str), Some("gp3"));
    }

    #[test]
    fn built_pv_maps_accessible_topology_to_node_affinity() {
        let pv = build_persistent_volume(
            "pv-3",
            "default",
            "claim-c",
            "fast".to_string(),
            "example.csi.driver".to_string(),
            "Delete".to_string(),
            vec!["ReadWriteOnce".to_string()],
            Some("Block".to_string()),
            Some(1024),
            StorageClassCsiConfig::default(),
            "volume-3".to_string(),
            HashMap::new(),
            vec![
                HashMap::from([
                    (
                        "topology.tugboat.cloud/region".to_string(),
                        "us-east".to_string(),
                    ),
                    (
                        "topology.tugboat.cloud/zone".to_string(),
                        "us-east-a".to_string(),
                    ),
                ]),
                HashMap::from([(
                    "topology.tugboat.cloud/zone".to_string(),
                    "us-east-b".to_string(),
                )]),
            ],
        );

        let terms = &pv
            .spec
            .as_ref()
            .and_then(|spec| spec.node_affinity.as_ref())
            .and_then(|affinity| affinity.required.as_ref())
            .expect("node affinity should exist")
            .node_selector_terms;

        assert_eq!(terms.len(), 2);
        assert!(terms[0].match_expressions.iter().any(|requirement| {
            requirement.key == "topology.tugboat.cloud/region"
                && requirement.operator == "In"
                && requirement.values == vec!["us-east".to_string()]
        }));
        assert!(terms[1].match_expressions.iter().any(|requirement| {
            requirement.key == "topology.tugboat.cloud/zone"
                && requirement.operator == "In"
                && requirement.values == vec!["us-east-b".to_string()]
        }));
    }
}

/// Returns true for transient CSI driver errors that are worth retrying.
/// The caller is responsible for limiting the number of retries.
pub(crate) fn is_retryable_csi_cleanup_error(error: &tugboat_csi_operator::Error) -> bool {
    match error {
        tugboat_csi_operator::Error::RpcTimeout
        | tugboat_csi_operator::Error::SocketConnectionTimeout
        | tugboat_csi_operator::Error::GrpcTransport(_) => true,
        tugboat_csi_operator::Error::Grpc(status) => matches!(
            status.code(),
            tonic::Code::Cancelled
                | tonic::Code::Unavailable
                | tonic::Code::DeadlineExceeded
                | tonic::Code::Aborted
                | tonic::Code::ResourceExhausted
                | tonic::Code::Unknown
                | tonic::Code::Internal
        ),
        _ => false,
    }
}

#[cfg(test)]
mod retryable_error_tests {
    use super::is_retryable_csi_cleanup_error;
    use tonic::{Code, Status};

    #[test]
    fn classifies_retryable_csi_cleanup_errors() {
        assert!(is_retryable_csi_cleanup_error(
            &tugboat_csi_operator::Error::RpcTimeout
        ));
        assert!(is_retryable_csi_cleanup_error(
            &tugboat_csi_operator::Error::Grpc(Status::new(Code::Cancelled, "transient"))
        ));
        assert!(is_retryable_csi_cleanup_error(
            &tugboat_csi_operator::Error::Grpc(Status::new(Code::Unavailable, "transient"))
        ));
        assert!(!is_retryable_csi_cleanup_error(
            &tugboat_csi_operator::Error::VolumeNotFound
        ));
        assert!(!is_retryable_csi_cleanup_error(
            &tugboat_csi_operator::Error::Grpc(Status::new(Code::PermissionDenied, "fatal"))
        ));
        assert!(!is_retryable_csi_cleanup_error(
            &tugboat_csi_operator::Error::Grpc(Status::new(Code::InvalidArgument, "fatal"))
        ));
        assert!(!is_retryable_csi_cleanup_error(
            &tugboat_csi_operator::Error::InvalidVolumeName("bad".to_string())
        ));
    }
}
