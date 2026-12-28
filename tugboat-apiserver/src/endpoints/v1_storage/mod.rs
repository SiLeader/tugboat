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

use actix_web::{HttpResponse, Responder, get};
use utoipa::OpenApi;
use utoipa_actix_web::service_config::ServiceConfig;

mod csi_driver;
mod csi_node;
mod volume_attachment;

#[derive(OpenApi)]
#[openapi(
    paths(
        csi_driver::handle_csi_driver_create,
        csi_driver::handle_csi_driver_delete,
        csi_driver::handle_csi_driver_list,
        csi_driver::handle_csi_driver_patch,
        csi_driver::handle_csi_driver_read,
        csi_driver::handle_csi_driver_replace,
        csi_node::handle_csi_node_create,
        csi_node::handle_csi_node_delete,
        csi_node::handle_csi_node_list,
        csi_node::handle_csi_node_patch,
        csi_node::handle_csi_node_read,
        csi_node::handle_csi_node_replace,
        csi_node::handle_csi_node_status_patch,
        csi_node::handle_csi_node_status_replace,
        volume_attachment::handle_volume_attachment_create,
        volume_attachment::handle_volume_attachment_delete,
        volume_attachment::handle_volume_attachment_list,
        volume_attachment::handle_volume_attachment_patch,
        volume_attachment::handle_volume_attachment_read,
        volume_attachment::handle_volume_attachment_replace,
        volume_attachment::handle_volume_attachment_status_patch,
        volume_attachment::handle_volume_attachment_status_replace,
    ),
    components(schemas(
        tugboat_resources::manifests::storage::v1::CsiDriver,
        tugboat_resources::manifests::storage::v1::CsiDriverSpec,
        tugboat_resources::manifests::storage::v1::CsiNode,
        tugboat_resources::manifests::storage::v1::CsiNodeSpec,
        tugboat_resources::manifests::storage::v1::CsiNodeDriver,
        tugboat_resources::manifests::storage::v1::VolumeNodeResources,
        tugboat_resources::manifests::storage::v1::CsiNodeStatus,
        tugboat_resources::manifests::storage::v1::CsiNodeDriverStatus,
        tugboat_resources::manifests::storage::v1::VolumeAttachment,
        tugboat_resources::manifests::storage::v1::VolumeAttachmentSpec,
        tugboat_resources::manifests::storage::v1::VolumeAttachmentSource,
        tugboat_resources::manifests::storage::v1::VolumeAttachmentStatus,
        tugboat_resources::manifests::storage::v1::VolumeError,
        tugboat_resources::manifests::meta::v1::ObjectMeta,
        tugboat_resources::manifests::meta::v1::TypeMeta,
        tugboat_resources::manifests::meta::v1::Time,
    ))
)]
struct StorageV1ApiDoc;

#[get("/openapi/v3/apis/storage/v1")]
pub(crate) async fn openapi_storage_v1() -> impl Responder {
    HttpResponse::Ok().json(StorageV1ApiDoc::openapi())
}

pub(super) fn register_csi_driver(service: &mut ServiceConfig) {
    service
        .service(csi_driver::handle_csi_driver_create)
        .service(csi_driver::handle_csi_driver_delete)
        .service(csi_driver::handle_csi_driver_list)
        .service(csi_driver::handle_csi_driver_patch)
        .service(csi_driver::handle_csi_driver_read)
        .service(csi_driver::handle_csi_driver_replace);
}

pub(super) fn register_csi_node(service: &mut ServiceConfig) {
    service
        .service(csi_node::handle_csi_node_create)
        .service(csi_node::handle_csi_node_delete)
        .service(csi_node::handle_csi_node_list)
        .service(csi_node::handle_csi_node_patch)
        .service(csi_node::handle_csi_node_read)
        .service(csi_node::handle_csi_node_replace)
        .service(csi_node::handle_csi_node_status_patch)
        .service(csi_node::handle_csi_node_status_replace);
}

pub(super) fn register_volume_attachment(service: &mut ServiceConfig) {
    service
        .service(volume_attachment::handle_volume_attachment_create)
        .service(volume_attachment::handle_volume_attachment_delete)
        .service(volume_attachment::handle_volume_attachment_list)
        .service(volume_attachment::handle_volume_attachment_patch)
        .service(volume_attachment::handle_volume_attachment_read)
        .service(volume_attachment::handle_volume_attachment_replace)
        .service(volume_attachment::handle_volume_attachment_status_patch)
        .service(volume_attachment::handle_volume_attachment_status_replace);
}
