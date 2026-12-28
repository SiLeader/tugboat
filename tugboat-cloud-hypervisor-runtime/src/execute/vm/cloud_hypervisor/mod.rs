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

mod spawner;
mod volume_copy;

use crate::CloudHypervisorVmConfig;
use crate::cmd::api::ChApiClient;
use crate::execute::vm::RunVm;
use crate::validate::validate_ch_option_value;
use async_trait::async_trait;
use serde_json::json;
pub use spawner::CloudHypervisorVmBuilder;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::Duration;
use tracing::{debug, info, warn};
use tugboat_runtime_common::validate::validate_safe_id;
use tugboat_vm_runtime_interface::run::{VmDiskImageFormat, VmRunRequest, VmVolumeKind};
use volume_copy::BootDisk;

#[derive(Debug, Clone)]
struct CloudHypervisorVm<'a> {
    config: &'a CloudHypervisorVmConfig,
    args: VmRunRequest,
}

impl<'a> CloudHypervisorVm<'a> {
    fn new(config: &'a CloudHypervisorVmConfig, args: VmRunRequest) -> Self {
        Self { config, args }
    }

    fn validate_ch_inputs(&self, boot_disk: &BootDisk) -> crate::Result<()> {
        if boot_disk.format != VmDiskImageFormat::Raw {
            return Err(crate::Error::Validation(
                "Cloud Hypervisor runtime supports raw boot images only; use imageFormat=raw"
                    .to_string(),
            ));
        }
        validate_ch_option_value(&boot_disk.path, "boot disk path")?;
        for (idx, network) in self.args.networks.iter().enumerate() {
            validate_ch_option_value(&network.iface_name, &format!("networks[{idx}].iface_name"))?;
            validate_ch_option_value(
                &network.mac_address,
                &format!("networks[{idx}].mac_address"),
            )?;
        }
        for (idx, volume) in self.args.volumes.iter().enumerate() {
            tugboat_runtime_common::virtiofs::validate_volume_host_path(&volume.host_path)?;
            match volume.kind {
                VmVolumeKind::Block => {
                    validate_ch_option_value(
                        &volume.host_path,
                        &format!("volumes[{idx}].host_path"),
                    )?;
                }
                VmVolumeKind::Filesystem => {
                    validate_ch_option_value(
                        &volume.host_path,
                        &format!("volumes[{idx}].host_path"),
                    )?;
                    validate_ch_option_value(
                        &volume.mount_tag,
                        &format!("volumes[{idx}].mount_tag"),
                    )?;
                }
            }
        }
        Ok(())
    }

    fn boot_args(&self) -> crate::Result<Vec<String>> {
        if self.args.uefi.enabled {
            let firmware = self.config.boot.firmware.as_ref().ok_or_else(|| {
                crate::Error::Validation(
                    "UEFI boot requested but cloud_hypervisor.boot.firmware is not configured"
                        .into(),
                )
            })?;
            Ok(vec!["--firmware".into(), firmware.clone()])
        } else {
            let kernel = self.config.boot.kernel.as_ref().ok_or_else(|| {
                crate::Error::Validation(
                    "direct kernel boot requested but cloud_hypervisor.boot.kernel is not configured"
                        .into(),
                )
            })?;
            let mut args = vec!["--kernel".into(), kernel.clone()];
            if let Some(initramfs) = &self.config.boot.initramfs {
                args.push("--initramfs".into());
                args.push(initramfs.clone());
            }
            Ok(args)
        }
    }

    fn build_cli_args(&self, boot_disk: &BootDisk) -> crate::Result<Vec<String>> {
        validate_safe_id(&self.args.id, "vm id")?;
        self.validate_ch_inputs(boot_disk)?;

        let virtiofs_specs = tugboat_runtime_common::virtiofs::plan_virtiofs_sockets(
            &self.args.id,
            &self.args.volumes,
        )?;
        let memory_arg = if virtiofs_specs.is_empty() {
            format!("size={}", self.args.memory.size)
        } else {
            format!("size={},shared=on", self.args.memory.size)
        };
        let mut args = vec![
            "--api-socket".into(),
            self.config.get_api_socket_path(&self.args.id),
            "--event-monitor".into(),
            format!("path={}", self.config.get_event_path(&self.args.id)),
            "--cpus".into(),
            format!("boot={}", self.args.cpu.cores),
            "--memory".into(),
            memory_arg,
        ];

        if let Some(restore_handle) = &self.args.restore_handle {
            let source_id = self
                .args
                .restore_source_id
                .as_deref()
                .unwrap_or(&self.args.id);
            let ship_dir = tugboat_runtime_common::snapshot::ship_snapshot_dir(
                &self.config.snapshot_dir_path(),
                source_id,
            )
            .map_err(|e| crate::Error::Validation(e.to_string()))?;
            let snapshot_dir = ship_dir.join(restore_handle);
            if !snapshot_dir.exists() {
                return Err(crate::Error::Validation(format!(
                    "Restore requested but snapshot directory not found: {}",
                    snapshot_dir.display()
                )));
            }
            args.push("--restore".into());
            args.push(snapshot_dir.to_string_lossy().into_owned());
        } else {
            args.extend(self.boot_args()?);
        }

        args.push("--disk".into());
        args.push(format!("path={}", boot_disk.path));

        for network in &self.args.networks {
            args.push("--net".into());
            let mut net_arg = format!("tap={},mac={}", network.iface_name, network.mac_address);
            if let Some(mtu) = network.mtu {
                net_arg.push_str(&format!(",mtu={mtu}"));
            }
            args.push(net_arg);
        }

        for volume in &self.args.volumes {
            if volume.kind == VmVolumeKind::Block {
                let readonly = if volume.read_only { "on" } else { "off" };
                args.push("--disk".into());
                args.push(format!("path={},readonly={readonly}", volume.host_path));
            }
        }
        for spec in &virtiofs_specs {
            args.push("--fs".into());
            args.push(format!(
                "tag={},socket={},num_queues=1,queue_size=512",
                spec.mount_tag,
                spec.socket_path.display()
            ));
        }

        args.extend([
            "--serial".into(),
            "tty".into(),
            "--console".into(),
            "off".into(),
        ]);

        Ok(args)
    }
}

#[async_trait]
impl RunVm for CloudHypervisorVm<'_> {
    async fn run_vm(&self) -> crate::Result<()> {
        info!("Starting Cloud Hypervisor VM");
        debug!("CloudHypervisorVm = {self:?}");

        let boot_disk = self.create_boot_disk().await?;
        if self.args.user.user.is_some() || self.args.user.group.is_some() {
            tugboat_runtime_common::pre::chown_for_exec_user(
                std::path::Path::new(&boot_disk.path),
                &self.args.user,
            )?;
            let boot_meta = std::path::PathBuf::from(format!(
                "{}/{}.boot.json",
                self.config.disk_image_location, self.args.id
            ));
            if boot_meta.exists() {
                tugboat_runtime_common::pre::chown_for_exec_user(&boot_meta, &self.args.user)?;
            }
            for stale_path in [
                self.config.get_api_socket_path(&self.args.id),
                self.config.get_event_path(&self.args.id),
            ] {
                match std::fs::remove_file(&stale_path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(crate::Error::Io(e)),
                }
            }
            for vol in &self.args.volumes {
                if vol.kind == VmVolumeKind::Block {
                    let p = std::path::Path::new(&vol.host_path);
                    if p.exists() {
                        tugboat_runtime_common::pre::chown_for_exec_user(p, &self.args.user)?;
                    }
                }
            }
        }
        let args = self.build_cli_args(&boot_disk)?;
        let virtiofs_specs = tugboat_runtime_common::virtiofs::plan_virtiofs_sockets(
            &self.args.id,
            &self.args.volumes,
        )?;
        let socket_owner = if self.args.user.user.is_some() || self.args.user.group.is_some() {
            Some((self.args.user.user, self.args.user.group))
        } else {
            None
        };
        if !virtiofs_specs.is_empty() {
            let _ = tugboat_runtime_common::virtiofs::VirtiofsDaemonManager::spawn_all(
                std::path::Path::new(tugboat_runtime_common::virtiofs::DEFAULT_VIRTIOFSD_BIN),
                &self.args.id,
                &virtiofs_specs,
                socket_owner,
            )?;
        }

        if let Err(err) =
            tugboat_runtime_common::pre::change_running_user_and_group(&self.args.user)
        {
            tugboat_runtime_common::virtiofs::VirtiofsDaemonManager::cleanup_for_ship(
                &self.args.id,
            );
            return Err(err.into());
        }

        if let Some(incoming) = &self.args.incoming {
            let res = self.run_for_incoming_migration(&args, incoming.port).await;
            if nix::unistd::Uid::effective().is_root() {
                tugboat_runtime_common::virtiofs::VirtiofsDaemonManager::cleanup_for_ship(
                    &self.args.id,
                );
            }
            res
        } else if self.args.restore_handle.is_some() {
            let res = self.run_for_restore(&args).await;
            if nix::unistd::Uid::effective().is_root() {
                tugboat_runtime_common::virtiofs::VirtiofsDaemonManager::cleanup_for_ship(
                    &self.args.id,
                );
            }
            res
        } else {
            let err = Command::new(&self.config.executable)
                .args(&args)
                .debug_command()
                .exec();
            if nix::unistd::Uid::effective().is_root() {
                tugboat_runtime_common::virtiofs::VirtiofsDaemonManager::cleanup_for_ship(
                    &self.args.id,
                );
            }
            Err(crate::Error::Io(err))
        }
    }
}

impl CloudHypervisorVm<'_> {
    async fn run_for_restore(&self, args: &[String]) -> crate::Result<()> {
        info!("Starting Cloud Hypervisor to restore from snapshot");

        let mut child = tokio::process::Command::new(&self.config.executable)
            .args(args)
            .spawn()?;

        let socket_path = self.config.get_api_socket_path(&self.args.id);
        let mut client =
            match wait_for_api_socket(&socket_path, &mut child, Duration::from_secs(30)).await {
                Ok(client) => client,
                Err(e) => {
                    warn!("API socket wait failed, killing cloud-hypervisor: {e}");
                    let _ = child.kill().await;
                    return Err(e);
                }
            };

        info!("Resuming restored VM");
        if let Err(e) = client.put("/api/v1/vm.resume", None).await {
            warn!("vm.resume call failed, killing cloud-hypervisor: {e}");
            let _ = child.kill().await;
            return Err(e);
        }

        let status = child.wait().await?;
        if !status.success() {
            return Err(crate::Error::Api(format!(
                "cloud-hypervisor exited with {status} after restore completed"
            )));
        }
        Ok(())
    }

    async fn run_for_incoming_migration(&self, args: &[String], port: u16) -> crate::Result<()> {
        info!("Starting Cloud Hypervisor to receive live migration on port {port}");

        let mut child = tokio::process::Command::new(&self.config.executable)
            .args(args)
            .spawn()?;

        let socket_path = self.config.get_api_socket_path(&self.args.id);
        let mut client =
            match wait_for_api_socket(&socket_path, &mut child, Duration::from_secs(30)).await {
                Ok(client) => client,
                Err(e) => {
                    warn!("API socket wait failed, killing cloud-hypervisor: {e}");
                    let _ = child.kill().await;
                    return Err(e);
                }
            };

        let receiver_url = format!("tcp:0.0.0.0:{port}");
        info!("Arming migration receiver with URL '{receiver_url}'");
        if let Err(e) = client
            .put(
                "/api/v1/vm.receive-migration",
                Some(&json!({ "receiver_url": receiver_url })),
            )
            .await
        {
            warn!("vm.receive-migration call failed, killing cloud-hypervisor: {e}");
            let _ = child.kill().await;
            return Err(e);
        }

        info!("Cloud Hypervisor is ready to receive live migration on port {port}");
        let status = child.wait().await?;
        if !status.success() {
            return Err(crate::Error::Api(format!(
                "cloud-hypervisor exited with {status} after incoming migration completed"
            )));
        }
        Ok(())
    }
}

async fn wait_for_api_socket(
    socket_path: &str,
    child: &mut tokio::process::Child,
    timeout: Duration,
) -> crate::Result<ChApiClient> {
    const POLL_INTERVAL: Duration = Duration::from_millis(200);
    let deadline = std::time::Instant::now() + timeout;

    loop {
        if std::time::Instant::now() >= deadline {
            return Err(crate::Error::Api(format!(
                "timed out after {timeout:.0?} waiting for Cloud Hypervisor API socket '{socket_path}'"
            )));
        }

        if let Some(status) = child.try_wait()? {
            return Err(crate::Error::Api(format!(
                "cloud-hypervisor process exited prematurely with {status} \
                 before API socket '{socket_path}' became available"
            )));
        }

        match ChApiClient::connect(socket_path).await {
            Ok(client) => return Ok(client),
            Err(_) => tokio::time::sleep(POLL_INTERVAL).await,
        }
    }
}

trait DebugCommand: Sized {
    fn debug_command(&mut self) -> &mut Self;
}

impl DebugCommand for Command {
    fn debug_command(&mut self) -> &mut Self {
        debug!("Cloud Hypervisor: {:?}", self.get_program());
        let args = self
            .get_args()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        debug!("Args: {args}");
        self
    }
}

#[cfg(test)]
mod tests {
    use super::CloudHypervisorVm;
    use super::volume_copy::BootDisk;
    use crate::{CloudHypervisorBootConfig, CloudHypervisorVmConfig};
    use std::path::{Path, PathBuf};
    use tugboat_vm_runtime_interface::run::{
        VmCpuConfig, VmDiskImageFormat, VmMemoryConfig, VmNetworkConfig, VmRunRequest,
        VmUefiConfig, VmVolumeConfig,
    };

    fn temp_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "tugboat-cloud-hypervisor-runtime-{name}-{}",
            uuid::Uuid::new_v4().simple()
        ))
    }

    fn vm_config_with_disk_dir(disk_dir: impl Into<String>) -> CloudHypervisorVmConfig {
        CloudHypervisorVmConfig {
            executable: "/usr/bin/cloud-hypervisor".into(),
            disk_image_location: disk_dir.into(),
            boot: CloudHypervisorBootConfig {
                kernel: Some("/var/lib/tugboat/vmlinux".into()),
                initramfs: Some("/var/lib/tugboat/initramfs.img".into()),
                firmware: Some("/usr/share/ovmf.fd".into()),
            },
            snapshot_dir: None,
        }
    }

    fn vm_config() -> CloudHypervisorVmConfig {
        vm_config_with_disk_dir("/var/lib/tugboat")
    }

    fn run_request(uefi_enabled: bool) -> VmRunRequest {
        run_request_with_format(
            uefi_enabled,
            VmDiskImageFormat::Raw,
            Path::new("/images/base.raw"),
        )
    }

    fn run_request_with_format(
        uefi_enabled: bool,
        image_format: VmDiskImageFormat,
        image: &Path,
    ) -> VmRunRequest {
        VmRunRequest {
            image: image.to_string_lossy().into_owned(),
            image_format,
            cpu: VmCpuConfig {
                architecture: "x86_64".into(),
                cores: 4,
            },
            memory: VmMemoryConfig {
                size: 2 * 1024 * 1024,
            },
            id: "vm-01".into(),
            networks: vec![VmNetworkConfig {
                iface_name: "tap0".into(),
                mac_address: "02:00:00:00:00:01".into(),
                mtu: None,
            }],
            volumes: vec![VmVolumeConfig::block("/data/disk1.raw", "raw", true)],
            uefi: VmUefiConfig {
                enabled: uefi_enabled,
            },
            incoming: None,
            restore_handle: None,
            restore_source_id: None,
            user: Default::default(),
            netns_dir: None,
        }
    }

    #[test]
    fn builds_cli_args_for_direct_kernel_boot() {
        let config = vm_config();
        let vm = CloudHypervisorVm::new(&config, run_request(false));
        let args = vm
            .build_cli_args(&BootDisk {
                path: "/var/lib/tugboat/vm-01.raw".into(),
                format: VmDiskImageFormat::Raw,
            })
            .unwrap();

        assert_eq!(
            args,
            vec![
                "--api-socket",
                "/var/lib/tugboat/vm-01.ch.sock",
                "--event-monitor",
                "path=/var/lib/tugboat/vm-01.events",
                "--cpus",
                "boot=4",
                "--memory",
                "size=2097152",
                "--kernel",
                "/var/lib/tugboat/vmlinux",
                "--initramfs",
                "/var/lib/tugboat/initramfs.img",
                "--disk",
                "path=/var/lib/tugboat/vm-01.raw",
                "--net",
                "tap=tap0,mac=02:00:00:00:00:01",
                "--disk",
                "path=/data/disk1.raw,readonly=on",
                "--serial",
                "tty",
                "--console",
                "off",
            ]
        );
    }

    #[test]
    fn builds_cli_args_for_uefi_boot() {
        let config = vm_config();
        let vm = CloudHypervisorVm::new(&config, run_request(true));
        let args = vm
            .build_cli_args(&BootDisk {
                path: "/var/lib/tugboat/vm-01.raw".into(),
                format: VmDiskImageFormat::Raw,
            })
            .unwrap();

        assert!(args.windows(2).any(|window| {
            window == ["--firmware".to_string(), "/usr/share/ovmf.fd".to_string()]
        }));
        assert!(!args.iter().any(|arg| arg == "--kernel"));
        assert!(!args.iter().any(|arg| arg == "--initramfs"));
    }

    #[test]
    fn rejects_cloud_hypervisor_delimiters_in_option_values() {
        let mut request = run_request(false);
        request.networks[0].iface_name = "tap,0".into();
        let config = vm_config();
        let vm = CloudHypervisorVm::new(&config, request);

        let err = vm
            .build_cli_args(&BootDisk {
                path: "/var/lib/tugboat/vm-01.raw".into(),
                format: VmDiskImageFormat::Raw,
            })
            .unwrap_err();

        assert!(matches!(err, crate::Error::Validation(_)));
    }

    #[test]
    fn builds_cli_args_for_virtiofs_filesystem_volume() {
        let config = vm_config();
        let mut request = run_request(false);
        request
            .volumes
            .push(VmVolumeConfig::filesystem("/shared/fs", "shared", false));
        let vm = CloudHypervisorVm::new(&config, request);

        let args = vm
            .build_cli_args(&BootDisk {
                path: "/var/lib/tugboat/vm-01.raw".into(),
                format: VmDiskImageFormat::Raw,
            })
            .expect("virtiofs filesystem volume should be supported");

        let mem_idx = args
            .iter()
            .position(|a| a == "--memory")
            .expect("--memory flag");
        assert!(args[mem_idx + 1].contains("shared=on"));
        let fs_idx = args.iter().position(|a| a == "--fs").expect("--fs flag");
        assert!(args[fs_idx + 1].starts_with("tag=shared,socket="));
        assert!(args[fs_idx + 1].contains("num_queues=1,queue_size=512"));
    }

    #[tokio::test]
    async fn raw_boot_disk_copy_uses_raw_extension() {
        let dir = temp_dir("raw-boot-disk");
        std::fs::create_dir_all(&dir).unwrap();
        let base_image = dir.join("base.raw");
        std::fs::write(&base_image, b"raw-image").unwrap();

        let config = vm_config_with_disk_dir(dir.to_string_lossy());
        let vm = CloudHypervisorVm::new(
            &config,
            run_request_with_format(false, VmDiskImageFormat::Raw, &base_image),
        );

        let boot_disk = vm.create_boot_disk().await.unwrap();

        assert_eq!(boot_disk.path, dir.join("vm-01.raw").to_string_lossy());
        assert_eq!(boot_disk.format, VmDiskImageFormat::Raw);
        assert_eq!(std::fs::read(dir.join("vm-01.raw")).unwrap(), b"raw-image");

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn qcow2_boot_disk_is_rejected() {
        let dir = temp_dir("qcow2-boot-disk");
        std::fs::create_dir_all(&dir).unwrap();
        let base_image = dir.join("base.qcow2");
        std::fs::write(&base_image, b"qcow2-image").unwrap();

        let config = vm_config_with_disk_dir(dir.to_string_lossy());
        let vm = CloudHypervisorVm::new(
            &config,
            run_request_with_format(false, VmDiskImageFormat::Qcow2, &base_image),
        );

        let err = vm.create_boot_disk().await.unwrap_err();

        match err {
            crate::Error::Validation(message) => {
                assert!(message.contains("supports raw boot images only"));
            }
            other => panic!("unexpected error: {other:?}"),
        }

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn qcow2_boot_disk_args_are_rejected() {
        let config = vm_config();
        let vm = CloudHypervisorVm::new(&config, run_request(false));

        let err = vm
            .build_cli_args(&BootDisk {
                path: "/var/lib/tugboat/vm-01.qcow2".into(),
                format: VmDiskImageFormat::Qcow2,
            })
            .unwrap_err();

        match err {
            crate::Error::Validation(message) => {
                assert!(message.contains("supports raw boot images only"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }
}
