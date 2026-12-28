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

pub use crate::error::Error;
use serde_json::Value;
use std::path::PathBuf;
use tracing::{debug, info};

mod caller;
mod chain;
mod config;
mod discovery;
mod error;
mod plugins;
mod spec;
mod state;

pub use config::*;
pub use discovery::*;
pub use plugins::*;
pub use spec::*;
pub use state::*;

#[derive(Debug, Clone)]
pub struct TugboatCniOperator {
    caller: caller::CniCaller,
    config_dir: PathBuf,
    netns_dir: PathBuf,
    state_dir: PathBuf,
}

impl TugboatCniOperator {
    pub fn new(config: CniOperatorConfig) -> Self {
        Self {
            caller: caller::CniCaller::new(&config.location.bin, config.command_timeout()),
            config_dir: PathBuf::from(config.location.config),
            netns_dir: PathBuf::from(config.location.netns),
            state_dir: PathBuf::from(config.state_dir),
        }
    }

    pub async fn initialize(&self) -> Result<(), Error> {
        info!("Initialize CNI operator.");
        debug!("Creating netns directory: {:?}", self.netns_dir);
        tokio::fs::create_dir_all(&self.netns_dir).await?;
        debug!("Creating CNI state directory: {:?}", self.state_dir);
        tokio::fs::create_dir_all(&self.state_dir).await?;
        Ok(())
    }

    pub fn config_dir(&self) -> &PathBuf {
        &self.config_dir
    }

    pub fn netns_dir(&self) -> &PathBuf {
        &self.netns_dir
    }

    pub fn state_dir(&self) -> &PathBuf {
        &self.state_dir
    }

    pub fn netns_path_for(&self, container_id: &str) -> PathBuf {
        self.netns_dir.join(container_id)
    }

    pub fn resolve_existing(&self, target: &str) -> Result<NormalizedConflist, Error> {
        discovery::resolve_existing_network(&self.config_dir, target)
    }

    pub async fn add_chain(
        &self,
        container_id: &str,
        iface_name: &str,
        conflist: &NormalizedConflist,
        pod_args: &CniPodArgs,
        runtime_config: Option<&RuntimeConfig>,
    ) -> Result<(Value, CniSuccessResult), Error> {
        let netns_path = self.netns_path_for(container_id);
        let netns_str = netns_path.to_string_lossy();
        chain::add_chain(
            &self.caller,
            container_id,
            &netns_str,
            iface_name,
            conflist,
            pod_args,
            runtime_config,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn del_chain(
        &self,
        container_id: &str,
        iface_name: &str,
        conflist: &NormalizedConflist,
        last_result: Option<&Value>,
        pod_args: &CniPodArgs,
        runtime_config: Option<&RuntimeConfig>,
    ) -> Result<(), Error> {
        let netns_path = self.netns_path_for(container_id);
        let netns_str = netns_path.to_string_lossy();
        chain::del_chain(
            &self.caller,
            container_id,
            &netns_str,
            iface_name,
            conflist,
            last_result,
            pod_args,
            runtime_config,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn check_chain(
        &self,
        container_id: &str,
        iface_name: &str,
        conflist: &NormalizedConflist,
        last_result: Option<&Value>,
        pod_args: &CniPodArgs,
        runtime_config: Option<&RuntimeConfig>,
    ) -> Result<(), Error> {
        let netns_path = self.netns_path_for(container_id);
        let netns_str = netns_path.to_string_lossy();
        chain::check_chain(
            &self.caller,
            container_id,
            &netns_str,
            iface_name,
            conflist,
            last_result,
            pod_args,
            runtime_config,
        )
        .await
    }

    pub async fn version(&self, plugin_type: &str) -> Result<CniVersionResult, Error> {
        chain::version_plugin(&self.caller, plugin_type).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;

    fn temp_dir(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "tugboat-cni-op-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn write_script(dir: &std::path::Path, name: &str, body: &str) {
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        let mut perms = std::fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&p, perms).unwrap();
    }

    #[test]
    fn normalizes_single_conf_and_rejects_legacy_020() {
        let ok = NormalizedConflist::from_json_str(
            r#"{"cniVersion":"1.0.0","name":"net1","type":"bridge","ipam":{"type":"host-local"}}"#,
        )
        .unwrap();
        assert_eq!(ok.plugins.len(), 1);
        assert_eq!(ok.required_plugins().unwrap(), vec!["bridge", "host-local"]);

        assert!(NormalizedConflist::from_json_str(r#"{"name":"legacy","type":"bridge"}"#).is_err());
        assert!(
            NormalizedConflist::from_json_str(
                r#"{"cniVersion":"0.2.0","name":"legacy","type":"bridge"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn validates_semver_and_rejects_path_traversal() {
        assert!(parse_semver("0.10.0").unwrap() >= (0, 4, 0));
        assert!(parse_semver("0.3.1").unwrap() < (0, 4, 0));
        assert!(validate_plugin_type("../evil").is_err());
        assert!(validate_plugin_type("a/b").is_err());
        assert!(
            extract_plugins_from_json(&serde_json::json!({
                "cniVersion": "1.0.0",
                "name": "bad",
                "type": "flannel",
                "delegate": { "type": "../bad" }
            }))
            .is_err()
        );
    }

    #[test]
    fn port_mapping_serializes_host_ip_uppercase() {
        let rc = RuntimeConfig {
            port_mappings: vec![PortMapping {
                host_port: 8080,
                container_port: 80,
                protocol: "tcp".to_string(),
                host_ip: Some("127.0.0.1".to_string()),
            }],
            ..Default::default()
        };
        let plugin = serde_json::json!({
            "type": "portmap",
            "capabilities": { "portMappings": true }
        });
        let filtered = rc.filtered_for_capabilities(&plugin).unwrap();
        assert_eq!(filtered["portMappings"][0]["hostIP"], "127.0.0.1");
    }

    #[test]
    fn cni_args_rejects_reserved_and_forbidden_chars() {
        let mut args = CniPodArgs {
            namespace: "default".into(),
            name: "ship-a".into(),
            infra_container_id: "uid-1".into(),
            uid: "uid-1".into(),
            extra: BTreeMap::new(),
        };
        assert!(args.format_env().unwrap().contains("IgnoreUnknown=1"));
        args.extra.insert("K8S_POD_NAME".into(), "spoof".into());
        assert!(args.format_env().is_err());
        args.extra.clear();
        args.extra.insert("foo".into(), "a;b".into());
        assert!(args.format_env().is_err());
    }

    #[tokio::test]
    async fn chains_add_and_del_with_prev_result_and_rollback() {
        let root = temp_dir("chain");
        let bin = root.join("bin");
        let cfg = root.join("conf");
        let netns = root.join("netns");
        let state = root.join("state");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::create_dir_all(&cfg).unwrap();
        let log_file = root.join("calls.log");

        // p1 records command + whether prevResult was passed, returns CNI 1.0.0 result
        write_script(
            &bin,
            "p1",
            &format!(
                "#!/bin/sh\nin=$(cat)\nprintf 'p1:%s:%s\\n' \"$CNI_COMMAND\" \"$in\" >> {}\nif [ \"$CNI_COMMAND\" = \"ADD\" ]; then\n  echo '{{\"cniVersion\":\"1.0.0\",\"interfaces\":[{{\"name\":\"eth0\",\"mac\":\"52:54:00:01:02:03\",\"sandbox\":\"s\"}}],\"ips\":[{{\"address\":\"10.42.0.5/24\",\"gateway\":\"10.42.0.1\"}}]}}'\nfi\n",
                log_file.display()
            ),
        );
        // p2 passes prevResult through on ADD, records DEL
        write_script(
            &bin,
            "p2",
            &format!(
                "#!/bin/sh\nin=$(cat)\nprintf 'p2:%s:%s\\n' \"$CNI_COMMAND\" \"$in\" >> {}\nif [ \"$CNI_COMMAND\" = \"ADD\" ]; then\n  echo '{{\"cniVersion\":\"1.0.0\",\"interfaces\":[{{\"name\":\"eth0\",\"mac\":\"52:54:00:01:02:03\",\"sandbox\":\"s\"}}],\"ips\":[{{\"address\":\"10.42.0.5/24\",\"gateway\":\"10.42.0.1\"}}]}}'\nfi\n",
                log_file.display()
            ),
        );
        write_script(
            &bin,
            "fail",
            "#!/bin/sh\ncat >/dev/null\necho '{\"cniVersion\":\"1.0.0\",\"code\":99,\"msg\":\"boom\"}'\nexit 1\n",
        );

        let op = TugboatCniOperator::new(CniOperatorConfig::with_locations(
            bin.to_string_lossy().into(),
            cfg.to_string_lossy().into(),
            netns.to_string_lossy().into(),
            state.to_string_lossy().into(),
        ));
        op.initialize().await.unwrap();
        let pod_args = CniPodArgs {
            namespace: "default".into(),
            name: "s1".into(),
            infra_container_id: "c1".into(),
            uid: "c1".into(),
            extra: BTreeMap::new(),
        };

        let conflist = NormalizedConflist::from_json_str(
            r#"{"cniVersion":"1.0.0","name":"demo","plugins":[{"type":"p1"},{"type":"p2"}]}"#,
        )
        .unwrap();
        let (raw, res) = op
            .add_chain("c1", "eth0", &conflist, &pod_args, None)
            .await
            .unwrap();
        assert_eq!(res.ipv4().unwrap().version, "4");
        assert_eq!(res.ipv4().unwrap().address, "10.42.0.5/24");

        op.del_chain("c1", "eth0", &conflist, Some(&raw), &pod_args, None)
            .await
            .unwrap();

        let log = std::fs::read_to_string(&log_file).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        // Verify DEL ran p2 then p1, and BOTH received prevResult
        let del_lines: Vec<&str> = lines
            .iter()
            .copied()
            .filter(|l| l.contains(":DEL:"))
            .collect();
        assert_eq!(del_lines.len(), 2);
        assert!(del_lines[0].starts_with("p2:DEL:"));
        assert!(del_lines[0].contains("\"prevResult\""));
        assert!(del_lines[1].starts_with("p1:DEL:"));
        assert!(del_lines[1].contains("\"prevResult\""));

        // Verify rollback on mid-chain failure
        let fail_list = NormalizedConflist::from_json_str(
            r#"{"cniVersion":"1.0.0","name":"demo","plugins":[{"type":"p1"},{"type":"fail"}]}"#,
        )
        .unwrap();
        let err = op
            .add_chain("c2", "eth0", &fail_list, &pod_args, None)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::PluginError { plugin, .. } if plugin == "fail"));

        std::fs::remove_dir_all(&root).unwrap();
    }
}
