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

use crate::base::TugboatController;
use crate::config::ControllerManagerConfig;
use crate::error::ControllerError;
use crate::provisioning::{
    claim_access_modes, claim_access_type, load_secret_reference, provisioner_config,
};
use dashmap::DashMap;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{info, warn};
use tugboat_client::{Api, TugboatClient};
use tugboat_csi_operator::{CsiAccessMode, CsiAccessType, TugboatCsiOperator};
use tugboat_resources::ObjectMetaResource;
use tugboat_resources::manifests::core::v1::{PersistentVolume, PersistentVolumeClaim, Ship};
use tugboat_resources::manifests::meta::v1::{ObjectMeta, Time};
use tugboat_resources::manifests::storage::v1::{
    CsiDriver, CsiNode, VolumeAttachment, VolumeAttachmentSource, VolumeAttachmentSpec,
    VolumeAttachmentStatus, VolumeError, deterministic_attachment_name,
};

pub(crate) const CSI_ATTACHER_FINALIZER: &str = "storage.tugboat.cloud/csi-attacher";
const FAST_RECONCILE_CAP: std::time::Duration = std::time::Duration::from_secs(2);

pub(crate) fn driver_requires_attach(driver: Option<&CsiDriver>) -> bool {
    driver
        .and_then(|d| d.spec.as_ref())
        .and_then(|s| s.attach_required)
        .unwrap_or(true)
}

/// Reconciles `Ship` -> desired `VolumeAttachment` objects.
pub(crate) struct AttachDetachController {
    client: TugboatClient,
    config: ControllerManagerConfig,
}

impl AttachDetachController {
    pub(crate) fn new(client: TugboatClient, config: ControllerManagerConfig) -> Self {
        Self { client, config }
    }

    async fn reconcile_once(&self) -> Result<(), ControllerError> {
        let ship_api: Api<Ship> = Api::all(self.client.clone());
        let pvc_api: Api<PersistentVolumeClaim> = Api::all(self.client.clone());
        let pv_api: Api<PersistentVolume> = Api::all(self.client.clone());
        let driver_api: Api<CsiDriver> = Api::all(self.client.clone());
        let va_api: Api<VolumeAttachment> = Api::all(self.client.clone());

        let ships = ship_api.list().await?;
        let pvcs = pvc_api.list().await?;
        let pvs = pv_api.list().await?;
        let drivers = driver_api.list().await?;
        let existing_vas = va_api.list().await?;

        let pvc_by_ns_name: HashMap<(String, String), &PersistentVolumeClaim> = pvcs
            .iter()
            .filter_map(|pvc| {
                let ns = pvc.namespace().unwrap_or("default").to_string();
                pvc.name().map(|n| ((ns, n.to_string()), pvc))
            })
            .collect();
        let pv_by_name: HashMap<String, &PersistentVolume> = pvs
            .iter()
            .filter_map(|pv| pv.name().map(|n| (n.to_string(), pv)))
            .collect();
        let driver_by_name: HashMap<String, &CsiDriver> = drivers
            .iter()
            .filter_map(|d| d.name().map(|n| (n.to_string(), d)))
            .collect();

        // Collect all desired (pv_name, node_name, driver) tuples from scheduled/migrating Ships.
        let mut desired: HashMap<String, (String, String, String)> = HashMap::new();
        for ship in &ships {
            let Some(spec) = ship.spec.as_ref() else {
                continue;
            };
            let mut target_nodes: Vec<&str> = Vec::new();
            if let Some(node_name) = spec.node_name.as_deref().filter(|s| !s.is_empty()) {
                target_nodes.push(node_name);
            }
            if let Some(target_node) = spec.target_node_name.as_deref().filter(|s| !s.is_empty())
                && !target_nodes.contains(&target_node)
            {
                target_nodes.push(target_node);
            }
            if target_nodes.is_empty() {
                continue;
            }
            let namespace = ship.namespace().unwrap_or("default").to_string();

            let mut claim_names: HashSet<String> = HashSet::new();
            for r in &spec.volume_claim_ref {
                if !r.name.is_empty() {
                    claim_names.insert(r.name.clone());
                }
            }
            for v in &spec.volumes {
                if let Some(pvc_src) = v.persistent_volume_claim.as_ref()
                    && !pvc_src.claim_name.is_empty()
                {
                    claim_names.insert(pvc_src.claim_name.clone());
                }
            }

            for claim_name in claim_names {
                let Some(pvc) = pvc_by_ns_name.get(&(namespace.clone(), claim_name)) else {
                    continue;
                };
                let Some(pv_name) = pvc.spec.as_ref().and_then(|s| s.volume_name.as_deref()) else {
                    continue;
                };
                let Some(pv) = pv_by_name.get(pv_name) else {
                    continue;
                };
                // Never create new attachments for deleting PVs.
                if pv
                    .object_meta()
                    .as_ref()
                    .and_then(|m| m.deletion_timestamp.as_ref())
                    .is_some()
                {
                    continue;
                }
                let Some(driver_name) = pv
                    .spec
                    .as_ref()
                    .and_then(|s| s.csi.as_ref())
                    .map(|c| c.driver.as_str())
                    .filter(|d| !d.is_empty())
                else {
                    continue;
                };
                if !driver_requires_attach(driver_by_name.get(driver_name).copied()) {
                    continue;
                }
                for node_name in &target_nodes {
                    let va_name = deterministic_attachment_name(node_name, driver_name, pv_name);
                    desired.insert(
                        va_name,
                        (
                            pv_name.to_string(),
                            (*node_name).to_string(),
                            driver_name.to_string(),
                        ),
                    );
                }
            }
        }

        let existing_names: HashSet<String> = existing_vas
            .iter()
            .filter_map(|va| va.name().map(ToString::to_string))
            .collect();

        for (va_name, (pv_name, node_name, attacher)) in &desired {
            if existing_names.contains(va_name) {
                continue;
            }
            let va = VolumeAttachment {
                type_meta: None,
                object_meta: Some(ObjectMeta {
                    name: Some(va_name.clone()),
                    ..Default::default()
                }),
                spec: Some(VolumeAttachmentSpec {
                    attacher: attacher.clone(),
                    node_name: node_name.clone(),
                    source: Some(VolumeAttachmentSource {
                        persistent_volume_name: Some(pv_name.clone()),
                    }),
                }),
                status: Some(VolumeAttachmentStatus {
                    attached: false,
                    ..Default::default()
                }),
            };
            if let Err(err) = va_api.create(va).await {
                warn!("Failed to create VolumeAttachment '{va_name}': {err}");
            } else {
                info!(
                    "Created VolumeAttachment '{va_name}' for pv='{pv_name}' node='{node_name}' driver='{attacher}'"
                );
            }
        }

        for va in &existing_vas {
            let Some(name) = va.name() else {
                continue;
            };
            if va
                .object_meta()
                .as_ref()
                .and_then(|m| m.deletion_timestamp.as_ref())
                .is_some()
            {
                continue;
            }
            if !desired.contains_key(name) {
                // Avoid premature ControllerUnpublishVolume while the node still reports the PV mounted.
                if let Some(va_spec) = va.spec.as_ref()
                    && let Some(pv_name) = va_spec
                        .source
                        .as_ref()
                        .and_then(|s| s.persistent_volume_name.as_deref())
                    && let Some(pv) = pv_by_name.get(pv_name)
                    && pv.status.as_ref().and_then(|s| s.attached_node.as_deref())
                        == Some(va_spec.node_name.as_str())
                {
                    let still_on_ship = ships.iter().any(|ship| {
                        let on_node = ship.spec.as_ref().is_some_and(|s| {
                            s.node_name.as_deref() == Some(va_spec.node_name.as_str())
                        });
                        if !on_node {
                            return false;
                        }
                        let ns = ship.namespace().unwrap_or("default");
                        ship.spec.as_ref().is_some_and(|s| {
                            let ref_matches = s.volume_claim_ref.iter().any(|r| {
                                !r.name.is_empty()
                                    && pvc_by_ns_name
                                        .get(&(ns.to_string(), r.name.clone()))
                                        .and_then(|pvc| pvc.spec.as_ref())
                                        .and_then(|ps| ps.volume_name.as_deref())
                                        == Some(pv_name)
                            });
                            let vol_matches = s.volumes.iter().any(|v| {
                                v.persistent_volume_claim
                                    .as_ref()
                                    .and_then(|src| {
                                        pvc_by_ns_name
                                            .get(&(ns.to_string(), src.claim_name.clone()))
                                    })
                                    .and_then(|pvc| pvc.spec.as_ref())
                                    .and_then(|ps| ps.volume_name.as_deref())
                                    == Some(pv_name)
                            });
                            ref_matches || vol_matches
                        })
                    });
                    if still_on_ship {
                        continue;
                    }
                }
                if let Err(err) = va_api.delete(name).await {
                    warn!("Failed to delete unused VolumeAttachment '{name}': {err}");
                } else {
                    info!("Deleted unused VolumeAttachment '{name}'");
                }
            }
        }

        Ok(())
    }
}

#[async_trait::async_trait]
impl TugboatController for AttachDetachController {
    fn name(&self) -> &str {
        "attach-detach"
    }

    async fn setup(&mut self) {}

    async fn run(&self) {
        let interval = self.config.csi.requeue_interval().min(FAST_RECONCILE_CAP);
        loop {
            if let Err(err) = self.reconcile_once().await {
                warn!("AttachDetachController reconcile failed: {err}");
            }
            tokio::time::sleep(interval).await;
        }
    }
}

/// Reconciles `VolumeAttachment` objects by calling `ControllerPublishVolume` /
/// `ControllerUnpublishVolume` against the configured CSI controller endpoint.
pub(crate) struct VolumeAttachmentController {
    client: TugboatClient,
    csi_operator: TugboatCsiOperator,
    config: ControllerManagerConfig,
    pv_locks: Arc<DashMap<String, Arc<Mutex<()>>>>,
}

impl VolumeAttachmentController {
    pub(crate) fn new(
        client: TugboatClient,
        csi_operator: TugboatCsiOperator,
        config: ControllerManagerConfig,
    ) -> Self {
        Self {
            client,
            csi_operator,
            config,
            pv_locks: Arc::new(DashMap::new()),
        }
    }

    fn pv_lock(&self, pv_name: &str) -> Arc<Mutex<()>> {
        self.pv_locks
            .entry(pv_name.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    async fn reconcile_once(&self) -> Result<(), ControllerError> {
        let va_api: Api<VolumeAttachment> = Api::all(self.client.clone());
        let list = va_api.list().await?;
        for va in list {
            if let Err(err) = self.reconcile_one(va).await {
                warn!("VolumeAttachment reconcile error: {err}");
            }
        }
        Ok(())
    }

    async fn reconcile_one(&self, va: VolumeAttachment) -> Result<(), ControllerError> {
        let Some(name) = va.name().map(ToString::to_string) else {
            return Ok(());
        };
        let Some(spec) = va.spec.as_ref().cloned() else {
            return Ok(());
        };
        let Some(pv_name) = spec
            .source
            .as_ref()
            .and_then(|s| s.persistent_volume_name.as_deref())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
        else {
            return Ok(());
        };

        let lock = self.pv_lock(&pv_name);
        let _guard = lock.lock().await;

        let is_deleting = va
            .object_meta()
            .as_ref()
            .and_then(|m| m.deletion_timestamp.as_ref())
            .is_some();

        let va_api: Api<VolumeAttachment> = Api::all(self.client.clone());
        let res = if is_deleting {
            self.reconcile_detach(&va_api, &name, va, &spec, &pv_name)
                .await
        } else {
            self.reconcile_attach(&va_api, &name, va, &spec, &pv_name)
                .await
        };
        drop(_guard);
        if is_deleting && res.is_ok() {
            self.pv_locks
                .remove_if(&pv_name, |_, v| Arc::strong_count(v) == 2);
        }
        res
    }

    async fn reconcile_attach(
        &self,
        va_api: &Api<VolumeAttachment>,
        name: &str,
        mut va: VolumeAttachment,
        spec: &VolumeAttachmentSpec,
        pv_name: &str,
    ) -> Result<(), ControllerError> {
        if va.status.as_ref().is_some_and(|s| s.attached) {
            return Ok(());
        }

        // Ensure finalizer is present before calling ControllerPublishVolume.
        if !va.has_finalizer(CSI_ATTACHER_FINALIZER) {
            va.add_finalizer(CSI_ATTACHER_FINALIZER);
            va = va_api.replace(name, va).await?;
        }

        let driver_api: Api<CsiDriver> = Api::all(self.client.clone());
        let driver = driver_api.get(&spec.attacher).await?;
        if !driver_requires_attach(driver.as_ref()) {
            let status = VolumeAttachmentStatus {
                attached: true,
                driver_node_id: va.status.as_ref().and_then(|s| s.driver_node_id.clone()),
                attachment_metadata: HashMap::new(),
                attach_error: None,
                detach_error: None,
            };
            va_api
                .patch_status(name, serde_json::json!({ "status": status }))
                .await?;
            return Ok(());
        }

        let Some(prov_cfg) = provisioner_config(&self.config, &spec.attacher) else {
            self.record_attach_error(
                va_api,
                name,
                None,
                format!(
                    "No CSI controller endpoint configured for '{}'",
                    spec.attacher
                ),
            )
            .await?;
            return Ok(());
        };
        let endpoint = match prov_cfg.effective_endpoint() {
            Ok(ep) => ep,
            Err(err) => {
                self.record_attach_error(va_api, name, Some("InvalidEndpoint"), err.to_string())
                    .await?;
                return Ok(());
            }
        };

        let pv_api: Api<PersistentVolume> = Api::all(self.client.clone());
        let Some(pv) = pv_api.get(pv_name).await? else {
            self.record_attach_error(
                va_api,
                name,
                Some("NotFound"),
                format!("PersistentVolume '{pv_name}' not found"),
            )
            .await?;
            return Ok(());
        };
        if pv
            .object_meta()
            .as_ref()
            .and_then(|m| m.deletion_timestamp.as_ref())
            .is_some()
        {
            self.record_attach_error(
                va_api,
                name,
                Some("VolumeDeleting"),
                format!("PersistentVolume '{pv_name}' is being deleted"),
            )
            .await?;
            return Ok(());
        }
        let Some(csi) = pv.spec.as_ref().and_then(|s| s.csi.as_ref()) else {
            return Ok(());
        };

        // Guard against multi-attach for non-RWX/ROX volumes under per-PV mutex.
        let pv_access_modes = pv
            .spec
            .as_ref()
            .map(|s| s.access_modes.as_slice())
            .unwrap_or(&[]);
        let supports_multi_node = pv_access_modes
            .iter()
            .any(|m| m == "ReadWriteMany" || m == "ReadOnlyMany");
        if !supports_multi_node {
            let all_vas = va_api.list().await?;
            let conflict = all_vas.iter().find(|other| {
                if other.name() == Some(name) {
                    return false;
                }
                // Treat another node's VA as a conflict only if it is terminating,
                // already attached, or has persisted driverNodeId (publish may have started).
                let may_be_attached = other.deletion_timestamp().is_some()
                    || other.status.as_ref().is_some_and(|st| {
                        st.attached
                            || st
                                .driver_node_id
                                .as_deref()
                                .is_some_and(|id| !id.trim().is_empty())
                    });
                may_be_attached
                    && other.spec.as_ref().is_some_and(|s| {
                        s.node_name != spec.node_name
                            && s.source
                                .as_ref()
                                .and_then(|src| src.persistent_volume_name.as_deref())
                                == Some(pv_name)
                    })
            });
            if let Some(other) = conflict {
                let other_node = other
                    .spec
                    .as_ref()
                    .map(|s| s.node_name.as_str())
                    .unwrap_or("<unknown>");
                self.record_attach_error(
                    va_api,
                    name,
                    Some("MultiAttachError"),
                    format!(
                        "Multi-Attach error for volume '{pv_name}': already attached to node '{other_node}'"
                    ),
                )
                .await?;
                return Ok(());
            }
        }

        // Resolve driver node ID from CsiNode and persist it BEFORE ControllerPublishVolume.
        let csi_node_api: Api<CsiNode> = Api::all(self.client.clone());
        let csi_node = csi_node_api.get(&spec.node_name).await?;
        let Some(driver_node_id) = csi_node
            .as_ref()
            .and_then(|n| n.spec.as_ref())
            .and_then(|s| s.drivers.iter().find(|d| d.name == spec.attacher))
            .map(|d| d.node_id.trim().to_string())
            .filter(|id| !id.is_empty())
        else {
            self.record_attach_error(
                va_api,
                name,
                Some("CsiNodeNotReady"),
                format!(
                    "CsiNode '{}' has not registered non-empty nodeId for driver '{}'",
                    spec.node_name, spec.attacher
                ),
            )
            .await?;
            return Ok(());
        };

        va_api
            .patch_status(
                name,
                serde_json::json!({
                    "status": {
                        "driverNodeId": driver_node_id,
                    }
                }),
            )
            .await?;

        let access_modes = claim_access_modes(
            "",
            pv_name,
            pv.spec
                .as_ref()
                .map(|s| s.access_modes.as_slice())
                .unwrap_or(&[]),
        )
        .unwrap_or_else(|_| vec![CsiAccessMode::ReadWriteOnce]);
        // Pick access mode with the same priority as tugboat-agent
        // (ReadWriteMany > ReadWriteOncePod > ReadWriteOnce > ReadOnlyMany).
        let access_mode = [
            CsiAccessMode::ReadWriteMany,
            CsiAccessMode::ReadWriteOncePod,
            CsiAccessMode::ReadWriteOnce,
            CsiAccessMode::ReadOnlyMany,
        ]
        .into_iter()
        .find(|candidate| access_modes.contains(candidate))
        .unwrap_or(CsiAccessMode::ReadWriteOnce);
        let effective_read_only = csi.read_only || access_mode == CsiAccessMode::ReadOnlyMany;
        let access_type = claim_access_type(
            "",
            pv_name,
            pv.spec.as_ref().and_then(|s| s.volume_mode.as_deref()),
        )
        .unwrap_or(CsiAccessType::Block);
        let secrets =
            load_secret_reference(&self.client, csi.controller_publish_secret_ref.as_ref()).await?;

        match self
            .csi_operator
            .controller_publish_checked(
                &endpoint,
                csi.volume_handle.clone(),
                driver_node_id.clone(),
                effective_read_only,
                access_mode,
                access_type,
                csi.fs_type.clone(),
                csi.mount_options.clone(),
                secrets,
                csi.volume_attributes.clone(),
            )
            .await
        {
            Ok(metadata) => {
                va_api
                    .patch_status(
                        name,
                        serde_json::json!({
                            "status": {
                                "attached": true,
                                "driverNodeId": driver_node_id,
                                "attachmentMetadata": metadata,
                                "attachError": serde_json::Value::Null,
                            }
                        }),
                    )
                    .await?;
            }
            Err(err) => {
                let code = err.grpc_code().map(|c| format!("{c:?}"));
                self.record_attach_error(va_api, name, code.as_deref(), err.to_string())
                    .await?;
            }
        }
        Ok(())
    }

    async fn reconcile_detach(
        &self,
        va_api: &Api<VolumeAttachment>,
        name: &str,
        mut va: VolumeAttachment,
        spec: &VolumeAttachmentSpec,
        pv_name: &str,
    ) -> Result<(), ControllerError> {
        let driver_api: Api<CsiDriver> = Api::all(self.client.clone());
        let driver = driver_api.get(&spec.attacher).await?;
        let needs_unpublish = driver_requires_attach(driver.as_ref())
            && va
                .status
                .as_ref()
                .is_some_and(|s| s.attached || s.driver_node_id.is_some());

        if needs_unpublish {
            let Some(prov_cfg) = provisioner_config(&self.config, &spec.attacher) else {
                let msg = format!(
                    "No CSI controller endpoint configured for '{}' during detach",
                    spec.attacher
                );
                self.record_detach_error(va_api, name, Some("MissingConfig"), msg.clone())
                    .await?;
                return Err(ControllerError::Csi(
                    tugboat_csi_operator::Error::InvalidSocketPath(msg),
                ));
            };
            let endpoint = match prov_cfg.effective_endpoint() {
                Ok(ep) => ep,
                Err(err) => {
                    self.record_detach_error(
                        va_api,
                        name,
                        Some("InvalidEndpoint"),
                        err.to_string(),
                    )
                    .await?;
                    return Err(err.into());
                }
            };
            let pv_api: Api<PersistentVolume> = Api::all(self.client.clone());
            if let Some(pv) = pv_api.get(pv_name).await?
                && let Some(csi) = pv.spec.as_ref().and_then(|s| s.csi.as_ref())
            {
                let driver_node_id = va
                    .status
                    .as_ref()
                    .and_then(|s| s.driver_node_id.clone())
                    .unwrap_or_else(|| spec.node_name.clone());
                let secrets = match load_secret_reference(
                    &self.client,
                    csi.controller_publish_secret_ref.as_ref(),
                )
                .await
                {
                    Ok(secrets) => secrets,
                    Err(ControllerError::Client(tugboat_client::Error::Api(status)))
                        if status.code == 404 =>
                    {
                        warn!(
                            "Controller publish secret for PV '{pv_name}' not found (404) during detach; proceeding with empty secrets"
                        );
                        HashMap::new()
                    }
                    Err(err) => {
                        self.record_detach_error(
                            va_api,
                            name,
                            Some("SecretLoadFailed"),
                            err.to_string(),
                        )
                        .await?;
                        return Err(err);
                    }
                };
                match self
                    .csi_operator
                    .controller_unpublish_endpoint(
                        &endpoint,
                        csi.volume_handle.clone(),
                        driver_node_id,
                        secrets,
                    )
                    .await
                {
                    Ok(()) | Err(tugboat_csi_operator::Error::VolumeNotFound) => {}
                    Err(err) => {
                        let code = err.grpc_code().map(|c| format!("{c:?}"));
                        self.record_detach_error(va_api, name, code.as_deref(), err.to_string())
                            .await?;
                        return Err(err.into());
                    }
                }
            }
        }

        if va.has_finalizer(CSI_ATTACHER_FINALIZER) {
            va.remove_finalizer(CSI_ATTACHER_FINALIZER);
            let updated = va_api.replace(name, va).await?;
            if updated.deletion_timestamp().is_some() && !updated.has_finalizers() {
                match va_api.delete(name).await {
                    Ok(_) => {}
                    Err(err) => {
                        warn!(
                            "Failed to delete VolumeAttachment '{name}' after finalizer removal: {err}"
                        );
                    }
                }
            }
        }
        Ok(())
    }

    async fn record_detach_error(
        &self,
        va_api: &Api<VolumeAttachment>,
        name: &str,
        code: Option<&str>,
        message: String,
    ) -> Result<(), ControllerError> {
        va_api
            .patch_status(
                name,
                serde_json::json!({
                    "status": {
                        "detachError": VolumeError {
                            time: Some(Time::now()),
                            code: code.map(ToString::to_string),
                            message,
                        }
                    }
                }),
            )
            .await?;
        Ok(())
    }

    async fn record_attach_error(
        &self,
        va_api: &Api<VolumeAttachment>,
        name: &str,
        code: Option<&str>,
        message: String,
    ) -> Result<(), ControllerError> {
        va_api
            .patch_status(
                name,
                serde_json::json!({
                    "status": {
                        "attached": false,
                        "attachError": VolumeError {
                            time: Some(Time::now()),
                            code: code.map(ToString::to_string),
                            message,
                        }
                    }
                }),
            )
            .await?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl TugboatController for VolumeAttachmentController {
    fn name(&self) -> &str {
        "volume-attachment"
    }

    async fn setup(&mut self) {}

    async fn run(&self) {
        let interval = self.config.csi.requeue_interval().min(FAST_RECONCILE_CAP);
        loop {
            if let Err(err) = self.reconcile_once().await {
                warn!("VolumeAttachmentController reconcile failed: {err}");
            }
            tokio::time::sleep(interval).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tugboat_resources::manifests::storage::v1::CsiDriverSpec;

    #[test]
    fn deterministic_attachment_name_is_stable_and_valid() {
        let a = deterministic_attachment_name("pv-1", "node-a", "ebs.csi.aws.com");
        let b = deterministic_attachment_name("pv-1", "node-a", "ebs.csi.aws.com");
        let c = deterministic_attachment_name("pv-1", "node-b", "ebs.csi.aws.com");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(a.starts_with("csi-"));
        assert_eq!(a.len(), 36);
    }

    #[test]
    fn driver_requires_attach_defaults_to_true() {
        assert!(driver_requires_attach(None));
        let d = CsiDriver {
            spec: Some(CsiDriverSpec {
                attach_required: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!driver_requires_attach(Some(&d)));
    }
}
