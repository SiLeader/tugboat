use crate::base::TugboatController;
use crate::config::ControllerManagerConfig;
use crate::error::ControllerError;
use crate::provisioning::{
    PV_FINALIZER, is_managed_pv, is_retryable_csi_cleanup_error, load_secret_reference,
    managed_pv_label_selector, provisioner_config, pv_provisioner, should_delete_backing_volume,
};
use std::time::Duration;
use tokio::time::sleep;
use tugboat_client::runtime::{
    Action, Controller, FinalizerEvent, ReconcileEvent, Reconciler, finalizer,
};
use tugboat_client::{Api, TugboatClient, WatchParams};
use tugboat_csi_operator::TugboatCsiOperator;
use tugboat_resources::ObjectMetaResource;
use tugboat_resources::manifests::core::v1::{PersistentVolume, PersistentVolumeClaim};
use tugboat_resources::manifests::storage::v1::VolumeAttachment;

#[derive(Clone)]
struct PersistentVolumeCleanupReconciler {
    client: TugboatClient,
    csi_operator: TugboatCsiOperator,
    config: ControllerManagerConfig,
}

pub(crate) struct PersistentVolumeCleanupController {
    controller: Controller<PersistentVolume>,
    reconciler: PersistentVolumeCleanupReconciler,
}

impl PersistentVolumeCleanupController {
    pub(crate) fn new(
        client: TugboatClient,
        csi_operator: TugboatCsiOperator,
        config: ControllerManagerConfig,
    ) -> Self {
        Self {
            controller: Controller::new(Api::all(client.clone()))
                .with_watch_params(WatchParams::default().labels(managed_pv_label_selector())),
            reconciler: PersistentVolumeCleanupReconciler {
                client,
                csi_operator,
                config,
            },
        }
    }
}

#[async_trait::async_trait]
impl TugboatController for PersistentVolumeCleanupController {
    fn name(&self) -> &str {
        "pv-cleanup"
    }

    async fn setup(&mut self) {}

    async fn run(&self) {
        self.controller.clone().run(self.reconciler.clone()).await;
    }
}

#[async_trait::async_trait]
impl Reconciler<PersistentVolume> for PersistentVolumeCleanupReconciler {
    type Error = ControllerError;

    async fn reconcile(
        &self,
        event: ReconcileEvent<PersistentVolume>,
    ) -> Result<Action, Self::Error> {
        match event {
            ReconcileEvent::Applied(volume) => self.reconcile_applied(volume).await,
            ReconcileEvent::Deleted(_) => Ok(Action::await_change()),
        }
    }
}

impl PersistentVolumeCleanupReconciler {
    fn requeue_action(&self) -> Action {
        Action::requeue(self.config.csi.requeue_interval())
    }

    async fn reconcile_applied(
        &self,
        persistent_volume: PersistentVolume,
    ) -> Result<Action, ControllerError> {
        if !is_managed_pv(&persistent_volume) {
            return Ok(Action::await_change());
        }

        if !should_delete_backing_volume(&persistent_volume)? {
            return self.remove_finalizer_if_present(persistent_volume).await;
        }

        // Check VolumeAttachments BEFORE invoking `finalizer()` so we requeue cleanly
        // at `requeue_interval()` with an INFO log instead of ERROR backoff spam.
        if persistent_volume.deletion_timestamp().is_some()
            && persistent_volume.has_finalizer(PV_FINALIZER)
            && let Some(name) = persistent_volume.name()
            && self.has_active_volume_attachments(name).await?
        {
            tracing::info!(
                "Delaying DeleteVolume for PersistentVolume '{}' until all VolumeAttachments are removed",
                name
            );
            return Ok(self.requeue_action());
        }

        let api: Api<PersistentVolume> = Api::all(self.client.clone());
        finalizer(&api, PV_FINALIZER, persistent_volume, {
            let this = self.clone();
            move |event| async move {
                match event {
                    FinalizerEvent::Apply(persistent_volume) => {
                        this.reconcile_active_volume(persistent_volume).await
                    }
                    FinalizerEvent::Cleanup(persistent_volume) => {
                        this.cleanup_backing_volume(persistent_volume).await
                    }
                }
            }
        })
        .await
        .map_err(|err| ControllerError::Finalizer(err.to_string()))
    }

    async fn reconcile_active_volume(
        &self,
        persistent_volume: PersistentVolume,
    ) -> Result<Action, ControllerError> {
        if self.bound_claim_exists(&persistent_volume).await? {
            return Ok(self.requeue_action());
        }

        let name = persistent_volume
            .name()
            .ok_or(ControllerError::MissingName("PersistentVolume"))?
            .to_string();
        let api: Api<PersistentVolume> = Api::all(self.client.clone());
        api.delete(&name).await?;
        Ok(Action::requeue_immediately())
    }

    async fn cleanup_backing_volume(
        &self,
        persistent_volume: PersistentVolume,
    ) -> Result<Action, ControllerError> {
        let name = persistent_volume
            .name()
            .ok_or(ControllerError::MissingName("PersistentVolume"))?
            .to_string();

        let provisioner = pv_provisioner(&persistent_volume)?;
        let Some(provisioner_config) = provisioner_config(&self.config, &provisioner) else {
            tracing::warn!(
                "Provisioner '{}' for managed PersistentVolume '{}' is not configured; skipping CSI volume cleanup",
                provisioner,
                name
            );
            return Ok(Action::await_change());
        };

        let spec = persistent_volume
            .spec
            .as_ref()
            .ok_or_else(|| ControllerError::MissingPersistentVolumeSpec { name: name.clone() })?;
        let Some(csi) = spec.csi.as_ref() else {
            tracing::warn!(
                "Managed PersistentVolume '{}' has no CSI source; skipping backing volume cleanup",
                name
            );
            return Ok(Action::await_change());
        };
        if csi.volume_handle.is_empty() {
            return Err(ControllerError::MissingVolumeHandle { name });
        }

        // Wait until all VolumeAttachments referencing this PV are gone before DeleteVolume
        // (defense-in-depth in case an attachment appeared after `reconcile_applied` checked).
        if self.has_active_volume_attachments(&name).await? {
            tracing::info!(
                "Delaying DeleteVolume for PersistentVolume '{}' until all VolumeAttachments are removed",
                name
            );
            // Must return Err so `finalizer()` keeps PV_FINALIZER and retries later.
            return Err(ControllerError::VolumeStillAttached { name });
        }

        let delete_secret_ref = csi
            .controller_delete_secret_ref
            .as_ref()
            .or(csi.controller_create_secret_ref.as_ref());
        let controller_delete_secrets = match load_secret_reference(&self.client, delete_secret_ref)
            .await
        {
            Ok(secrets) => secrets,
            Err(ControllerError::Client(tugboat_client::Error::Api(status)))
                if status.code == 404 =>
            {
                tracing::warn!(
                    "CSI cleanup secret for PersistentVolume '{}' was not found (404); retrying cleanup with empty secrets",
                    name
                );
                std::collections::HashMap::new()
            }
            Err(err) => return Err(err),
        };

        let endpoint = provisioner_config.effective_endpoint()?;
        self.delete_volume_with_retry(
            &name,
            &endpoint,
            csi.volume_handle.clone(),
            controller_delete_secrets,
        )
        .await?;
        Ok(Action::await_change())
    }

    async fn delete_volume_with_retry(
        &self,
        persistent_volume_name: &str,
        endpoint: &tugboat_csi_operator::CsiEndpoint,
        volume_handle: String,
        secrets: std::collections::HashMap<String, String>,
    ) -> Result<(), ControllerError> {
        const MAX_RETRIES: usize = 4;
        const BASE_RETRY_DELAY: Duration = Duration::from_millis(250);

        for attempt in 1..=MAX_RETRIES {
            match self
                .csi_operator
                .delete_volume_endpoint(endpoint, volume_handle.clone(), secrets.clone())
                .await
            {
                Ok(()) | Err(tugboat_csi_operator::Error::VolumeNotFound) => return Ok(()),
                Err(err) if attempt < MAX_RETRIES && is_retryable_csi_cleanup_error(&err) => {
                    tracing::warn!(
                        "Failed to delete CSI backing volume '{}' for PersistentVolume '{}' (attempt {}/{}): {}",
                        volume_handle,
                        persistent_volume_name,
                        attempt,
                        MAX_RETRIES,
                        err
                    );
                    let delay = BASE_RETRY_DELAY.saturating_mul(2u32.pow((attempt - 1) as u32));
                    sleep(delay).await;
                }
                Err(err) => {
                    if is_retryable_csi_cleanup_error(&err) {
                        tracing::error!(
                            "Failed to delete CSI backing volume '{}' for PersistentVolume '{}' after {} attempts: {}",
                            volume_handle,
                            persistent_volume_name,
                            attempt,
                            err
                        );
                    } else {
                        tracing::error!(
                            "Failed to delete CSI backing volume '{}' for PersistentVolume '{}' due to non-retryable \
                             error on attempt {}/{}: {}",
                            volume_handle,
                            persistent_volume_name,
                            attempt,
                            MAX_RETRIES,
                            err
                        );
                    }
                    return Err(err.into());
                }
            }
        }

        Ok(())
    }

    async fn has_active_volume_attachments(&self, pv_name: &str) -> Result<bool, ControllerError> {
        let va_api: Api<VolumeAttachment> = Api::all(self.client.clone());
        Ok(va_api.list().await?.iter().any(|va| {
            va.spec
                .as_ref()
                .and_then(|s| s.source.as_ref())
                .and_then(|src| src.persistent_volume_name.as_deref())
                == Some(pv_name)
        }))
    }

    async fn bound_claim_exists(
        &self,
        persistent_volume: &PersistentVolume,
    ) -> Result<bool, ControllerError> {
        let name = persistent_volume
            .name()
            .ok_or(ControllerError::MissingName("PersistentVolume"))?
            .to_string();
        let spec = persistent_volume
            .spec
            .as_ref()
            .ok_or_else(|| ControllerError::MissingPersistentVolumeSpec { name: name.clone() })?;
        let Some(claim_ref) = spec.claim_ref.as_ref() else {
            return Ok(false);
        };

        let claim_api: Api<PersistentVolumeClaim> =
            Api::namespaced(self.client.clone(), &claim_ref.namespace);
        Ok(claim_api.get(&claim_ref.name).await?.is_some())
    }

    async fn remove_finalizer_if_present(
        &self,
        persistent_volume: PersistentVolume,
    ) -> Result<Action, ControllerError> {
        if !persistent_volume.has_finalizer(PV_FINALIZER) {
            return Ok(Action::await_change());
        }

        let name = persistent_volume
            .name()
            .ok_or(ControllerError::MissingName("PersistentVolume"))?
            .to_string();
        let api: Api<PersistentVolume> = Api::all(self.client.clone());
        let mut updated = persistent_volume;
        updated.remove_finalizer(PV_FINALIZER);
        let updated = api.replace(&name, updated).await?;
        if updated.deletion_timestamp().is_some() && !updated.has_finalizers() {
            match api.delete(&name).await {
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(
                        "Failed to delete PersistentVolume '{name}' after finalizer removal: {err}"
                    );
                }
            }
        }
        Ok(Action::await_change())
    }
}

#[cfg(test)]
mod tests {
    use crate::provisioning::is_retryable_csi_cleanup_error;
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
            &tugboat_csi_operator::Error::InvalidVolumeName("bad".to_string())
        ));
    }
}
