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

use tugboat_client::{Api, TugboatClient};
use tugboat_resources::manifests::core::v1::{
    ClusterNetworkClass, NetworkClass, Node, PersistentVolume, PersistentVolumeClaim, RuntimeClass,
    Ship, ShipClass, StorageClass,
};
use tugboat_resources::manifests::storage::v1::{CsiDriver, CsiNode, VolumeAttachment};

pub(crate) struct Cache {
    client: TugboatClient,
    cluster_network_classes: Vec<ClusterNetworkClass>,
    network_classes: Vec<NetworkClass>,
    runtime_classes: Vec<RuntimeClass>,
    nodes: Vec<Node>,
    ships: Vec<Ship>,
    ship_classes: Vec<ShipClass>,
    persistent_volume_claims: Vec<PersistentVolumeClaim>,
    persistent_volumes: Vec<PersistentVolume>,
    storage_classes: Vec<StorageClass>,
    csi_nodes: Vec<CsiNode>,
    csi_drivers: Vec<CsiDriver>,
    volume_attachments: Vec<VolumeAttachment>,
}

impl Cache {
    pub fn new(client: TugboatClient) -> Self {
        Self {
            client,
            cluster_network_classes: Vec::new(),
            network_classes: Vec::new(),
            runtime_classes: Vec::new(),
            nodes: Vec::new(),
            ships: Vec::new(),
            ship_classes: Vec::new(),
            persistent_volume_claims: Vec::new(),
            persistent_volumes: Vec::new(),
            storage_classes: Vec::new(),
            csi_nodes: Vec::new(),
            csi_drivers: Vec::new(),
            volume_attachments: Vec::new(),
        }
    }

    pub async fn refresh(&mut self) -> Result<(), tugboat_client::Error> {
        let cluster_network_class_api: Api<ClusterNetworkClass> = Api::all(self.client.clone());
        let network_class_api: Api<NetworkClass> = Api::all(self.client.clone());
        let runtime_class_api: Api<RuntimeClass> = Api::all(self.client.clone());
        let node_api: Api<Node> = Api::all(self.client.clone());
        let ship_api: Api<Ship> = Api::all(self.client.clone());
        let ship_class_api: Api<ShipClass> = Api::all(self.client.clone());
        let pvc_api: Api<PersistentVolumeClaim> = Api::all(self.client.clone());
        let pv_api: Api<PersistentVolume> = Api::all(self.client.clone());
        let storage_class_api: Api<StorageClass> = Api::all(self.client.clone());
        let csi_node_api: Api<CsiNode> = Api::all(self.client.clone());
        let csi_driver_api: Api<CsiDriver> = Api::all(self.client.clone());
        let volume_attachment_api: Api<VolumeAttachment> = Api::all(self.client.clone());

        self.cluster_network_classes = cluster_network_class_api.list().await?;
        self.network_classes = network_class_api.list().await?;
        self.runtime_classes = runtime_class_api.list().await?;
        self.nodes = node_api.list().await?;
        self.ships = ship_api.list().await?;
        self.ship_classes = ship_class_api.list().await?;
        self.persistent_volume_claims = pvc_api.list().await?;
        self.persistent_volumes = pv_api.list().await?;
        self.storage_classes = storage_class_api.list().await?;
        self.csi_nodes = csi_node_api.list().await?;
        self.csi_drivers = csi_driver_api.list().await?;
        self.volume_attachments = volume_attachment_api.list().await?;

        tracing::debug!(
            "Cache refreshed: {} cluster network classes, {} network classes, {} runtime classes, \
             {} nodes, {} ships, {} ship classes, {} pvcs, {} pvs, {} storage classes, \
             {} csi nodes, {} csi drivers, {} volume attachments",
            self.cluster_network_classes.len(),
            self.network_classes.len(),
            self.runtime_classes.len(),
            self.nodes.len(),
            self.ships.len(),
            self.ship_classes.len(),
            self.persistent_volume_claims.len(),
            self.persistent_volumes.len(),
            self.storage_classes.len(),
            self.csi_nodes.len(),
            self.csi_drivers.len(),
            self.volume_attachments.len(),
        );

        Ok(())
    }

    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }

    pub fn cluster_network_classes(&self) -> &[ClusterNetworkClass] {
        &self.cluster_network_classes
    }

    pub fn network_classes(&self) -> &[NetworkClass] {
        &self.network_classes
    }

    pub fn runtime_classes(&self) -> &[RuntimeClass] {
        &self.runtime_classes
    }

    pub fn find_runtime_class(&self, name: &str) -> Option<&RuntimeClass> {
        self.runtime_classes
            .iter()
            .find(|rc| rc.object_meta.as_ref().and_then(|m| m.name.as_deref()) == Some(name))
    }

    pub fn ships(&self) -> &[Ship] {
        &self.ships
    }

    pub fn ship_classes(&self) -> &[ShipClass] {
        &self.ship_classes
    }

    pub fn find_ship_class(&self, name: &str) -> Option<&ShipClass> {
        self.ship_classes
            .iter()
            .find(|sc| sc.object_meta.as_ref().and_then(|m| m.name.as_deref()) == Some(name))
    }

    pub fn persistent_volume_claims(&self) -> &[PersistentVolumeClaim] {
        &self.persistent_volume_claims
    }

    pub fn persistent_volumes(&self) -> &[PersistentVolume] {
        &self.persistent_volumes
    }

    pub fn storage_classes(&self) -> &[StorageClass] {
        &self.storage_classes
    }

    pub fn csi_nodes(&self) -> &[CsiNode] {
        &self.csi_nodes
    }

    pub fn csi_drivers(&self) -> &[CsiDriver] {
        &self.csi_drivers
    }

    pub fn volume_attachments(&self) -> &[VolumeAttachment] {
        &self.volume_attachments
    }
}
