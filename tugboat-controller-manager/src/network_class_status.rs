use crate::base::TugboatController;
use crate::config::ControllerManagerConfig;
use tugboat_client::{Api, TugboatClient};
use tugboat_resources::manifests::core::v1::{
    ClusterNetworkClass, NetworkClass, NetworkClassCondition, NetworkClassNodePluginStatus,
    NetworkClassSpec, NetworkClassStatus, Node, NodeCniPluginStatus,
};
use tugboat_resources::manifests::meta::v1::Time;

pub(crate) struct NetworkClassStatusController {
    client: TugboatClient,
    config: ControllerManagerConfig,
}

impl NetworkClassStatusController {
    pub(crate) fn new(client: TugboatClient, config: ControllerManagerConfig) -> Self {
        Self { client, config }
    }

    async fn reconcile_all(&self) -> Result<(), tugboat_client::Error> {
        let node_api: Api<Node> = Api::all(self.client.clone());
        let cluster_network_class_api: Api<ClusterNetworkClass> = Api::all(self.client.clone());
        let network_class_api: Api<NetworkClass> = Api::all(self.client.clone());

        let nodes = node_api.list().await?;

        for mut network_class in cluster_network_class_api.list().await? {
            let Some(name) = network_class
                .object_meta
                .as_ref()
                .and_then(|meta| meta.name.clone())
            else {
                tracing::warn!("Skipping ClusterNetworkClass without metadata.name");
                continue;
            };
            network_class.status = Some(build_network_class_status(
                network_class.spec.as_ref(),
                &nodes,
            ));
            cluster_network_class_api
                .replace_status(&name, network_class)
                .await?;
        }

        for mut network_class in network_class_api.list().await? {
            let Some(meta) = network_class.object_meta.as_ref() else {
                tracing::warn!("Skipping NetworkClass without metadata");
                continue;
            };
            let Some(name) = meta.name.clone() else {
                tracing::warn!("Skipping NetworkClass without metadata.name");
                continue;
            };
            let Some(namespace) = meta.namespace.clone() else {
                tracing::warn!(
                    "Skipping NetworkClass '{}' without metadata.namespace",
                    name
                );
                continue;
            };

            network_class.status = Some(build_network_class_status(
                network_class.spec.as_ref(),
                &nodes,
            ));
            let network_class_api: Api<NetworkClass> =
                Api::namespaced(self.client.clone(), &namespace);
            network_class_api
                .replace_status(&name, network_class)
                .await?;
        }

        Ok(())
    }
}

#[async_trait::async_trait]
impl TugboatController for NetworkClassStatusController {
    fn name(&self) -> &str {
        "networkclass-status"
    }

    async fn setup(&mut self) {}

    async fn run(&self) {
        let interval = self.config.network.requeue_interval();
        loop {
            if let Err(err) = self.reconcile_all().await {
                tracing::warn!("Failed to reconcile network class status: {}", err);
            }
            tokio::time::sleep(interval).await;
        }
    }
}

fn build_network_class_status(
    spec: Option<&NetworkClassSpec>,
    nodes: &[Node],
) -> NetworkClassStatus {
    let timestamp = Some(Time::now());
    let Some(spec) = spec else {
        let reason = "NetworkClass spec is missing.".to_string();
        return NetworkClassStatus {
            conditions: vec![
                NetworkClassCondition {
                    r#type: "Accepted".to_string(),
                    status: "False".to_string(),
                    message: reason.clone(),
                    timestamp,
                },
                NetworkClassCondition {
                    r#type: "Ready".to_string(),
                    status: "False".to_string(),
                    message: reason,
                    timestamp,
                },
            ],
            ready_nodes: Vec::new(),
            nodes_status: Vec::new(),
            required_plugins: Vec::new(),
        };
    };

    let required_plugins = match tugboat_resources::cni::extract_required_plugins(spec, None) {
        Ok(plugins) => plugins,
        Err(reason) => {
            return NetworkClassStatus {
                conditions: vec![
                    NetworkClassCondition {
                        r#type: "Accepted".to_string(),
                        status: "False".to_string(),
                        message: reason.clone(),
                        timestamp,
                    },
                    NetworkClassCondition {
                        r#type: "Ready".to_string(),
                        status: "False".to_string(),
                        message: reason,
                        timestamp,
                    },
                ],
                ready_nodes: Vec::new(),
                nodes_status: Vec::new(),
                required_plugins: Vec::new(),
            };
        }
    };

    let nodes_status = build_nodes_status(nodes, spec, &required_plugins);

    let ready_nodes = nodes_status
        .iter()
        .filter(|status| {
            status
                .plugins
                .iter()
                .all(|plugin| plugin.ready.unwrap_or(false))
        })
        .map(|status| status.node_name.clone())
        .collect::<Vec<_>>();

    let ready_message = if ready_nodes.is_empty() {
        format!(
            "No node currently satisfies the required CNI plugins/networks ({}).",
            required_plugins.join(", ")
        )
    } else {
        format!(
            "{} node(s) satisfy the required CNI configuration.",
            ready_nodes.len()
        )
    };

    NetworkClassStatus {
        conditions: vec![
            NetworkClassCondition {
                r#type: "Accepted".to_string(),
                status: "True".to_string(),
                message: "NetworkClass configuration is valid.".to_string(),
                timestamp,
            },
            NetworkClassCondition {
                r#type: "Ready".to_string(),
                status: if ready_nodes.is_empty() {
                    "False".to_string()
                } else {
                    "True".to_string()
                },
                message: ready_message,
                timestamp,
            },
        ],
        ready_nodes,
        nodes_status,
        required_plugins,
    }
}

fn build_nodes_status(
    nodes: &[Node],
    spec: &NetworkClassSpec,
    base_required_plugins: &[String],
) -> Vec<NetworkClassNodePluginStatus> {
    nodes
        .iter()
        .filter_map(|node| {
            let node_name = node
                .object_meta
                .as_ref()
                .and_then(|meta| meta.name.as_ref())?
                .clone();
            let statuses = node
                .status
                .as_ref()
                .map(|status| status.cni_plugins.as_slice())
                .unwrap_or(&[]);

            let node_plugins =
                match tugboat_resources::cni::extract_required_plugins(spec, Some(node)) {
                    Ok(plugins) => plugins,
                    Err(reason) => {
                        return Some(NetworkClassNodePluginStatus {
                            node_name,
                            plugins: vec![NodeCniPluginStatus {
                                name: "existing-network".to_string(),
                                ready: Some(false),
                                message: reason,
                            }],
                        });
                    }
                };

            let required = if node_plugins.is_empty() {
                base_required_plugins
            } else {
                node_plugins.as_slice()
            };

            let plugins = required
                .iter()
                .map(|plugin| {
                    statuses
                        .iter()
                        .find(|status| status.name == *plugin)
                        .cloned()
                        .unwrap_or_else(|| NodeCniPluginStatus {
                            name: plugin.clone(),
                            ready: Some(false),
                            message: format!(
                                "Node does not advertise required CNI plugin '{}'.",
                                plugin
                            ),
                        })
                })
                .collect::<Vec<_>>();

            Some(NetworkClassNodePluginStatus { node_name, plugins })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tugboat_resources::manifests::core::v1::{
        BridgeNetworkSpec, NodeCniNetworkStatus, NodeStatus,
    };
    use tugboat_resources::manifests::meta::v1::ObjectMeta;

    #[test]
    fn bridge_network_class_is_ready_when_node_has_required_plugins() {
        let status = build_network_class_status(
            Some(&NetworkClassSpec {
                bridge: Some(BridgeNetworkSpec {
                    subnet: "10.42.0.0/24".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            &[node_with_plugins(&[
                ("bridge", true),
                ("host-local", true),
                ("loopback", true),
            ])],
        );

        assert_eq!(status.conditions[0].status, "True");
        assert_eq!(status.conditions[1].status, "True");
        assert_eq!(status.ready_nodes, vec!["node-a".to_string()]);
        assert_eq!(
            status.required_plugins,
            vec!["bridge", "host-local", "loopback"]
        );
    }

    #[test]
    fn raw_cni_config_extracts_delegate_and_ipam_plugins() {
        let status = build_network_class_status(
            Some(&NetworkClassSpec {
                cni_config: Some(
                    r#"{"cniVersion":"1.0.0","name":"flannel-net","plugins":[{"type":"flannel","delegate":{"type":"bridge","ipam":{"type":"host-local"}}},{"type":"portmap"}]}"#.to_string(),
                ),
                ..Default::default()
            }),
            &[node_with_plugins(&[
                ("bridge", true),
                ("loopback", true),
                ("flannel", true),
                ("host-local", true),
            ])],
        );

        assert_eq!(status.conditions[0].status, "True");
        assert_eq!(status.conditions[1].status, "False");
        assert!(status.required_plugins.contains(&"portmap".to_string()));
        assert!(status.required_plugins.contains(&"host-local".to_string()));
    }

    #[test]
    fn missing_source_is_rejected() {
        let status = build_network_class_status(Some(&NetworkClassSpec::default()), &[]);

        assert_eq!(status.conditions[0].status, "False");
        assert_eq!(status.conditions[1].status, "False");
    }

    #[test]
    fn existing_network_checks_node_advertised_cni_networks() {
        let node = Node {
            object_meta: Some(ObjectMeta {
                name: Some("node-a".to_string()),
                ..Default::default()
            }),
            status: Some(NodeStatus {
                cni_plugins: vec![
                    NodeCniPluginStatus {
                        name: "loopback".to_string(),
                        ready: Some(true),
                        ..Default::default()
                    },
                    NodeCniPluginStatus {
                        name: "calico".to_string(),
                        ready: Some(true),
                        ..Default::default()
                    },
                ],
                cni_networks: vec![NodeCniNetworkStatus {
                    name: "k8s-pod-network".to_string(),
                    file_name: "10-calico.conflist".to_string(),
                    cni_version: "0.3.1".to_string(),
                    plugins: vec!["calico".to_string()],
                    ready: true,
                    message: String::new(),
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let status = build_network_class_status(
            Some(&NetworkClassSpec {
                existing_network: Some("k8s-pod-network".to_string()),
                ..Default::default()
            }),
            &[node],
        );

        assert_eq!(status.conditions[0].status, "True");
        assert_eq!(status.conditions[1].status, "True");
        assert_eq!(status.ready_nodes, vec!["node-a".to_string()]);
    }

    fn node_with_plugins(plugins: &[(&str, bool)]) -> Node {
        Node {
            object_meta: Some(ObjectMeta {
                name: Some("node-a".to_string()),
                ..Default::default()
            }),
            status: Some(NodeStatus {
                cni_plugins: plugins
                    .iter()
                    .map(|(name, ready)| NodeCniPluginStatus {
                        name: (*name).to_string(),
                        ready: Some(*ready),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
}
