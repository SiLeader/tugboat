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
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Serialize, Deserialize)]
struct DiscoveryPath {
    #[serde(rename = "serverRelativeUrl")]
    server_relative_url: String,
}

#[derive(Serialize, Deserialize)]
struct DiscoveryResponse {
    paths: HashMap<String, DiscoveryPath>,
}

#[get("/openapi/v3")]
pub async fn discovery() -> impl Responder {
    let mut paths = HashMap::new();
    paths.insert(
        "apis/apiextensions/v1".to_string(),
        DiscoveryPath {
            server_relative_url: "/openapi/v3/apis/apiextensions/v1".to_string(),
        },
    );
    paths.insert(
        "apis/authorization/v1".to_string(),
        DiscoveryPath {
            server_relative_url: "/openapi/v3/apis/authorization/v1".to_string(),
        },
    );
    paths.insert(
        "apis/apps/v1".to_string(),
        DiscoveryPath {
            server_relative_url: "/openapi/v3/apis/apps/v1".to_string(),
        },
    );
    paths.insert(
        "api/v1".to_string(),
        DiscoveryPath {
            server_relative_url: "/openapi/v3/api/v1".to_string(),
        },
    );
    paths.insert(
        "apis/coordination/v1".to_string(),
        DiscoveryPath {
            server_relative_url: "/openapi/v3/apis/coordination/v1".to_string(),
        },
    );
    paths.insert(
        "apis/snapshot/v1".to_string(),
        DiscoveryPath {
            server_relative_url: "/openapi/v3/apis/snapshot/v1".to_string(),
        },
    );
    paths.insert(
        "apis/storage/v1".to_string(),
        DiscoveryPath {
            server_relative_url: "/openapi/v3/apis/storage/v1".to_string(),
        },
    );

    HttpResponse::Ok().json(DiscoveryResponse { paths })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoints::v1_apiextensions::openapi_apiextensions_v1;
    use crate::endpoints::v1_apps::openapi_apps_v1;
    use crate::endpoints::v1_authorization::openapi_authorization_v1;
    use crate::endpoints::v1_coordination::openapi_coordination_v1;
    use crate::endpoints::v1_core::openapi_core_v1;
    use crate::endpoints::v1_snapshot::openapi_snapshot_v1;
    use crate::endpoints::v1_storage::openapi_storage_v1;
    use actix_web::{App, test};
    use serde_json::Value;

    #[actix_web::test]
    async fn test_openapi_endpoints() {
        let app = test::init_service(
            App::new()
                .service(discovery)
                .service(openapi_apiextensions_v1)
                .service(openapi_authorization_v1)
                .service(openapi_apps_v1)
                .service(openapi_core_v1)
                .service(openapi_coordination_v1)
                .service(openapi_snapshot_v1)
                .service(openapi_storage_v1),
        )
        .await;

        // Test Discovery
        let req = test::TestRequest::get().uri("/openapi/v3").to_request();
        let resp: DiscoveryResponse = test::call_and_read_body_json(&app, req).await;
        assert!(resp.paths.contains_key("apis/apiextensions/v1"));
        assert_eq!(
            resp.paths["apis/apiextensions/v1"].server_relative_url,
            "/openapi/v3/apis/apiextensions/v1"
        );
        assert!(resp.paths.contains_key("apis/authorization/v1"));
        assert_eq!(
            resp.paths["apis/authorization/v1"].server_relative_url,
            "/openapi/v3/apis/authorization/v1"
        );
        assert!(resp.paths.contains_key("apis/apps/v1"));
        assert_eq!(
            resp.paths["apis/apps/v1"].server_relative_url,
            "/openapi/v3/apis/apps/v1"
        );
        assert!(resp.paths.contains_key("api/v1"));
        assert_eq!(
            resp.paths["api/v1"].server_relative_url,
            "/openapi/v3/api/v1"
        );
        assert!(resp.paths.contains_key("apis/coordination/v1"));
        assert_eq!(
            resp.paths["apis/coordination/v1"].server_relative_url,
            "/openapi/v3/apis/coordination/v1"
        );
        assert!(resp.paths.contains_key("apis/snapshot/v1"));
        assert_eq!(
            resp.paths["apis/snapshot/v1"].server_relative_url,
            "/openapi/v3/apis/snapshot/v1"
        );

        let req = test::TestRequest::get()
            .uri("/openapi/v3/apis/authorization/v1")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status().is_success());
        let body = test::read_body(resp).await;
        let schema: Value = serde_json::from_slice(&body).unwrap();
        assert!(schema["paths"]["/apis/authorization/v1/clusterroles"].is_object());
        assert!(
            schema["paths"]["/apis/authorization/v1/namespaces/{namespace}/rolebindings"]
                .is_object()
        );

        let req = test::TestRequest::get()
            .uri("/openapi/v3/apis/apiextensions/v1")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status().is_success());
        let body = test::read_body(resp).await;
        let schema: Value = serde_json::from_slice(&body).unwrap();
        assert!(schema["paths"]["/apis/apiextensions/v1/customresourcedefinitions"].is_object());
        assert!(
            schema["paths"]["/apis/apiextensions/v1/customresourcedefinitions/{name}/status"]
                .is_object()
        );

        let req = test::TestRequest::get()
            .uri("/openapi/v3/apis/apps/v1")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status().is_success());

        // Test Core V1 Schema
        let req = test::TestRequest::get()
            .uri("/openapi/v3/api/v1")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status().is_success());
        let body = test::read_body(resp).await;
        let schema: Value = serde_json::from_slice(&body).unwrap();
        assert!(schema["paths"]["/api/v1/configmaps"].is_object());
        assert!(schema["paths"]["/api/v1/namespaces/{namespace}/configmaps"].is_object());
        assert!(schema["paths"]["/api/v1/serviceaccounts"].is_object());
        assert!(schema["paths"]["/api/v1/namespaces/{namespace}/serviceaccounts"].is_object());
        assert!(
            schema["paths"]["/api/v1/namespaces/{namespace}/ships/{name}/migrate/abort"]
                .is_object()
        );

        // Test Coordination V1 Schema
        let req = test::TestRequest::get()
            .uri("/openapi/v3/apis/coordination/v1")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status().is_success());

        let req = test::TestRequest::get()
            .uri("/openapi/v3/apis/snapshot/v1")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status().is_success());
        let body = test::read_body(resp).await;
        let schema: Value = serde_json::from_slice(&body).unwrap();
        assert!(schema["paths"]["/apis/snapshot/v1/volumesnapshotclasses"].is_object());
        assert!(
            schema["paths"]["/apis/snapshot/v1/namespaces/{namespace}/volumesnapshots"].is_object()
        );

        let req = test::TestRequest::get()
            .uri("/openapi/v3/apis/storage/v1")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status().is_success());
        let body = test::read_body(resp).await;
        let schema: Value = serde_json::from_slice(&body).unwrap();
        assert!(schema["paths"]["/apis/storage/v1/csidrivers"].is_object());
        assert!(schema["paths"]["/apis/storage/v1/csinodes"].is_object());
        assert!(schema["paths"]["/apis/storage/v1/volumeattachments"].is_object());
    }
}
