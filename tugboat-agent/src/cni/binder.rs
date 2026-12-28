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

use std::fs::File;
use std::net::Ipv4Addr;
use std::os::unix::io::{AsRawFd, OwnedFd};
use std::path::Path;
use tokio::process::Command;
use tracing::{debug, warn};
use tugboat_cni_operator::{Error as CniError, PortMapping};
use tugboat_vm_runtime_interface::run::VmExecUser;

// Linux tun/tap ioctl request numbers (<linux/if_tun.h>).
const TUNSETIFF: nix::libc::c_ulong = 0x4004_54ca;
const TUNSETPERSIST: nix::libc::c_ulong = 0x4004_54cb;
const TUNSETOWNER: nix::libc::c_ulong = 0x4004_54cc;
const TUNSETGROUP: nix::libc::c_ulong = 0x4004_54ce;
const IFF_TAP: nix::libc::c_short = 0x0002;
const IFF_NO_PI: nix::libc::c_short = 0x1000;
const IFF_VNET_HDR: nix::libc::c_short = 0x4000;
const IFNAMSIZ: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum BindingMode {
    #[default]
    TcRedirect,
    Bridge,
    Masquerade,
    Macvtap,
}

impl BindingMode {
    pub(crate) fn parse(raw: Option<&str>) -> Result<Self, CniError> {
        match raw.map(str::trim).unwrap_or("") {
            "" | "TcRedirect" | "tc-redirect" | "tcredirect" => Ok(Self::TcRedirect),
            "Bridge" | "bridge" => Ok(Self::Bridge),
            "Masquerade" | "masquerade" => Ok(Self::Masquerade),
            "Macvtap" | "macvtap" => Ok(Self::Macvtap),
            other => Err(CniError::InvalidConfiguration(format!(
                "unsupported VM network binding mode '{other}'"
            ))),
        }
    }

    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::TcRedirect => "TcRedirect",
            Self::Bridge => "Bridge",
            Self::Masquerade => "Masquerade",
            Self::Macvtap => "Macvtap",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum GuestConfigMode {
    #[default]
    Dhcp,
    None,
}

impl GuestConfigMode {
    pub(crate) fn parse(raw: Option<&str>) -> Result<Self, CniError> {
        match raw.map(str::trim).unwrap_or("") {
            "" | "Dhcp" | "dhcp" => Ok(Self::Dhcp),
            "None" | "none" => Ok(Self::None),
            other => Err(CniError::InvalidConfiguration(format!(
                "unsupported guestConfigMode '{other}'"
            ))),
        }
    }

    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Dhcp => "Dhcp",
            Self::None => "None",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct BindRequest {
    pub ship_id: String,
    pub netns_path: String,
    pub ifname: String,
    pub tap_name: String,
    pub mtu: Option<u16>,
    pub mode: BindingMode,
    pub guest_config_mode: GuestConfigMode,
    pub masquerade_cidr: Option<String>,
    pub port_mappings: Vec<PortMapping>,
    pub primary_plugin_type: String,
    pub ipvlan_mode: Option<String>,
}

/// Validates an IPv4 CIDR for Masquerade mode (`prefix_len <= 30`) and returns
/// `(gateway_ip, guest_ip, prefix_len)`.
pub(crate) fn parse_masquerade_ips(
    raw: Option<&str>,
) -> Result<(Ipv4Addr, Ipv4Addr, u8), CniError> {
    let cidr = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("10.0.2.0/24");
    let (ip_str, prefix_str) = cidr.split_once('/').ok_or_else(|| {
        CniError::InvalidConfiguration(format!("invalid masquerade CIDR '{cidr}'"))
    })?;
    let ip: Ipv4Addr = ip_str.parse().map_err(|_| {
        CniError::InvalidConfiguration(format!("masquerade CIDR must be IPv4: '{cidr}'"))
    })?;
    let prefix_len: u8 = prefix_str.parse().map_err(|_| {
        CniError::InvalidConfiguration(format!("invalid masquerade CIDR prefix: '{cidr}'"))
    })?;
    if prefix_len > 30 {
        return Err(CniError::InvalidConfiguration(format!(
            "masquerade CIDR '{cidr}' must have prefix length <= 30"
        )));
    }
    let mask = if prefix_len == 0 {
        0
    } else {
        u32::MAX << (32 - prefix_len)
    };
    let network = u32::from(ip) & mask;
    let gw_ip = Ipv4Addr::from(network + 1);
    let guest_ip = Ipv4Addr::from(network + 2);
    Ok((gw_ip, guest_ip, prefix_len))
}

pub(crate) fn tap_name_for(ifname: &str) -> String {
    let suffix = ifname.strip_prefix("eth").unwrap_or(ifname);
    let candidate = format!("tap-{suffix}");
    if candidate.len() <= 15 {
        candidate
    } else {
        candidate[..15].to_string()
    }
}

pub(crate) fn bridge_name_for(ifname: &str) -> String {
    let suffix = ifname.strip_prefix("eth").unwrap_or(ifname);
    let candidate = format!("vbr-{suffix}");
    if candidate.len() <= 15 {
        candidate
    } else {
        candidate[..15].to_string()
    }
}

fn nft_table_name(ship_id: &str, ifname: &str) -> String {
    let short_id: String = ship_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(12)
        .collect();
    let short_if: String = ifname
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(6)
        .collect();
    format!("tugboat_{short_id}_{short_if}")
}

/// Validate that the requested binding mode is compatible with the CNI plugin.
pub(crate) fn validate_binding_compatibility(
    mode: BindingMode,
    primary_plugin_type: &str,
    ipvlan_mode: Option<&str>,
) -> Result<(), CniError> {
    let plugin = primary_plugin_type.trim().to_ascii_lowercase();
    match mode {
        BindingMode::TcRedirect => {
            if plugin == "ipvlan" {
                let ipm = ipvlan_mode
                    .map(str::trim)
                    .unwrap_or("l2")
                    .to_ascii_lowercase();
                if ipm == "l3" || ipm == "l3s" {
                    return Err(CniError::InvalidConfiguration(format!(
                        "TcRedirect binding is incompatible with ipvlan mode '{ipm}' (use Masquerade instead)"
                    )));
                }
            }
            Ok(())
        }
        BindingMode::Bridge => {
            if matches!(plugin.as_str(), "ipvlan" | "macvlan" | "ptp") {
                return Err(CniError::InvalidConfiguration(format!(
                    "Bridge binding only supports L2 veth interfaces; plugin '{plugin}' is incompatible (use TcRedirect or Masquerade)"
                )));
            }
            Ok(())
        }
        BindingMode::Masquerade | BindingMode::Macvtap => Ok(()),
    }
}

/// Generate the netns `ip`/`tc`/`ethtool`/`sysctl`/`nft` command list for binding `ifname` <-> `tap_name`.
pub(crate) fn bind_commands(req: &BindRequest) -> Result<Vec<(String, Vec<String>)>, CniError> {
    validate_binding_compatibility(
        req.mode,
        &req.primary_plugin_type,
        req.ipvlan_mode.as_deref(),
    )?;

    let ns = &req.netns_path;
    let ifname = &req.ifname;
    let tap = &req.tap_name;
    let mut cmds: Vec<(String, Vec<String>)> = Vec::new();

    let netns_cmd = |program: &str, rest: Vec<String>| -> (String, Vec<String>) {
        let mut args = vec!["netns".to_string(), "exec".to_string(), ns.clone()];
        args.push(program.to_string());
        args.extend(rest);
        ("ip".to_string(), args)
    };

    // Note: `ip netns exec` takes a netns *name* under /var/run/netns or via nsenter;
    // using `nsenter --net=<path>` works for any configured `netns_dir`.
    let nsenter_cmd = |program: &str, rest: Vec<String>| -> (String, Vec<String>) {
        let mut args = vec![format!("--net={ns}"), "--".to_string(), program.to_string()];
        args.extend(rest);
        ("nsenter".to_string(), args)
    };
    let _ = netns_cmd;

    // In L2 modes (TcRedirect / Bridge), disable automatic IPv6 link-local generation
    // and flush L3 addresses from the CNI interface so the host kernel does not conflict
    // with the guest VM's IP/ARP/ND. In Masquerade mode `ethN` is the routed L3 uplink.
    if matches!(req.mode, BindingMode::TcRedirect | BindingMode::Bridge) {
        cmds.push(nsenter_cmd(
            "sysctl",
            vec![
                "-w".to_string(),
                format!("net.ipv6.conf.{ifname}.addr_gen_mode=1"),
            ],
        ));
        cmds.push(nsenter_cmd(
            "ip",
            vec![
                "-4".to_string(),
                "addr".to_string(),
                "flush".to_string(),
                "dev".to_string(),
                ifname.clone(),
            ],
        ));
        cmds.push(nsenter_cmd(
            "ip",
            vec![
                "-6".to_string(),
                "addr".to_string(),
                "flush".to_string(),
                "dev".to_string(),
                ifname.clone(),
            ],
        ));
    }

    match req.mode {
        BindingMode::TcRedirect => {
            cmds.push(nsenter_cmd(
                "ip",
                vec![
                    "link".to_string(),
                    "set".to_string(),
                    "dev".to_string(),
                    ifname.clone(),
                    "promisc".to_string(),
                    "on".to_string(),
                ],
            ));
            let mut tap_up = vec![
                "link".to_string(),
                "set".to_string(),
                "dev".to_string(),
                tap.clone(),
            ];
            if let Some(mtu) = req.mtu {
                tap_up.push("mtu".to_string());
                tap_up.push(mtu.to_string());
            }
            tap_up.push("up".to_string());
            cmds.push(nsenter_cmd("ip", tap_up));

            cmds.push(nsenter_cmd(
                "tc",
                vec![
                    "qdisc".to_string(),
                    "replace".to_string(),
                    "dev".to_string(),
                    ifname.clone(),
                    "clsact".to_string(),
                ],
            ));
            cmds.push(nsenter_cmd(
                "tc",
                vec![
                    "qdisc".to_string(),
                    "replace".to_string(),
                    "dev".to_string(),
                    tap.clone(),
                    "clsact".to_string(),
                ],
            ));

            // Allow built-in AF_PACKET DHCPv4 / ICMPv6 RS server on TAP to intercept
            // guest requests before the catch-all mirred redirect when GuestConfigMode::Dhcp.
            // DHCPv6 (UDP 547) is not handled by the built-in server, so let it pass through.
            if req.guest_config_mode == GuestConfigMode::Dhcp {
                cmds.push(nsenter_cmd(
                    "tc",
                    vec![
                        "filter".to_string(),
                        "add".to_string(),
                        "dev".to_string(),
                        tap.clone(),
                        "ingress".to_string(),
                        "protocol".to_string(),
                        "ip".to_string(),
                        "prio".to_string(),
                        "10".to_string(),
                        "flower".to_string(),
                        "ip_proto".to_string(),
                        "udp".to_string(),
                        "dst_port".to_string(),
                        "67".to_string(),
                        "action".to_string(),
                        "pass".to_string(),
                    ],
                ));
                cmds.push(nsenter_cmd(
                    "tc",
                    vec![
                        "filter".to_string(),
                        "add".to_string(),
                        "dev".to_string(),
                        tap.clone(),
                        "ingress".to_string(),
                        "protocol".to_string(),
                        "ipv6".to_string(),
                        "prio".to_string(),
                        "12".to_string(),
                        "flower".to_string(),
                        "ip_proto".to_string(),
                        "icmpv6".to_string(),
                        "type".to_string(),
                        "133".to_string(),
                        "action".to_string(),
                        "pass".to_string(),
                    ],
                ));
            }

            // Bidirectional L2 redirect between CNI interface and TAP.
            cmds.push(nsenter_cmd(
                "tc",
                vec![
                    "filter".to_string(),
                    "add".to_string(),
                    "dev".to_string(),
                    ifname.clone(),
                    "ingress".to_string(),
                    "prio".to_string(),
                    "100".to_string(),
                    "matchall".to_string(),
                    "action".to_string(),
                    "mirred".to_string(),
                    "egress".to_string(),
                    "redirect".to_string(),
                    "dev".to_string(),
                    tap.clone(),
                ],
            ));
            cmds.push(nsenter_cmd(
                "tc",
                vec![
                    "filter".to_string(),
                    "add".to_string(),
                    "dev".to_string(),
                    tap.clone(),
                    "ingress".to_string(),
                    "prio".to_string(),
                    "100".to_string(),
                    "matchall".to_string(),
                    "action".to_string(),
                    "mirred".to_string(),
                    "egress".to_string(),
                    "redirect".to_string(),
                    "dev".to_string(),
                    ifname.clone(),
                ],
            ));
        }
        BindingMode::Bridge => {
            let br = bridge_name_for(ifname);
            cmds.push(nsenter_cmd(
                "ip",
                vec![
                    "link".to_string(),
                    "add".to_string(),
                    "name".to_string(),
                    br.clone(),
                    "type".to_string(),
                    "bridge".to_string(),
                ],
            ));
            cmds.push(nsenter_cmd(
                "ip",
                vec![
                    "link".to_string(),
                    "set".to_string(),
                    "dev".to_string(),
                    ifname.clone(),
                    "master".to_string(),
                    br.clone(),
                ],
            ));
            cmds.push(nsenter_cmd(
                "ip",
                vec![
                    "link".to_string(),
                    "set".to_string(),
                    "dev".to_string(),
                    tap.clone(),
                    "master".to_string(),
                    br.clone(),
                ],
            ));
            let mut tap_up = vec![
                "link".to_string(),
                "set".to_string(),
                "dev".to_string(),
                tap.clone(),
            ];
            if let Some(mtu) = req.mtu {
                tap_up.push("mtu".to_string());
                tap_up.push(mtu.to_string());
            }
            tap_up.push("up".to_string());
            cmds.push(nsenter_cmd("ip", tap_up));
            cmds.push(nsenter_cmd(
                "ip",
                vec![
                    "link".to_string(),
                    "set".to_string(),
                    "dev".to_string(),
                    br,
                    "up".to_string(),
                ],
            ));
        }
        BindingMode::Masquerade => {
            let (gw_ip, guest_ip, prefix_len) =
                parse_masquerade_ips(req.masquerade_cidr.as_deref())?;
            let mask = if prefix_len == 0 {
                0u32
            } else {
                u32::MAX << (32 - prefix_len)
            };
            let net_ip = Ipv4Addr::from(u32::from(gw_ip) & mask);
            let cidr = format!("{net_ip}/{prefix_len}");
            let table = nft_table_name(&req.ship_id, ifname);
            cmds.push(nsenter_cmd(
                "sysctl",
                vec!["-w".to_string(), "net.ipv4.ip_forward=1".to_string()],
            ));
            cmds.push(nsenter_cmd(
                "sysctl",
                vec![
                    "-w".to_string(),
                    "net.ipv6.conf.all.forwarding=1".to_string(),
                ],
            ));
            cmds.push(nsenter_cmd(
                "sysctl",
                vec![
                    "-w".to_string(),
                    "net.ipv4.conf.all.rp_filter=0".to_string(),
                ],
            ));
            cmds.push(nsenter_cmd(
                "ip",
                vec![
                    "addr".to_string(),
                    "replace".to_string(),
                    format!("{gw_ip}/{prefix_len}"),
                    "dev".to_string(),
                    tap.clone(),
                ],
            ));
            let mut tap_up = vec![
                "link".to_string(),
                "set".to_string(),
                "dev".to_string(),
                tap.clone(),
            ];
            if let Some(mtu) = req.mtu {
                tap_up.push("mtu".to_string());
                tap_up.push(mtu.to_string());
            }
            tap_up.push("up".to_string());
            cmds.push(nsenter_cmd("ip", tap_up));
            // Configure NAT/masquerade + TCP MSS clamping via nftables.
            cmds.push(nsenter_cmd(
                "nft",
                vec![
                    "add".to_string(),
                    "table".to_string(),
                    "inet".to_string(),
                    table.clone(),
                ],
            ));
            cmds.push(nsenter_cmd(
                "nft",
                vec![
                    "add".to_string(),
                    "chain".to_string(),
                    "inet".to_string(),
                    table.clone(),
                    "postrouting".to_string(),
                    "{ type nat hook postrouting priority srcnat; policy accept; }".to_string(),
                ],
            ));
            cmds.push(nsenter_cmd(
                "nft",
                vec![
                    "add".to_string(),
                    "rule".to_string(),
                    "inet".to_string(),
                    table.clone(),
                    "postrouting".to_string(),
                    "ip".to_string(),
                    "saddr".to_string(),
                    cidr,
                    "oifname".to_string(),
                    ifname.clone(),
                    "masquerade".to_string(),
                ],
            ));
            cmds.push(nsenter_cmd(
                "nft",
                vec![
                    "add".to_string(),
                    "chain".to_string(),
                    "inet".to_string(),
                    table.clone(),
                    "forward".to_string(),
                    "{ type filter hook forward priority mangle; policy accept; }".to_string(),
                ],
            ));
            cmds.push(nsenter_cmd(
                "nft",
                vec![
                    "add".to_string(),
                    "rule".to_string(),
                    "inet".to_string(),
                    table.clone(),
                    "forward".to_string(),
                    "tcp".to_string(),
                    "flags".to_string(),
                    "&".to_string(),
                    "(syn | rst)".to_string(),
                    "==".to_string(),
                    "syn".to_string(),
                    "tcp".to_string(),
                    "option".to_string(),
                    "maxseg".to_string(),
                    "size".to_string(),
                    "set".to_string(),
                    "rt".to_string(),
                    "mtu".to_string(),
                ],
            ));
            if !req.port_mappings.is_empty() {
                cmds.push(nsenter_cmd(
                    "nft",
                    vec![
                        "add".to_string(),
                        "chain".to_string(),
                        "inet".to_string(),
                        table.clone(),
                        "prerouting".to_string(),
                        "{ type nat hook prerouting priority dstnat; policy accept; }".to_string(),
                    ],
                ));
                for pm in &req.port_mappings {
                    let proto = match pm.protocol.to_ascii_lowercase().as_str() {
                        "udp" => "udp",
                        "sctp" => "sctp",
                        _ => "tcp",
                    };
                    // Inside the ship netns, packets arriving on `ifname` are addressed to the
                    // pod IP rather than the node's `host_ip`, so do not filter on `ip daddr`.
                    let rule = vec![
                        "add".to_string(),
                        "rule".to_string(),
                        "inet".to_string(),
                        table.clone(),
                        "prerouting".to_string(),
                        "iifname".to_string(),
                        ifname.clone(),
                        proto.to_string(),
                        "dport".to_string(),
                        pm.host_port.to_string(),
                        "dnat".to_string(),
                        "ip".to_string(),
                        "to".to_string(),
                        format!("{guest_ip}:{}", pm.container_port),
                    ];
                    cmds.push(nsenter_cmd("nft", rule));
                }
            }
        }
        BindingMode::Macvtap => {
            let mut set_up = vec![
                "link".to_string(),
                "set".to_string(),
                "dev".to_string(),
                ifname.clone(),
            ];
            if let Some(mtu) = req.mtu {
                set_up.push("mtu".to_string());
                set_up.push(mtu.to_string());
            }
            set_up.push("promisc".to_string());
            set_up.push("on".to_string());
            set_up.push("up".to_string());
            cmds.push(nsenter_cmd("ip", set_up));
        }
    }

    Ok(cmds)
}

pub(crate) fn unbind_commands(
    ship_id: &str,
    netns_path: &str,
    ifname: &str,
    tap_name: &str,
    mode: BindingMode,
) -> Vec<(String, Vec<String>)> {
    let nsenter_cmd = |program: &str, rest: Vec<String>| -> (String, Vec<String>) {
        let mut args = vec![
            format!("--net={netns_path}"),
            "--".to_string(),
            program.to_string(),
        ];
        args.extend(rest);
        ("nsenter".to_string(), args)
    };

    let mut cmds = Vec::new();
    match mode {
        BindingMode::TcRedirect => {
            cmds.push(nsenter_cmd(
                "tc",
                vec![
                    "qdisc".to_string(),
                    "del".to_string(),
                    "dev".to_string(),
                    ifname.to_string(),
                    "clsact".to_string(),
                ],
            ));
            cmds.push(nsenter_cmd(
                "tc",
                vec![
                    "qdisc".to_string(),
                    "del".to_string(),
                    "dev".to_string(),
                    tap_name.to_string(),
                    "clsact".to_string(),
                ],
            ));
            cmds.push(nsenter_cmd(
                "ip",
                vec![
                    "link".to_string(),
                    "del".to_string(),
                    "dev".to_string(),
                    tap_name.to_string(),
                ],
            ));
        }
        BindingMode::Bridge => {
            let br = bridge_name_for(ifname);
            cmds.push(nsenter_cmd(
                "ip",
                vec![
                    "link".to_string(),
                    "del".to_string(),
                    "dev".to_string(),
                    tap_name.to_string(),
                ],
            ));
            cmds.push(nsenter_cmd(
                "ip",
                vec!["link".to_string(), "del".to_string(), "dev".to_string(), br],
            ));
        }
        BindingMode::Masquerade => {
            let table = nft_table_name(ship_id, ifname);
            cmds.push(nsenter_cmd(
                "nft",
                vec![
                    "delete".to_string(),
                    "table".to_string(),
                    "inet".to_string(),
                    table,
                ],
            ));
            cmds.push(nsenter_cmd(
                "ip",
                vec![
                    "link".to_string(),
                    "del".to_string(),
                    "dev".to_string(),
                    tap_name.to_string(),
                ],
            ));
        }
        BindingMode::Macvtap => {}
    }
    cmds
}

#[async_trait::async_trait]
pub(crate) trait NetCommandRunner: Send + Sync {
    async fn run(&self, program: &str, args: &[String]) -> Result<String, CniError>;
}

#[derive(Debug, Default, Clone)]
pub(crate) struct SystemNetCommandRunner;

#[async_trait::async_trait]
impl NetCommandRunner for SystemNetCommandRunner {
    async fn run(&self, program: &str, args: &[String]) -> Result<String, CniError> {
        debug!("Executing network command: {} {}", program, args.join(" "));
        let output = Command::new(program).args(args).output().await?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).to_string())
        } else {
            Err(CniError::InvalidConfiguration(format!(
                "command '{} {}' failed ({}): {}",
                program,
                args.join(" "),
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )))
        }
    }
}

/// Create a persistent TAP interface inside `netns_path` on a dedicated OS thread
/// so the Tokio worker thread's network namespace is never modified.
pub(crate) fn create_persistent_tap_in_netns(
    netns_path: &Path,
    tap_name: &str,
    owner: &VmExecUser,
) -> Result<(), CniError> {
    if tap_name.is_empty() || tap_name.len() >= IFNAMSIZ {
        return Err(CniError::InvalidConfiguration(format!(
            "invalid TAP interface name '{tap_name}'"
        )));
    }
    let ns_path = netns_path.to_path_buf();
    let tap = tap_name.to_string();
    let owner = owner.clone();

    std::thread::spawn(move || -> Result<(), CniError> {
        let ns_file = File::open(&ns_path)?;
        nix::sched::setns(&ns_file, nix::sched::CloneFlags::CLONE_NEWNET)
            .map_err(|e| CniError::Io(std::io::Error::from_raw_os_error(e as i32)))?;

        let fd = open_tun_tap(&tap, &owner)?;
        drop(fd);
        Ok(())
    })
    .join()
    .map_err(|_| CniError::InvalidConfiguration("TAP creation thread panicked".to_string()))?
}

#[repr(C)]
struct IfReq {
    ifr_name: [u8; IFNAMSIZ],
    ifr_flags: nix::libc::c_short,
    _pad: [u8; 22],
}

fn open_tun_tap(tap_name: &str, owner: &VmExecUser) -> Result<OwnedFd, CniError> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/net/tun")?;
    let raw_fd = file.as_raw_fd();

    let mut req = IfReq {
        ifr_name: [0u8; IFNAMSIZ],
        ifr_flags: IFF_TAP | IFF_NO_PI | IFF_VNET_HDR,
        _pad: [0u8; 22],
    };
    let bytes = tap_name.as_bytes();
    req.ifr_name[..bytes.len()].copy_from_slice(bytes);

    // SAFETY: `raw_fd` is a valid `/dev/net/tun` descriptor and `req` is properly initialized.
    let rc = unsafe { nix::libc::ioctl(raw_fd, TUNSETIFF, &mut req) };
    if rc < 0 {
        return Err(CniError::Io(std::io::Error::last_os_error()));
    }

    if let Some(uid) = owner.user {
        // SAFETY: `raw_fd` is an open TAP fd; setting owner UID.
        let rc = unsafe { nix::libc::ioctl(raw_fd, TUNSETOWNER, uid as nix::libc::c_int) };
        if rc < 0 {
            return Err(CniError::Io(std::io::Error::last_os_error()));
        }
    }
    if let Some(gid) = owner.group {
        // SAFETY: `raw_fd` is an open TAP fd; setting owner GID.
        let rc = unsafe { nix::libc::ioctl(raw_fd, TUNSETGROUP, gid as nix::libc::c_int) };
        if rc < 0 {
            return Err(CniError::Io(std::io::Error::last_os_error()));
        }
    }

    // Persist the TAP device so QEMU / Cloud Hypervisor can open it by name.
    // SAFETY: `raw_fd` is an open TAP fd; `1` enables persistence.
    let rc = unsafe { nix::libc::ioctl(raw_fd, TUNSETPERSIST, 1 as nix::libc::c_int) };
    if rc < 0 {
        return Err(CniError::Io(std::io::Error::last_os_error()));
    }

    Ok(OwnedFd::from(file))
}

pub(crate) async fn apply_bind(
    runner: &dyn NetCommandRunner,
    req: &BindRequest,
) -> Result<(), CniError> {
    let cmds = bind_commands(req)?;
    for (program, args) in &cmds {
        if let Err(err) = runner.run(program, args).await {
            // Attempt best-effort IPv6 sysctl and IPv6 addr flush tolerance (e.g. ipv6.disable=1);
            // fail closed on IPv4 forwarding, tc, ip -4, and nft binding errors.
            let is_ipv6_sysctl = program == "nsenter"
                && args.iter().any(|a| a == "sysctl")
                && args.iter().any(|a| a.starts_with("net.ipv6."));
            let is_ipv6_flush = program == "nsenter"
                && args
                    .windows(3)
                    .any(|w| w[0] == "-6" && w[1] == "addr" && w[2] == "flush");
            if is_ipv6_sysctl || is_ipv6_flush {
                warn!("Non-fatal warning while binding {}: {err}", req.ifname);
                continue;
            }
            return Err(err);
        }
    }
    Ok(())
}

pub(crate) async fn apply_unbind(
    runner: &dyn NetCommandRunner,
    ship_id: &str,
    netns_path: &str,
    ifname: &str,
    tap_name: &str,
    mode: BindingMode,
) {
    let cmds = unbind_commands(ship_id, netns_path, ifname, tap_name, mode);
    for (program, args) in &cmds {
        if let Err(err) = runner.run(program, args).await {
            warn!(
                "Best-effort unbind command failed for ship '{}' {}: {err}",
                ship_id, ifname
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_req(mode: BindingMode, plugin: &str, ipvlan_mode: Option<&str>) -> BindRequest {
        BindRequest {
            ship_id: "ship-1234".to_string(),
            netns_path: "/var/run/netns/ship-1234".to_string(),
            ifname: "eth0".to_string(),
            tap_name: "tap-0".to_string(),
            mtu: Some(1450),
            mode,
            guest_config_mode: GuestConfigMode::Dhcp,
            masquerade_cidr: Some("10.0.2.0/24".to_string()),
            port_mappings: Vec::new(),
            primary_plugin_type: plugin.to_string(),
            ipvlan_mode: ipvlan_mode.map(ToString::to_string),
        }
    }

    #[test]
    fn tc_redirect_rejects_ipvlan_l3_and_l3s() {
        assert!(bind_commands(&sample_req(BindingMode::TcRedirect, "ipvlan", Some("l3"))).is_err());
        assert!(
            bind_commands(&sample_req(BindingMode::TcRedirect, "ipvlan", Some("l3s"))).is_err()
        );
        assert!(bind_commands(&sample_req(BindingMode::TcRedirect, "ipvlan", Some("l2"))).is_ok());
    }

    #[test]
    fn bridge_mode_rejects_non_veth_plugins() {
        for plugin in ["ipvlan", "macvlan", "ptp"] {
            assert!(
                bind_commands(&sample_req(BindingMode::Bridge, plugin, None)).is_err(),
                "expected Bridge to reject {plugin}"
            );
        }
        assert!(bind_commands(&sample_req(BindingMode::Bridge, "bridge", None)).is_ok());
    }

    #[test]
    fn tc_redirect_installs_dhcp_pass_filters_before_matchall_redirect() {
        let cmds = bind_commands(&sample_req(BindingMode::TcRedirect, "calico", None)).unwrap();
        let joined: Vec<String> = cmds
            .iter()
            .map(|(p, a)| format!("{p} {}", a.join(" ")))
            .collect();

        let idx_v4 = joined
            .iter()
            .position(|s| s.contains("dst_port 67 action pass"))
            .expect("DHCPv4 pass rule");
        assert!(
            !joined
                .iter()
                .any(|s| s.contains("dst_port 547 action pass")),
            "DHCPv6 must not be diverted from CNI network"
        );
        let idx_rs = joined
            .iter()
            .position(|s| s.contains("type 133 action pass"))
            .expect("ICMPv6 RS pass rule");
        let idx_redir = joined
            .iter()
            .position(|s| s.contains("matchall action mirred egress redirect"))
            .expect("matchall redirect rule");

        assert!(idx_v4 < idx_redir);
        assert!(idx_rs < idx_redir);
        assert!(joined.iter().any(|s| s.contains("addr_gen_mode=1")));
        assert!(joined.iter().any(|s| s.contains("promisc on")));
        assert!(joined.iter().any(|s| s.contains("mtu 1450")));

        let mut none_req = sample_req(BindingMode::TcRedirect, "calico", None);
        none_req.guest_config_mode = GuestConfigMode::None;
        let none_cmds = bind_commands(&none_req).unwrap();
        let none_joined: Vec<String> = none_cmds
            .iter()
            .map(|(p, a)| format!("{p} {}", a.join(" ")))
            .collect();
        assert!(
            !none_joined
                .iter()
                .any(|s| s.contains("dst_port 67 action pass"))
        );
        assert!(
            !none_joined
                .iter()
                .any(|s| s.contains("type 133 action pass"))
        );
    }

    #[test]
    fn masquerade_mode_configures_forwarding_nat_and_mss_clamping() {
        let mut req = sample_req(BindingMode::Masquerade, "ipvlan", Some("l3"));
        req.port_mappings.push(PortMapping {
            host_port: 8080,
            container_port: 80,
            protocol: "tcp".to_string(),
            host_ip: Some("192.0.2.1".to_string()),
        });
        let cmds = bind_commands(&req).unwrap();
        let joined: Vec<String> = cmds
            .iter()
            .map(|(p, a)| format!("{p} {}", a.join(" ")))
            .collect();
        assert!(joined.iter().any(|s| s.contains("net.ipv4.ip_forward=1")));
        assert!(joined.iter().any(|s| s.contains("masquerade")));
        assert!(
            joined
                .iter()
                .any(|s| s.contains("flags & (syn | rst) == syn"))
        );
        assert!(
            joined
                .iter()
                .any(|s| s.contains("iifname eth0 tcp dport 8080 dnat ip to 10.0.2.2:80"))
        );
        assert!(
            !joined.iter().any(|s| s.contains("ip daddr 192.0.2.1")),
            "netns DNAT must not match node host_ip as destination address"
        );
        assert!(!joined.iter().any(|s| s.contains("addr_gen_mode=1")));
    }
}
