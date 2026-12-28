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

use crate::execute::vm::RunVm;
use crate::execute::vm::qemu::spawner::QemuVmConfigUefi;
use crate::execute::vm::qemu::volume_copy::{BootDisk, boot_disk_format_name};
use crate::validate::validate_qemu_option_value;
use async_trait::async_trait;
pub use spawner::{QemuVmBuilder, QemuVmConfig};
#[cfg(test)]
pub(crate) use spawner::{QemuVmConfigExecutables, QemuVmConfigKvm};
use std::os::unix::process::CommandExt;
use std::process::Command;
use tracing::{debug, info};
use tugboat_runtime_common::validate::validate_safe_id;
use tugboat_vm_runtime_interface::run::{
    VmCpuConfig, VmFsBackend, VmIncomingMigrationConfig, VmMemoryConfig, VmNetworkConfig,
    VmRunRequest, VmVolumeConfig, VmVolumeKind,
};
pub(crate) use volume_copy::{BootDiskState, boot_disk_extension};

#[derive(Debug, Clone)]
struct QemuVm<'a> {
    config: &'a QemuVmConfig,
    args: VmRunRequest,
}

impl<'a> QemuVm<'a> {
    fn new(config: &'a QemuVmConfig, args: VmRunRequest) -> Self {
        Self { config, args }
    }

    async fn prepare_uefi(&self) -> crate::Result<()> {
        if let Some(uefi_config) = &self.config.uefi
            && self.args.uefi.enabled
        {
            let vars_location = format!(
                "{}/{}.uefi.vars",
                self.config.disk_image_location, self.args.id
            );
            debug!(
                "Copying UEFI vars from '{}' to '{}'",
                uefi_config.vars_file, vars_location
            );
            tokio::fs::copy(&uefi_config.vars_file, &vars_location).await?;
        }
        Ok(())
    }

    /// Validates all user-controlled fields that will be interpolated into QEMU
    /// option strings, rejecting values containing QEMU delimiters.
    fn validate_qemu_inputs(&self) -> crate::Result<()> {
        for (idx, net) in self.args.networks.iter().enumerate() {
            validate_qemu_option_value(&net.iface_name, &format!("networks[{idx}].iface_name"))?;
            validate_qemu_option_value(&net.mac_address, &format!("networks[{idx}].mac_address"))?;
        }
        for (idx, vol) in self.args.volumes.iter().enumerate() {
            tugboat_runtime_common::virtiofs::validate_volume_host_path(&vol.host_path)?;
            validate_qemu_option_value(&vol.host_path, &format!("volumes[{idx}].host_path"))?;
            validate_qemu_option_value(&vol.format, &format!("volumes[{idx}].format"))?;
            validate_qemu_option_value(&vol.mount_tag, &format!("volumes[{idx}].mount_tag"))?;
        }
        Ok(())
    }
}

#[async_trait]
impl RunVm for QemuVm<'_> {
    async fn run_vm(&self) -> crate::Result<()> {
        info!("Starting QEMU VM");
        debug!("QemuVm = {self:?}");
        validate_safe_id(&self.args.id, "vm id")?;
        self.validate_qemu_inputs()?;
        let img = self.create_boot_disk().await?;
        self.prepare_uefi().await?;
        if self.args.user.user.is_some() || self.args.user.group.is_some() {
            tugboat_runtime_common::pre::chown_for_exec_user(
                std::path::Path::new(&img.path),
                &self.args.user,
            )?;
            let boot_meta = std::path::PathBuf::from(format!(
                "{}/{}.boot.json",
                self.config.disk_image_location, self.args.id
            ));
            if boot_meta.exists() {
                tugboat_runtime_common::pre::chown_for_exec_user(&boot_meta, &self.args.user)?;
            }
            if self.config.uefi.is_some() && self.args.uefi.enabled {
                let vars_path = std::path::PathBuf::from(format!(
                    "{}/{}.uefi.vars",
                    self.config.disk_image_location, self.args.id
                ));
                if vars_path.exists() {
                    tugboat_runtime_common::pre::chown_for_exec_user(&vars_path, &self.args.user)?;
                }
            }
            let qmp_path = self.config.get_uds_path(&self.args.id);
            match std::fs::remove_file(&qmp_path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(crate::Error::Io(e)),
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

        let virtiofs_specs = tugboat_runtime_common::virtiofs::plan_virtiofs_sockets(
            &self.args.id,
            &self.args.volumes,
        )?;
        let has_virtiofs = !virtiofs_specs.is_empty();
        let socket_owner = if self.args.user.user.is_some() || self.args.user.group.is_some() {
            Some((self.args.user.user, self.args.user.group))
        } else {
            None
        };
        if has_virtiofs {
            let _ = tugboat_runtime_common::virtiofs::VirtiofsDaemonManager::spawn_all(
                std::path::Path::new(tugboat_runtime_common::virtiofs::DEFAULT_VIRTIOFSD_BIN),
                &self.args.id,
                &virtiofs_specs,
                socket_owner,
            )?;
        }

        let qmp_uds = self.config.get_uds_url(&self.args.id);
        let qmp_opt = format!("{qmp_uds},server=on,wait=off");
        debug!("QEMU UDS = {qmp_uds}");
        let mut cmd = Command::new(&self.config.executables.qemu);
        if has_virtiofs {
            let megs = (self.args.memory.size / 1024 / 1024).max(1);
            cmd.args(["-machine", "q35,memory-backend=mem0"]).args([
                "-object",
                &format!("memory-backend-memfd,id=mem0,size={megs}M,share=on"),
            ]);
        } else {
            cmd.args(["-machine", "q35"]);
        }
        cmd.args(["-nographic"])
            .args(["-qmp", qmp_opt.as_str()])
            .args_if(self.config.kvm.enabled, &["-enable-kvm"])
            .qemu_args(&self.args.cpu)
            .qemu_args(&self.args.memory)
            .qemu_args(&self.args.networks)
            .qemu_args(&self.args.volumes)
            .qemu_args(&virtiofs_specs)
            .qemu_args(&img)
            .qemu_args(&self.args.incoming)
            .qemu_args(&self.args.restore_handle)
            .qemu_args_with_arg_if(self.args.uefi.enabled, &self.config.uefi, &self)
            .debug_command();

        if let Err(err) =
            tugboat_runtime_common::pre::change_running_user_and_group(&self.args.user)
        {
            tugboat_runtime_common::virtiofs::VirtiofsDaemonManager::cleanup_for_ship(
                &self.args.id,
            );
            return Err(err.into());
        }

        let err = cmd.exec();
        // If we are still root we can clean up virtiofsd; otherwise log and return error
        // (PR_SET_PDEATHSIG=SIGTERM will terminate virtiofsd when this process exits).
        if nix::unistd::Uid::effective().is_root() {
            tugboat_runtime_common::virtiofs::VirtiofsDaemonManager::cleanup_for_ship(
                &self.args.id,
            );
        }
        Err(crate::Error::Io(err))
    }
}

trait QemuArgs<T>: Sized {
    fn qemu_args(&mut self, value: &T) -> &mut Self;
}

trait QemuArgsWithArgIf<T, A>: Sized {
    fn qemu_args_with_arg_if(&mut self, predicate: bool, value: &T, arg: &A) -> &mut Self;
}

trait DebugCommand: Sized {
    fn debug_command(&mut self) -> &mut Self;
}

trait ConditionalArgs: Sized {
    fn args_if(&mut self, predicate: bool, args: &[&str]) -> &mut Self;
}

impl QemuArgs<VmCpuConfig> for Command {
    fn qemu_args(&mut self, value: &VmCpuConfig) -> &mut Self {
        let smp = value.cores;
        if smp > 0 {
            let smp_arg = format!("{smp},cores={}", value.cores);
            self.args(["-smp", smp_arg.as_str()])
        } else {
            self
        }
    }
}

impl QemuArgs<VmMemoryConfig> for Command {
    fn qemu_args(&mut self, value: &VmMemoryConfig) -> &mut Self {
        let megs = (value.size / 1024 / 1024).max(1);
        let memory_arg = format!("{megs}M");
        self.args(["-m", memory_arg.as_str()])
    }
}

impl QemuArgs<BootDisk> for Command {
    fn qemu_args(&mut self, value: &BootDisk) -> &mut Self {
        let opts = format!(
            "if=virtio,format={},index=0,media=disk,file={}",
            boot_disk_format_name(value.format),
            value.path
        );
        self.arg("-drive").arg(opts)
    }
}

impl QemuArgs<Vec<VmNetworkConfig>> for Command {
    fn qemu_args(&mut self, value: &Vec<VmNetworkConfig>) -> &mut Self {
        for (idx, network) in value.iter().enumerate() {
            let opts = format!(
                "tap,id=net{idx},ifname={},script=no,downscript=no",
                network.iface_name
            );
            self.arg("-netdev").arg(opts);

            let mut dev = format!("virtio-net-pci,netdev=net{idx},mac={}", network.mac_address);
            if let Some(mtu) = network.mtu {
                dev.push_str(&format!(",host_mtu={mtu}"));
            }
            self.arg("-device").arg(dev);
        }
        self
    }
}

impl QemuArgs<Vec<VmVolumeConfig>> for Command {
    fn qemu_args(&mut self, value: &Vec<VmVolumeConfig>) -> &mut Self {
        for (idx, vol) in value.iter().enumerate() {
            match vol.kind {
                VmVolumeKind::Block => {
                    use std::os::unix::fs::FileTypeExt;
                    let file_driver = std::fs::metadata(&vol.host_path)
                        .map(|m| {
                            if m.file_type().is_block_device() {
                                "host_device"
                            } else {
                                "file"
                            }
                        })
                        .unwrap_or("file");
                    let ro = if vol.read_only { "true" } else { "false" };
                    let key =
                        tugboat_vm_runtime_interface::hotplug::sanitize_identifier(&vol.host_path);
                    let node_name =
                        tugboat_vm_runtime_interface::hotplug::qemu_block_node_name(&key);
                    let device_id = format!("dev-{key}");
                    let blockdev = format!(
                        "driver={},node-name={node_name},read-only={ro},file.driver={file_driver},file.read-only={ro},file.filename={}",
                        vol.format, vol.host_path
                    );
                    let dev = format!("virtio-blk-pci,id={device_id},drive={node_name}");
                    self.arg("-blockdev").arg(blockdev);
                    self.arg("-device").arg(dev);
                }
                VmVolumeKind::Filesystem => {
                    if vol.fs_backend == VmFsBackend::Virtio9p {
                        let fsdev_id = format!("fs{}", idx + 1);
                        let mut fsdev_opts = format!(
                            "local,id={fsdev_id},path={},security_model=none",
                            vol.host_path
                        );
                        if vol.read_only {
                            fsdev_opts.push_str(",readonly=on");
                        }
                        let device_opts =
                            format!("virtio-9p-pci,fsdev={fsdev_id},mount_tag={}", vol.mount_tag);
                        self.arg("-fsdev").arg(fsdev_opts);
                        self.arg("-device").arg(device_opts);
                    }
                }
            }
        }
        self
    }
}

impl QemuArgs<Vec<tugboat_runtime_common::virtiofs::VirtiofsSocketSpec>> for Command {
    fn qemu_args(
        &mut self,
        specs: &Vec<tugboat_runtime_common::virtiofs::VirtiofsSocketSpec>,
    ) -> &mut Self {
        for (idx, spec) in specs.iter().enumerate() {
            let char_id = format!("char-fs{}", idx + 1);
            self.arg("-chardev").arg(format!(
                "socket,id={char_id},path={}",
                spec.socket_path.display()
            ));
            self.arg("-device").arg(format!(
                "vhost-user-fs-pci,queue-size=1024,chardev={char_id},tag={}",
                spec.mount_tag
            ));
        }
        self
    }
}

impl QemuArgs<Option<VmIncomingMigrationConfig>> for Command {
    fn qemu_args(&mut self, value: &Option<VmIncomingMigrationConfig>) -> &mut Self {
        if let Some(config) = value {
            let incoming = format!("tcp:0.0.0.0:{}", config.port);
            self.args(["-incoming", incoming.as_str()])
        } else {
            self
        }
    }
}

impl QemuArgs<Option<String>> for Command {
    fn qemu_args(&mut self, value: &Option<String>) -> &mut Self {
        if let Some(handle) = value {
            self.args(["-loadvm", handle])
        } else {
            self
        }
    }
}

impl QemuArgsWithArgIf<Option<QemuVmConfigUefi>, QemuVm<'_>> for Command {
    fn qemu_args_with_arg_if(
        &mut self,
        predicate: bool,
        value: &Option<QemuVmConfigUefi>,
        this: &QemuVm<'_>,
    ) -> &mut Self {
        if let Some(uefi) = value
            && predicate
        {
            let code_opts = format!("if=pflash,format=raw,readonly=on,file={}", uefi.code_file);
            let vars_location = format!(
                "{}/{}.uefi.vars",
                this.config.disk_image_location, this.args.id
            );
            // vars_location should have been prepared by prepare_uefi
            let vars_opts = format!("if=pflash,format=raw,file={}", vars_location);
            self.args(["-drive", &code_opts, "-drive", &vars_opts])
        } else {
            self
        }
    }
}

impl ConditionalArgs for Command {
    fn args_if(&mut self, predicate: bool, args: &[&str]) -> &mut Self {
        if predicate { self.args(args) } else { self }
    }
}

impl DebugCommand for Command {
    fn debug_command(&mut self) -> &mut Self {
        debug!("QEMU: {:?}", self.get_program());
        let args = self
            .get_args()
            .map(|c| c.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        debug!("Args: {args}");
        self
    }
}

#[cfg(test)]
mod tests {
    use super::spawner::{QemuVmConfigExecutables, QemuVmConfigKvm};
    use super::{QemuArgs, QemuVm, QemuVmConfig, QemuVmConfigUefi};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use tugboat_vm_runtime_interface::run::{
        VmCpuConfig, VmDiskImageFormat, VmExecUser, VmMemoryConfig, VmRunRequest, VmUefiConfig,
        VmVolumeConfig,
    };

    fn temp_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "tugboat-qemu-runtime-{name}-{}",
            uuid::Uuid::new_v4().simple()
        ))
    }

    fn test_config(disk_dir: &Path) -> QemuVmConfig {
        QemuVmConfig {
            executables: QemuVmConfigExecutables {
                qemu: "qemu-system-x86_64".to_string(),
            },
            disk_image_location: disk_dir.to_string_lossy().into_owned(),
            kvm: QemuVmConfigKvm { enabled: false },
            uefi: None::<QemuVmConfigUefi>,
            snapshot_dir: None,
        }
    }

    fn run_request(
        id: &str,
        image: &Path,
        restore_handle: Option<&str>,
        restore_source_id: Option<&str>,
    ) -> VmRunRequest {
        run_request_with_format(
            id,
            image,
            VmDiskImageFormat::Qcow2,
            restore_handle,
            restore_source_id,
        )
    }

    fn run_request_with_format(
        id: &str,
        image: &Path,
        image_format: VmDiskImageFormat,
        restore_handle: Option<&str>,
        restore_source_id: Option<&str>,
    ) -> VmRunRequest {
        VmRunRequest {
            image: image.to_string_lossy().into_owned(),
            image_format,
            cpu: VmCpuConfig {
                architecture: "x86_64".to_string(),
                cores: 1,
            },
            memory: VmMemoryConfig {
                size: 512 * 1024 * 1024,
            },
            id: id.to_string(),
            networks: Vec::new(),
            volumes: Vec::new(),
            uefi: VmUefiConfig { enabled: false },
            incoming: None,
            restore_handle: restore_handle.map(str::to_string),
            restore_source_id: restore_source_id.map(str::to_string),
            user: VmExecUser::default(),
            netns_dir: None,
        }
    }

    #[test]
    fn qcow2_boot_disk_uses_qcow2_drive_format() {
        let mut command = Command::new("qemu-system-x86_64");
        command.qemu_args(&super::BootDisk {
            path: "/var/lib/tugboat/ship-a.qcow2".to_string(),
            format: VmDiskImageFormat::Qcow2,
        });

        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert_eq!(
            args,
            vec![
                "-drive".to_string(),
                "if=virtio,format=qcow2,index=0,media=disk,file=/var/lib/tugboat/ship-a.qcow2"
                    .to_string(),
            ]
        );
    }

    #[test]
    fn raw_boot_disk_uses_raw_drive_format() {
        let mut command = Command::new("qemu-system-x86_64");
        command.qemu_args(&super::BootDisk {
            path: "/var/lib/tugboat/ship-a.raw".to_string(),
            format: VmDiskImageFormat::Raw,
        });

        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert_eq!(
            args,
            vec![
                "-drive".to_string(),
                "if=virtio,format=raw,index=0,media=disk,file=/var/lib/tugboat/ship-a.raw"
                    .to_string(),
            ]
        );
    }

    #[test]
    fn block_volume_path_is_forwarded_to_blockdev_args() {
        let mut command = Command::new("qemu-system-x86_64");
        command.qemu_args(&vec![VmVolumeConfig::block(
            "/var/lib/tugboat-agent/csi/ship-uid/data-disk.block",
            "raw",
            true,
        )]);

        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        let key = tugboat_vm_runtime_interface::hotplug::sanitize_identifier(
            "/var/lib/tugboat-agent/csi/ship-uid/data-disk.block",
        );
        let node_name = tugboat_vm_runtime_interface::hotplug::qemu_block_node_name(&key);
        assert!(node_name.len() <= 31);
        assert_eq!(
            args,
            vec![
                "-blockdev".to_string(),
                format!(
                    "driver=raw,node-name={node_name},read-only=true,file.driver=file,file.read-only=true,file.filename=/var/lib/tugboat-agent/csi/ship-uid/data-disk.block"
                ),
                "-device".to_string(),
                format!("virtio-blk-pci,id=dev-{key},drive={node_name}"),
            ]
        );
    }

    #[test]
    fn filesystem_volume_path_is_forwarded_to_9p_args() {
        let mut command = Command::new("qemu-system-x86_64");
        let mut volume = VmVolumeConfig::filesystem(
            "/var/lib/tugboat-agent/csi/ship-uid/data-disk.fs",
            "data-disk",
            false,
        );
        volume.fs_backend = super::VmFsBackend::Virtio9p;
        command.qemu_args(&vec![volume]);

        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert_eq!(
            args,
            vec![
                "-fsdev".to_string(),
                "local,id=fs1,path=/var/lib/tugboat-agent/csi/ship-uid/data-disk.fs,security_model=none".to_string(),
                "-device".to_string(),
                "virtio-9p-pci,fsdev=fs1,mount_tag=data-disk".to_string(),
            ]
        );
    }

    #[test]
    fn virtiofs_socket_specs_are_forwarded_to_vhost_user_fs_args() {
        let mut command = Command::new("qemu-system-x86_64");
        command.qemu_args(&vec![
            tugboat_runtime_common::virtiofs::VirtiofsSocketSpec {
                shared_dir: std::path::PathBuf::from(
                    "/var/lib/tugboat-agent/csi/ship-uid/data-disk.fs",
                ),
                socket_path: std::path::PathBuf::from(
                    "/var/run/tugboat/runtime/virtiofs/ship-uid/data-disk.sock",
                ),
                mount_tag: "data-disk".to_string(),
                read_only: false,
                cache_mode: "never".to_string(),
            },
        ]);

        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert_eq!(
            args,
            vec![
                "-chardev".to_string(),
                "socket,id=char-fs1,path=/var/run/tugboat/runtime/virtiofs/ship-uid/data-disk.sock"
                    .to_string(),
                "-device".to_string(),
                "vhost-user-fs-pci,queue-size=1024,chardev=char-fs1,tag=data-disk".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn raw_boot_disk_copy_uses_raw_extension() {
        let dir = temp_dir("raw-boot-disk");
        std::fs::create_dir_all(&dir).unwrap();
        let base_image = dir.join("base.raw");
        std::fs::write(&base_image, b"raw-image").unwrap();

        let config = test_config(&dir);
        let args =
            run_request_with_format("ship-raw", &base_image, VmDiskImageFormat::Raw, None, None);
        let vm = QemuVm::new(&config, args);
        let boot_disk = vm.create_boot_disk().await.unwrap();

        assert_eq!(boot_disk.path, dir.join("ship-raw.raw").to_string_lossy());
        assert_eq!(boot_disk.format, VmDiskImageFormat::Raw);
        assert_eq!(
            std::fs::read(dir.join("ship-raw.raw")).unwrap(),
            b"raw-image"
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn restore_boot_disk_is_copied_from_source_ship_disk() {
        let dir = temp_dir("restore-source");
        std::fs::create_dir_all(&dir).unwrap();
        let base_image = dir.join("base.qcow2");
        let source_disk = dir.join("source-ship.qcow2");
        std::fs::write(&base_image, b"base-image").unwrap();
        std::fs::write(&source_disk, b"snapshot-disk").unwrap();

        let config = test_config(&dir);
        let args = run_request(
            "target-ship",
            &base_image,
            Some("source-ship-snapshot"),
            Some("source-ship"),
        );
        let vm = QemuVm::new(&config, args);
        let boot_disk = vm.create_boot_disk().await.unwrap();

        assert_eq!(std::fs::read(boot_disk.path).unwrap(), b"snapshot-disk");
        assert_eq!(
            std::fs::read(dir.join("target-ship.qcow2")).unwrap(),
            b"snapshot-disk"
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn restore_boot_disk_preserves_same_source_disk() {
        let dir = temp_dir("restore-same-source");
        std::fs::create_dir_all(&dir).unwrap();
        let base_image = dir.join("base.qcow2");
        let existing_disk = dir.join("ship-a.qcow2");
        std::fs::write(&base_image, b"base-image").unwrap();
        std::fs::write(&existing_disk, b"snapshot-disk").unwrap();

        let config = test_config(&dir);
        let args = run_request(
            "ship-a",
            &base_image,
            Some("ship-a-snapshot"),
            Some("ship-a"),
        );
        let vm = QemuVm::new(&config, args);
        let boot_disk = vm.create_boot_disk().await.unwrap();

        assert_eq!(std::fs::read(boot_disk.path).unwrap(), b"snapshot-disk");
        assert_eq!(std::fs::read(existing_disk).unwrap(), b"snapshot-disk");

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn raw_restore_boot_disk_is_copied_from_raw_source_disk() {
        let dir = temp_dir("restore-raw-source");
        std::fs::create_dir_all(&dir).unwrap();
        let base_image = dir.join("base.raw");
        let source_disk = dir.join("source-ship.raw");
        std::fs::write(&base_image, b"base-image").unwrap();
        std::fs::write(&source_disk, b"raw-snapshot-disk").unwrap();

        let config = test_config(&dir);
        let args = run_request_with_format(
            "target-ship",
            &base_image,
            VmDiskImageFormat::Raw,
            Some("source-ship-snapshot"),
            Some("source-ship"),
        );
        let vm = QemuVm::new(&config, args);
        let boot_disk = vm.create_boot_disk().await.unwrap();

        assert_eq!(std::fs::read(boot_disk.path).unwrap(), b"raw-snapshot-disk");
        assert_eq!(
            std::fs::read(dir.join("target-ship.raw")).unwrap(),
            b"raw-snapshot-disk"
        );

        std::fs::remove_dir_all(dir).unwrap();
    }
}
