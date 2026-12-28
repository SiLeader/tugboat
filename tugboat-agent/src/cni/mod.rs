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

pub(crate) mod binder;
pub(crate) mod dhcp;

use binder::{
    BindRequest, BindingMode, GuestConfigMode, NetCommandRunner, SystemNetCommandRunner,
    apply_bind, apply_unbind, create_persistent_tap_in_netns, tap_name_for,
};
use dashmap::DashMap;
use dhcp::{DhcpServerConfig, StaticRouteV4, parse_mac, spawn_dhcp_server};
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use nix::sched::{CloneFlags, unshare};
use sha2::Digest;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use tugboat_cni_operator::{
    AttachedCniState, CniPodArgs, CniSuccessResult, Error as CniError, NormalizedConflist,
    PortMapping, RuntimeConfig, TugboatCniOperator, load_ship_states, remove_state,
    save_state_atomic,
};
use tugboat_resources::cni::{NetworkConfigSource, bridge_spec_to_conflist, network_config_source};
use tugboat_resources::manifests::core::v1::{NetworkClassSpec, ShipIp};
use tugboat_vm_runtime_interface::run::{VmExecUser, VmNetworkConfig};

#[derive(Clone)]
pub(crate) struct CniWrapper {
    operator: TugboatCniOperator,
    runner: Arc<dyn NetCommandRunner>,
    dhcp_tasks: Arc<DashMap<(String, String), CancellationToken>>,
}

#[derive(Debug, Clone)]
pub(crate) struct NetworkClassInfo {
    pub name: String,
    pub namespace: Option<String>,
    pub spec: NetworkClassSpec,
}

#[derive(Debug, Clone)]
pub(crate) struct PlannedNetworkConfig {
    pub bridge: String,
    pub info: NetworkClassInfo,
    pub vm: VmNetworkConfig,
}

impl CniWrapper {
    pub(crate) fn new(operator: TugboatCniOperator) -> Self {
        Self {
            operator,
            runner: Arc::new(SystemNetCommandRunner),
            dhcp_tasks: Arc::new(DashMap::new()),
        }
    }

    pub(crate) fn netns_dir(&self) -> PathBuf {
        self.operator.netns_dir().clone()
    }

    pub(crate) fn load_ship_states(
        &self,
        ship_id: &str,
    ) -> Result<Vec<AttachedCniState>, CniError> {
        load_ship_states(self.operator.state_dir(), ship_id)
    }

    /// Ensure the bind-mounted network namespace exists for `ship_id`.
    /// Uses parent-side `MS_BIND` via a dedicated thread so the Tokio runtime's
    /// network namespace is never altered.
    pub(crate) fn ensure_netns(&self, ship_id: &str) -> Result<PathBuf, CniError> {
        let dir = self.operator.netns_dir().clone();
        fs::create_dir_all(&dir)?;
        let netns_path = dir.join(ship_id);

        if is_path_mounted(&netns_path) {
            debug!("Reusing existing mounted netns '{}'", netns_path.display());
            return Ok(netns_path);
        }

        if netns_path.exists() || netns_path.symlink_metadata().is_ok() {
            warn!(
                "Removing stale unmounted netns file '{}'",
                netns_path.display()
            );
            fs::remove_file(&netns_path)?;
        }

        File::options()
            .write(true)
            .create_new(true)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(&netns_path)?;

        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<nix::libc::pid_t, CniError>>(1);
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let path_for_parent = netns_path.clone();

        let child = std::thread::spawn(move || {
            if let Err(e) = unshare(CloneFlags::CLONE_NEWNET) {
                let _ = tx.send(Err(CniError::Io(std::io::Error::from_raw_os_error(
                    e as i32,
                ))));
                return;
            }
            // SAFETY: `syscall(SYS_gettid)` returns the calling thread's kernel TID.
            let tid = unsafe { nix::libc::syscall(nix::libc::SYS_gettid) } as nix::libc::pid_t;
            let _ = tx.send(Ok(tid));
            let _ = done_rx.recv();
        });

        let bind_res = (|| -> Result<(), CniError> {
            let tid = rx.recv().map_err(|_| {
                CniError::InvalidConfiguration("netns creator thread exited early".to_string())
            })??;
            let src = format!("/proc/{}/task/{tid}/ns/net", std::process::id());
            mount(
                Some(src.as_str()),
                path_for_parent.as_path(),
                Option::<&Path>::None,
                MsFlags::MS_BIND,
                Option::<&Path>::None,
            )
            .map_err(|e| CniError::Io(std::io::Error::from_raw_os_error(e as i32)))?;
            Ok(())
        })();

        let _ = done_tx.send(());
        let _ = child.join();

        if bind_res.is_err() {
            let _ = fs::remove_file(&netns_path);
        }
        bind_res?;
        info!("Created bind-mounted netns '{}'", netns_path.display());
        Ok(netns_path)
    }

    pub(crate) fn create_network_configs(
        &self,
        ship_id: &str,
        network_classes: Vec<NetworkClassInfo>,
    ) -> Vec<PlannedNetworkConfig> {
        self.create_network_configs_from_index(ship_id, 0, network_classes)
    }

    pub(crate) fn create_network_configs_from_index(
        &self,
        ship_id: &str,
        start_index: usize,
        network_classes: Vec<NetworkClassInfo>,
    ) -> Vec<PlannedNetworkConfig> {
        debug!("Create network configuration plans for '{ship_id}'");
        let mut planned = Vec::new();
        for (offset, network_class) in network_classes.into_iter().enumerate() {
            let iface_name = format!("eth{}", start_index + offset);
            planned.push(Self::plan_single(ship_id, iface_name, network_class));
        }
        planned
    }

    /// Allocate the least-unused `ethN` names based on persisted state, preventing
    /// index collisions or renumbering after hotplug removal + re-addition.
    pub(crate) fn create_network_configs_for_hotplug(
        &self,
        ship_id: &str,
        network_classes: Vec<NetworkClassInfo>,
    ) -> Vec<PlannedNetworkConfig> {
        let mut used: BTreeSet<usize> = self
            .load_ship_states(ship_id)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|s| s.ifname.strip_prefix("eth")?.parse::<usize>().ok())
            .collect();

        let mut planned = Vec::new();
        let mut next = 0usize;
        for network_class in network_classes {
            while used.contains(&next) {
                next += 1;
            }
            used.insert(next);
            let iface_name = format!("eth{next}");
            planned.push(Self::plan_single(ship_id, iface_name, network_class));
            next += 1;
        }
        planned
    }

    fn plan_single(
        ship_id: &str,
        iface_name: String,
        network_class: NetworkClassInfo,
    ) -> PlannedNetworkConfig {
        let bridge = create_bridge_name(&network_class.namespace, &network_class.name);
        let mac = mac_address(&network_class.namespace, &network_class.name, ship_id);
        let mtu = network_class
            .spec
            .binding
            .as_ref()
            .and_then(|b| b.mtu)
            .or_else(|| network_class.spec.bridge.as_ref().and_then(|b| b.mtu))
            .and_then(|m| u16::try_from(m).ok());
        PlannedNetworkConfig {
            bridge,
            info: network_class,
            vm: VmNetworkConfig {
                iface_name,
                mac_address: mac,
                mtu,
            },
        }
    }

    pub(crate) async fn add(
        &self,
        ship_id: &str,
        ship_name: &str,
        namespace: &str,
        configs: Vec<PlannedNetworkConfig>,
        owner: &VmExecUser,
    ) -> Result<(Vec<VmNetworkConfig>, Vec<ShipIp>), CniError> {
        self.ensure_netns(ship_id)?;
        let pod_args = CniPodArgs {
            namespace: namespace.to_string(),
            name: ship_name.to_string(),
            infra_container_id: ship_id.to_string(),
            uid: ship_id.to_string(),
            extra: BTreeMap::new(),
        };
        let lo = NormalizedConflist::loopback();
        self.operator
            .add_chain(ship_id, "lo", &lo, &pod_args, None)
            .await?;

        let mut applied_vms = Vec::new();
        let mut applied_ips = Vec::new();
        let mut attached_ifnames = Vec::new();

        for config in configs {
            let cni_ifname = config.vm.iface_name.clone();
            match self
                .add_single(ship_id, ship_name, namespace, config, owner)
                .await
            {
                Ok((vm, ship_ip)) => {
                    attached_ifnames.push(cni_ifname);
                    applied_vms.push(vm);
                    if let Some(ip) = ship_ip {
                        applied_ips.push(ip);
                    }
                }
                Err(err) => {
                    for ifname in attached_ifnames.into_iter().rev() {
                        let _ = self.del_single_by_ifname(ship_id, &ifname).await;
                    }
                    let _ = self
                        .operator
                        .del_chain(ship_id, "lo", &lo, None, &pod_args, None)
                        .await;
                    return Err(err);
                }
            }
        }
        Ok((applied_vms, applied_ips))
    }

    pub(crate) async fn add_single(
        &self,
        ship_id: &str,
        ship_name: &str,
        namespace: &str,
        config: PlannedNetworkConfig,
        owner: &VmExecUser,
    ) -> Result<(VmNetworkConfig, Option<ShipIp>), CniError> {
        let conflist = self.resolve_conflist(&config)?;
        let binding = config.info.spec.binding.as_ref();
        let mode = BindingMode::parse(binding.and_then(|b| b.mode.as_deref()))?;
        let guest_mode =
            GuestConfigMode::parse(binding.and_then(|b| b.guest_config_mode.as_deref()))?;

        let primary_plugin_type = conflist
            .plugins
            .first()
            .and_then(|p| p.get("type"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let ipvlan_mode = conflist
            .plugins
            .first()
            .and_then(|p| p.get("mode"))
            .and_then(serde_json::Value::as_str)
            .map(ToString::to_string);

        binder::validate_binding_compatibility(mode, &primary_plugin_type, ipvlan_mode.as_deref())?;

        let mut extra = BTreeMap::new();
        for (k, v) in &config.info.spec.cni_args {
            extra.insert(k.clone(), v.clone());
        }
        let pod_args = CniPodArgs {
            namespace: namespace.to_string(),
            name: ship_name.to_string(),
            infra_container_id: ship_id.to_string(),
            uid: ship_id.to_string(),
            extra,
        };

        let port_mappings: Vec<PortMapping> = config
            .info
            .spec
            .port_mappings
            .iter()
            .filter_map(|pm| {
                Some(PortMapping {
                    host_port: u16::try_from(pm.host_port).ok()?,
                    container_port: u16::try_from(pm.container_port).ok()?,
                    protocol: pm.protocol.clone(),
                    host_ip: pm.host_ip.clone(),
                })
            })
            .collect();
        let runtime_config = Some(RuntimeConfig {
            port_mappings,
            mac: Some(config.vm.mac_address.clone()),
            ..Default::default()
        });

        let (raw_result, result) = self
            .operator
            .add_chain(
                ship_id,
                &config.vm.iface_name,
                &conflist,
                &pod_args,
                runtime_config.as_ref(),
            )
            .await?;

        let real_mac = result
            .sandbox_interface(&config.vm.iface_name)
            .map(|i| i.mac.trim())
            .filter(|m| !m.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| config.vm.mac_address.clone());
        let real_mtu = result
            .sandbox_interface(&config.vm.iface_name)
            .and_then(|i| i.mtu)
            .or(config.vm.mtu);

        let netns_path = self.operator.netns_path_for(ship_id);
        let tap_name = tap_name_for(&config.vm.iface_name);
        let bind_req = BindRequest {
            ship_id: ship_id.to_string(),
            netns_path: netns_path.to_string_lossy().to_string(),
            ifname: config.vm.iface_name.clone(),
            tap_name: tap_name.clone(),
            mtu: real_mtu,
            mode,
            guest_config_mode: guest_mode,
            masquerade_cidr: binding.and_then(|b| b.masquerade_cidr.clone()),
            port_mappings: runtime_config
                .as_ref()
                .map(|r| r.port_mappings.clone())
                .unwrap_or_default(),
            primary_plugin_type,
            ipvlan_mode,
        };

        if mode != BindingMode::Macvtap
            && let Err(err) = create_persistent_tap_in_netns(&netns_path, &tap_name, owner)
        {
            let _ = self
                .operator
                .del_chain(
                    ship_id,
                    &config.vm.iface_name,
                    &conflist,
                    Some(&raw_result),
                    &pod_args,
                    runtime_config.as_ref(),
                )
                .await;
            return Err(err);
        }

        if let Err(err) = apply_bind(self.runner.as_ref(), &bind_req).await {
            let _ = apply_unbind(
                self.runner.as_ref(),
                ship_id,
                &bind_req.netns_path,
                &bind_req.ifname,
                &bind_req.tap_name,
                bind_req.mode,
            )
            .await;
            let _ = self
                .operator
                .del_chain(
                    ship_id,
                    &config.vm.iface_name,
                    &conflist,
                    Some(&raw_result),
                    &pod_args,
                    runtime_config.as_ref(),
                )
                .await;
            return Err(err);
        }

        let state = AttachedCniState {
            ship_id: ship_id.to_string(),
            ifname: config.vm.iface_name.clone(),
            tap_name: tap_name.clone(),
            mac_address: real_mac.clone(),
            mtu: real_mtu,
            binding_mode: mode.as_str().to_string(),
            guest_config_mode: guest_mode.as_str().to_string(),
            conflist,
            raw_result,
            result: result.clone(),
            pod_namespace: namespace.to_string(),
            pod_name: ship_name.to_string(),
            extra_args: pod_args.extra,
            runtime_config,
            network_key: network_class_key(&config.info),
            masquerade_cidr: bind_req.masquerade_cidr.clone(),
        };
        if let Err(err) = save_state_atomic(self.operator.state_dir(), &state) {
            let _ = apply_unbind(
                self.runner.as_ref(),
                ship_id,
                &bind_req.netns_path,
                &bind_req.ifname,
                &bind_req.tap_name,
                bind_req.mode,
            )
            .await;
            let _ = self
                .operator
                .del_chain(
                    ship_id,
                    &state.ifname,
                    &state.conflist,
                    Some(&state.raw_result),
                    &CniPodArgs {
                        namespace: state.pod_namespace.clone(),
                        name: state.pod_name.clone(),
                        infra_container_id: ship_id.to_string(),
                        uid: ship_id.to_string(),
                        extra: state.extra_args.clone(),
                    },
                    state.runtime_config.as_ref(),
                )
                .await;
            return Err(err);
        }

        if guest_mode == GuestConfigMode::Dhcp
            && mode != BindingMode::Macvtap
            && let Some(dhcp_cfg) = build_dhcp_config(&netns_path, &state)
            && let Err(err) = self.start_dhcp_task(ship_id, &state.ifname, dhcp_cfg)
        {
            let _ = apply_unbind(
                self.runner.as_ref(),
                ship_id,
                &bind_req.netns_path,
                &bind_req.ifname,
                &bind_req.tap_name,
                bind_req.mode,
            )
            .await;
            let _ = self
                .operator
                .del_chain(
                    ship_id,
                    &state.ifname,
                    &state.conflist,
                    Some(&state.raw_result),
                    &CniPodArgs {
                        namespace: state.pod_namespace.clone(),
                        name: state.pod_name.clone(),
                        infra_container_id: ship_id.to_string(),
                        uid: ship_id.to_string(),
                        extra: state.extra_args.clone(),
                    },
                    state.runtime_config.as_ref(),
                )
                .await;
            let _ = remove_state(self.operator.state_dir(), ship_id, &state.ifname);
            return Err(err);
        }

        let ship_ip = ship_ip_from_result(&config.vm.iface_name, &result);
        let vm_iface = if mode == BindingMode::Macvtap {
            config.vm.iface_name
        } else {
            tap_name
        };
        let vm = VmNetworkConfig {
            iface_name: vm_iface,
            mac_address: real_mac,
            mtu: real_mtu,
        };
        Ok((vm, ship_ip))
    }

    pub(crate) async fn del_all_for_ship(&self, ship_id: &str) -> Result<(), CniError> {
        let states = self.load_ship_states(ship_id)?;
        let mut errors = Vec::new();
        let netns_path = self.operator.netns_path_for(ship_id);
        let netns_str = netns_path.to_string_lossy().to_string();

        for state in states.into_iter().rev() {
            if let Err(err) = self.del_state(ship_id, &netns_str, state).await {
                errors.push(err.to_string());
            }
        }

        let lo = NormalizedConflist::loopback();
        let pod_args = CniPodArgs {
            infra_container_id: ship_id.to_string(),
            uid: ship_id.to_string(),
            ..Default::default()
        };
        if let Err(err) = self
            .operator
            .del_chain(ship_id, "lo", &lo, None, &pod_args, None)
            .await
            && !err.is_container_unknown()
        {
            warn!("Failed to delete loopback for ship '{ship_id}': {err}");
        }

        if let Err(err) = cleanup_netns(&netns_path) {
            warn!(
                "Failed to cleanup netns '{}' for ship '{ship_id}': {err}",
                netns_path.display()
            );
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(CniError::InvalidConfiguration(format!(
                "CNI delete completed with failures: {}",
                errors.join("; ")
            )))
        }
    }

    pub(crate) async fn del_single_by_ifname(
        &self,
        ship_id: &str,
        ifname: &str,
    ) -> Result<(), CniError> {
        let states = self.load_ship_states(ship_id)?;
        let Some(state) = states.into_iter().find(|s| s.ifname == ifname) else {
            return Ok(());
        };
        let netns_str = self
            .operator
            .netns_path_for(ship_id)
            .to_string_lossy()
            .to_string();
        self.del_state(ship_id, &netns_str, state).await
    }

    async fn del_state(
        &self,
        ship_id: &str,
        netns_str: &str,
        state: AttachedCniState,
    ) -> Result<(), CniError> {
        self.stop_dhcp_task(ship_id, &state.ifname);
        let mode = BindingMode::parse(Some(&state.binding_mode)).unwrap_or(BindingMode::TcRedirect);
        apply_unbind(
            self.runner.as_ref(),
            ship_id,
            netns_str,
            &state.ifname,
            &state.tap_name,
            mode,
        )
        .await;

        let pod_args = CniPodArgs {
            namespace: state.pod_namespace,
            name: state.pod_name,
            infra_container_id: ship_id.to_string(),
            uid: ship_id.to_string(),
            extra: state.extra_args,
        };
        let del_res = self
            .operator
            .del_chain(
                ship_id,
                &state.ifname,
                &state.conflist,
                Some(&state.raw_result),
                &pod_args,
                state.runtime_config.as_ref(),
            )
            .await;
        if let Err(err) = del_res {
            if err.is_container_unknown() {
                debug!(
                    "Ignoring CNI container-unknown error on DEL for ship '{}' {}",
                    ship_id, state.ifname
                );
            } else {
                warn!(
                    "CNI DEL failed for ship '{}' {}: {err}",
                    ship_id, state.ifname
                );
                return Err(err);
            }
        }
        remove_state(self.operator.state_dir(), ship_id, &state.ifname)?;
        Ok(())
    }

    /// Restore built-in DHCP/RA responder tasks after an agent restart.
    pub(crate) fn restore_dhcp_for_existing_ship(&self, ship_id: &str) {
        let states = match self.load_ship_states(ship_id) {
            Ok(s) => s,
            Err(err) => {
                warn!("Failed to load CNI state for existing ship '{ship_id}': {err}");
                return;
            }
        };
        let netns_path = self.operator.netns_path_for(ship_id);
        if !netns_path.exists() {
            return;
        }
        for state in states {
            let mode =
                BindingMode::parse(Some(&state.binding_mode)).unwrap_or(BindingMode::TcRedirect);
            let guest_mode = GuestConfigMode::parse(Some(&state.guest_config_mode))
                .unwrap_or(GuestConfigMode::Dhcp);
            if guest_mode == GuestConfigMode::Dhcp
                && mode != BindingMode::Macvtap
                && let Some(cfg) = build_dhcp_config(&netns_path, &state)
                && let Err(err) = self.start_dhcp_task(ship_id, &state.ifname, cfg)
            {
                warn!(
                    "Failed to restore DHCP/RA task for ship '{ship_id}' {}: {err}",
                    state.ifname
                );
            }
        }
    }

    fn start_dhcp_task(
        &self,
        ship_id: &str,
        ifname: &str,
        cfg: DhcpServerConfig,
    ) -> Result<(), CniError> {
        let key = (ship_id.to_string(), ifname.to_string());
        let cancel = CancellationToken::new();
        if let Some(prev) = self.dhcp_tasks.insert(key, cancel.clone()) {
            prev.cancel();
        }
        spawn_dhcp_server(cfg, cancel)
    }

    fn stop_dhcp_task(&self, ship_id: &str, ifname: &str) {
        if let Some((_, cancel)) = self
            .dhcp_tasks
            .remove(&(ship_id.to_string(), ifname.to_string()))
        {
            cancel.cancel();
        }
    }

    fn resolve_conflist(
        &self,
        config: &PlannedNetworkConfig,
    ) -> Result<NormalizedConflist, CniError> {
        let source = network_config_source(&config.info.spec).ok_or_else(|| {
            CniError::InvalidConfiguration(format!(
                "NetworkClass '{}' must specify exactly one of cniConfig, existingNetwork, or bridge",
                network_class_identifier(&config.info)
            ))
        })?;
        match source {
            NetworkConfigSource::RawJson(raw) => NormalizedConflist::from_json_str(raw),
            NetworkConfigSource::ExistingNetwork(target) => self.operator.resolve_existing(target),
            NetworkConfigSource::Bridge(spec) => {
                // Use the namespace-hashed bridge name as the CNI network name so
                // host-local IPAM state never collides across namespaces.
                let value = bridge_spec_to_conflist(&config.bridge, &config.bridge, spec);
                NormalizedConflist::from_json_value(value)
            }
        }
    }
}

fn build_dhcp_config(netns_path: &Path, state: &AttachedCniState) -> Option<DhcpServerConfig> {
    let client_mac = parse_mac(&state.mac_address)?;

    if state.binding_mode == "Masquerade" {
        let (gw_ip, guest_ip, prefix_len) =
            binder::parse_masquerade_ips(state.masquerade_cidr.as_deref()).ok()?;
        let dns_servers: Vec<Ipv4Addr> = state
            .result
            .dns
            .nameservers
            .iter()
            .filter_map(|ns| ns.parse::<Ipv4Addr>().ok())
            .collect();
        return Some(DhcpServerConfig {
            netns_path: netns_path.to_string_lossy().to_string(),
            tap_name: state.tap_name.clone(),
            server_mac: [0x02, 0x00, 0x5e, 0x10, 0x00, 0x01],
            server_ip: gw_ip,
            client_mac,
            client_ip: Some(guest_ip),
            prefix_len,
            gateway: Some(gw_ip),
            routes: Vec::new(),
            dns_servers,
            domain: (!state.result.dns.domain.is_empty()).then(|| state.result.dns.domain.clone()),
            search_domains: state.result.dns.search.clone(),
            mtu: state.mtu,
            lease_secs: 86400,
            ipv6_prefix: None,
            ipv6_dns_servers: Vec::new(),
        });
    }

    let v4 = state.result.ipv4();
    let v6 = state.result.ipv6();
    if v4.is_none() && v6.is_none() {
        return None;
    }

    let (client_ip, prefix_len, gateway, server_ip, mut routes) = if let Some(ip4) = v4 {
        let addr = match ip4.ip_addr()? {
            IpAddr::V4(a) => a,
            IpAddr::V6(_) => return None,
        };
        let prefix = ip4.prefix_len().unwrap_or(24);
        let gw = ip4
            .gateway
            .as_deref()
            .and_then(|g| g.parse::<Ipv4Addr>().ok());
        let server_ip = gw.unwrap_or(Ipv4Addr::new(169, 254, 1, 1));
        let mut routes = Vec::new();
        if prefix == 32
            && let Some(g) = gw
        {
            routes.push(StaticRouteV4 {
                dst: g,
                prefix_len: 32,
                gateway: Ipv4Addr::UNSPECIFIED,
            });
            routes.push(StaticRouteV4 {
                dst: Ipv4Addr::UNSPECIFIED,
                prefix_len: 0,
                gateway: g,
            });
        }
        (Some(addr), prefix, gw, server_ip, routes)
    } else {
        (None, 24, None, Ipv4Addr::new(169, 254, 1, 1), Vec::new())
    };

    for route in &state.result.routes {
        if let Some((dst_str, prefix_str)) = route.dst.split_once('/')
            && let (Ok(dst), Ok(prefix)) = (dst_str.parse::<Ipv4Addr>(), prefix_str.parse::<u8>())
            && let Some(gw) = route
                .gw
                .as_deref()
                .and_then(|g| g.parse::<Ipv4Addr>().ok())
                .or(gateway)
        {
            routes.push(StaticRouteV4 {
                dst,
                prefix_len: prefix,
                gateway: gw,
            });
        }
    }
    // RFC 3442: clients MUST ignore Option 3 when Option 121 is present, so synthesize
    // a default route inside Option 121 whenever custom routes are present without 0.0.0.0/0.
    if !routes.is_empty()
        && let Some(gw) = gateway
        && !routes
            .iter()
            .any(|r| r.dst == Ipv4Addr::UNSPECIFIED && r.prefix_len == 0)
    {
        routes.push(StaticRouteV4 {
            dst: Ipv4Addr::UNSPECIFIED,
            prefix_len: 0,
            gateway: gw,
        });
    }
    // Deduplicate routes by (dst, prefix_len) preserving first occurrence (e.g. /32 + CNI 0.0.0.0/0).
    let mut seen_routes = std::collections::HashSet::new();
    routes.retain(|r| seen_routes.insert((r.dst, r.prefix_len)));

    let dns_servers: Vec<Ipv4Addr> = state
        .result
        .dns
        .nameservers
        .iter()
        .filter_map(|ns| ns.parse::<Ipv4Addr>().ok())
        .collect();
    let ipv6_dns_servers: Vec<Ipv6Addr> = state
        .result
        .dns
        .nameservers
        .iter()
        .filter_map(|ns| ns.parse::<Ipv6Addr>().ok())
        .collect();
    let ipv6_prefix = v6.and_then(|ip6| match ip6.ip_addr()? {
        IpAddr::V6(addr) => Some((addr, ip6.prefix_len().unwrap_or(64))),
        IpAddr::V4(_) => None,
    });

    Some(DhcpServerConfig {
        netns_path: netns_path.to_string_lossy().to_string(),
        tap_name: state.tap_name.clone(),
        server_mac: [0x02, 0x00, 0x5e, 0x10, 0x00, 0x01],
        server_ip,
        client_mac,
        client_ip,
        prefix_len,
        gateway,
        routes,
        dns_servers,
        domain: (!state.result.dns.domain.is_empty()).then(|| state.result.dns.domain.clone()),
        search_domains: state.result.dns.search.clone(),
        mtu: state.mtu,
        lease_secs: 86400,
        ipv6_prefix,
        ipv6_dns_servers,
    })
}

fn ship_ip_from_result(ifname: &str, result: &CniSuccessResult) -> Option<ShipIp> {
    let ipv4 = result
        .ipv4()
        .and_then(|ip| ip.ip_addr().map(|a| a.to_string()));
    let ipv6 = result
        .ipv6()
        .and_then(|ip| ip.ip_addr().map(|a| a.to_string()));
    (ipv4.is_some() || ipv6.is_some()).then(|| ShipIp {
        nic: ifname.to_string(),
        ipv4,
        ipv6,
    })
}

fn is_path_mounted(target: &Path) -> bool {
    tugboat_runtime_common::pre::is_path_mounted(target)
}

fn cleanup_netns(path: &Path) -> Result<(), CniError> {
    if is_path_mounted(path)
        && let Err(e) = umount2(path, MntFlags::empty())
    {
        warn!(
            "Normal umount2 failed for netns '{}': {e}; falling back to MNT_DETACH",
            path.display()
        );
        umount2(path, MntFlags::MNT_DETACH)
            .map_err(|e| CniError::Io(std::io::Error::from_raw_os_error(e as i32)))?;
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(CniError::Io(err)),
    }
}

fn network_class_identifier(info: &NetworkClassInfo) -> String {
    match &info.namespace {
        Some(namespace) => format!("{namespace}/{}", info.name),
        None => info.name.clone(),
    }
}

pub(crate) fn network_class_key(info: &NetworkClassInfo) -> String {
    let kind = if info.namespace.is_some() {
        "NetworkClass"
    } else {
        "ClusterNetworkClass"
    };
    format!("core|{kind}|{}", info.name)
}

fn mac_address(namespace: &Option<String>, name: &str, ship_id: &str) -> String {
    let ident = match &namespace {
        Some(ns) => format!("NetworkClass/{ns}/{name}/{ship_id}"),
        None => format!("ClusterNetworkClass/{name}/{ship_id}"),
    };
    let digest = sha2::Sha256::digest(ident.as_bytes());
    format!(
        "52:54:00:{:02x}:{:02x}:{:02x}",
        digest[0], digest[1], digest[2]
    )
}

fn create_bridge_name(namespace: &Option<String>, name: &str) -> String {
    let (prefix, ident) = match &namespace {
        Some(ns) => ("ns", format!("NetworkClass/{ns}/{}", name)),
        None => ("cl", format!("ClusterNetworkClass/{}", name)),
    };
    let digest = sha2::Sha256::digest(ident.as_bytes());
    let digest = digest
        .into_iter()
        .map(|byte| format!("{:02x}", byte))
        .collect::<String>();
    format!("br-{}-{}", prefix, &digest[..8])
}

#[cfg(test)]
mod tests {
    use super::*;
    use tugboat_resources::manifests::core::v1::BridgeNetworkSpec;

    #[test]
    fn bridge_name_fits_linux_ifname_limit() {
        let ns = create_bridge_name(&Some("ns".to_string()), "test");
        assert!(ns.len() < 15);
        assert_eq!(ns, "br-ns-8ead8051");

        let cl = create_bridge_name(&None, "test");
        assert!(cl.len() < 15);
        assert_eq!(cl, "br-cl-d5b95190");
    }

    #[test]
    fn resolves_bridge_spec_into_conflist() {
        let wrapper = CniWrapper::new(TugboatCniOperator::new(
            toml::from_str(
                r#"
[location]
bin = "/tmp"
config = "/tmp"
netns = "/tmp"
"#,
            )
            .unwrap(),
        ));
        let plan = PlannedNetworkConfig {
            bridge: "br-test".to_string(),
            info: NetworkClassInfo {
                name: "net1".to_string(),
                namespace: Some("default".to_string()),
                spec: NetworkClassSpec {
                    bridge: Some(BridgeNetworkSpec {
                        subnet: "10.42.0.0/24".to_string(),
                        port_mappings: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            },
            vm: VmNetworkConfig {
                iface_name: "eth0".to_string(),
                mac_address: "52:54:00:aa:bb:cc".to_string(),
                mtu: Some(1450),
            },
        };
        let conflist = wrapper.resolve_conflist(&plan).unwrap();
        assert_eq!(conflist.plugins.len(), 2);
        assert_eq!(
            conflist.required_plugins().unwrap(),
            vec!["bridge", "host-local", "portmap"]
        );
    }

    #[test]
    fn hotplug_ifname_allocation_reuses_least_unused_index() {
        let dir = tempfile::tempdir().unwrap();
        let cfg: tugboat_cni_operator::CniOperatorConfig = toml::from_str(&format!(
            r#"
state_dir = "{}"
[location]
bin = "{}"
config = "{}"
netns = "{}"
"#,
            dir.path().join("state").display(),
            dir.path().display(),
            dir.path().display(),
            dir.path().display(),
        ))
        .unwrap();
        let wrapper = CniWrapper::new(TugboatCniOperator::new(cfg));

        let conflist = NormalizedConflist::loopback();
        for ifname in ["eth0", "eth2"] {
            save_state_atomic(
                wrapper.operator.state_dir(),
                &AttachedCniState {
                    ship_id: "ship-1".to_string(),
                    ifname: ifname.to_string(),
                    tap_name: tap_name_for(ifname),
                    mac_address: "52:54:00:00:00:01".to_string(),
                    mtu: None,
                    binding_mode: "TcRedirect".to_string(),
                    guest_config_mode: "Dhcp".to_string(),
                    conflist: conflist.clone(),
                    raw_result: serde_json::json!({}),
                    result: CniSuccessResult::default(),
                    pod_namespace: "default".to_string(),
                    pod_name: "s1".to_string(),
                    extra_args: BTreeMap::new(),
                    runtime_config: None,
                    network_key: String::new(),
                    masquerade_cidr: None,
                },
            )
            .unwrap();
        }

        let nc = NetworkClassInfo {
            name: "extra".to_string(),
            namespace: Some("default".to_string()),
            spec: NetworkClassSpec::default(),
        };
        let plans = wrapper.create_network_configs_for_hotplug("ship-1", vec![nc.clone(), nc]);
        assert_eq!(plans[0].vm.iface_name, "eth1");
        assert_eq!(plans[1].vm.iface_name, "eth3");
    }

    #[test]
    fn build_dhcp_config_deduplicates_default_route_for_slash32() {
        let state = AttachedCniState {
            ship_id: "ship-1".to_string(),
            ifname: "eth0".to_string(),
            tap_name: "tap-0".to_string(),
            mac_address: "52:54:00:01:02:03".to_string(),
            mtu: Some(1450),
            binding_mode: "TcRedirect".to_string(),
            guest_config_mode: "Dhcp".to_string(),
            conflist: NormalizedConflist::loopback(),
            raw_result: serde_json::json!({}),
            result: CniSuccessResult {
                ips: vec![tugboat_cni_operator::CniIpConfig {
                    address: "10.42.0.5/32".to_string(),
                    gateway: Some("169.254.1.1".to_string()),
                    ..Default::default()
                }],
                routes: vec![tugboat_cni_operator::CniRoute {
                    dst: "0.0.0.0/0".to_string(),
                    gw: Some("169.254.1.1".to_string()),
                    mtu: None,
                }],
                ..Default::default()
            },
            pod_namespace: "default".to_string(),
            pod_name: "s1".to_string(),
            extra_args: BTreeMap::new(),
            runtime_config: None,
            network_key: String::new(),
            masquerade_cidr: None,
        };
        let cfg = build_dhcp_config(Path::new("/var/run/netns/ship-1"), &state).unwrap();
        let default_count = cfg
            .routes
            .iter()
            .filter(|r| r.dst == Ipv4Addr::UNSPECIFIED && r.prefix_len == 0)
            .count();
        assert_eq!(default_count, 1);
    }
}
