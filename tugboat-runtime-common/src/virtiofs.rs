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

//! Lifecycle helpers for spawning and cleaning up `virtiofsd` sidecar daemons
//! for `VmVolumeKind::Filesystem` volumes.

use crate::Error;
use crate::pre::{ensure_runtime_state_dir, terminate_pid_verified, write_pid_file};
use crate::validate::validate_safe_id;
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tracing::{info, warn};
use tugboat_vm_runtime_interface::run::VmVolumeConfig;

pub const DEFAULT_VIRTIOFSD_BIN: &str = "/usr/libexec/virtiofsd";
pub const MAX_MOUNT_TAG_BYTES: usize = 36;
pub const ALLOWED_CACHE_MODES: &[&str] = &["auto", "always", "never", "metadata"];
const SOCKET_READY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct VirtiofsSocketSpec {
    pub mount_tag: String,
    pub shared_dir: PathBuf,
    pub socket_path: PathBuf,
    pub read_only: bool,
    pub cache_mode: String,
}

pub fn validate_mount_tag(tag: &str) -> Result<(), Error> {
    let trimmed = tag.trim();
    if trimmed.is_empty() {
        return Err(Error::Validation(
            "virtiofs mount_tag must not be empty".to_string(),
        ));
    }
    if trimmed.len() > MAX_MOUNT_TAG_BYTES {
        return Err(Error::Validation(format!(
            "virtiofs mount_tag '{trimmed}' exceeds maximum length of {MAX_MOUNT_TAG_BYTES} bytes"
        )));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    {
        return Err(Error::Validation(format!(
            "virtiofs mount_tag '{trimmed}' contains invalid characters"
        )));
    }
    Ok(())
}

pub fn normalize_cache_mode(raw: Option<&str>) -> Result<String, Error> {
    let mode = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("auto");
    if ALLOWED_CACHE_MODES.contains(&mode) {
        Ok(mode.to_string())
    } else {
        Err(Error::Validation(format!(
            "unsupported virtiofs cache mode '{mode}' (allowed: {})",
            ALLOWED_CACHE_MODES.join(", ")
        )))
    }
}

pub fn virtiofs_socket_dir_path(ship_id: &str) -> Result<PathBuf, Error> {
    validate_safe_id(ship_id, "ship_id")?;
    Ok(PathBuf::from(crate::pre::RUNTIME_STATE_DIR)
        .join("virtiofs")
        .join(ship_id))
}

pub fn virtiofs_socket_dir(ship_id: &str) -> Result<PathBuf, Error> {
    let dir = virtiofs_socket_dir_path(ship_id)?;
    let _ = ensure_runtime_state_dir()?;
    if !dir.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
    }
    Ok(dir)
}

pub fn virtiofs_marker_path(ship_id: &str) -> Result<PathBuf, Error> {
    validate_safe_id(ship_id, "ship_id")?;
    Ok(ensure_runtime_state_dir()?.join(format!("{ship_id}.virtiofs")))
}

pub fn plan_virtiofs_sockets(
    ship_id: &str,
    volumes: &[VmVolumeConfig],
) -> Result<Vec<VirtiofsSocketSpec>, Error> {
    let mut specs = Vec::new();
    let mut seen_tags = BTreeSet::new();

    for vol in volumes {
        if vol.kind != tugboat_vm_runtime_interface::run::VmVolumeKind::Filesystem {
            continue;
        }
        if vol.fs_backend != tugboat_vm_runtime_interface::run::VmFsBackend::Virtiofs {
            continue;
        }
        validate_mount_tag(&vol.mount_tag)?;
        if !seen_tags.insert(vol.mount_tag.clone()) {
            return Err(Error::Validation(format!(
                "duplicate virtiofs mount_tag '{}'",
                vol.mount_tag
            )));
        }
        let cache_mode = normalize_cache_mode(vol.fs_cache_mode.as_deref())?;
        let dir = virtiofs_socket_dir_path(ship_id)?;
        let socket_path = dir.join(format!("{}.sock", vol.mount_tag));
        specs.push(VirtiofsSocketSpec {
            mount_tag: vol.mount_tag.clone(),
            shared_dir: PathBuf::from(&vol.host_path),
            socket_path,
            read_only: vol.read_only,
            cache_mode,
        });
    }
    Ok(specs)
}

/// Validates that a volume `host_path` is absolute, clean, and does not contain parent traversals.
pub fn validate_volume_host_path(path: &str) -> Result<(), Error> {
    let p = Path::new(path);
    if !p.is_absolute() {
        return Err(Error::Validation(format!(
            "volume host_path must be absolute: '{path}'"
        )));
    }
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(Error::Validation(format!(
            "volume host_path must not contain '..': '{path}'"
        )));
    }
    Ok(())
}

pub fn build_virtiofsd_args(spec: &VirtiofsSocketSpec) -> Vec<String> {
    let mut args = vec![
        format!("--socket-path={}", spec.socket_path.display()),
        format!("--shared-dir={}", spec.shared_dir.display()),
        format!("--cache={}", spec.cache_mode),
        "--sandbox=namespace".to_string(),
        "--announce-submounts".to_string(),
        "--inode-file-handles=prefer".to_string(),
    ];
    if spec.read_only {
        args.push("--readonly".to_string());
    }
    args
}

/// Checks whether the installed `virtiofsd` binary advertises `--readonly` support (v1.13.0+).
pub fn probe_readonly_support(virtiofsd_bin: &Path) -> Result<bool, Error> {
    let output = Command::new(virtiofsd_bin)
        .arg("--help")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| {
            Error::Validation(format!(
                "failed to run '{}' --help to verify --readonly support: {e}",
                virtiofsd_bin.display()
            ))
        })?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    Ok(stdout.contains("--readonly") || stderr.contains("--readonly"))
}

pub struct VirtiofsDaemonManager;

impl VirtiofsDaemonManager {
    pub fn spawn_all(
        virtiofsd_bin: &Path,
        ship_id: &str,
        specs: &[VirtiofsSocketSpec],
        socket_owner: Option<(Option<u32>, Option<u32>)>,
    ) -> Result<Vec<Child>, Error> {
        if specs.is_empty() {
            return Ok(Vec::new());
        }
        if specs.iter().any(|s| s.read_only) && !probe_readonly_support(virtiofsd_bin)? {
            return Err(Error::Validation(format!(
                "virtiofsd '{}' does not support --readonly; refusing to mount read-only volume read-write",
                virtiofsd_bin.display()
            )));
        }

        let dir = virtiofs_socket_dir(ship_id)?;
        if let Some((uid, gid)) = socket_owner {
            // Allow non-root VmExecUser to traverse into its own socket directory without listing siblings.
            fs::set_permissions(
                crate::pre::RUNTIME_STATE_DIR,
                fs::Permissions::from_mode(0o711),
            )?;
            if let Some(parent) = dir.parent() {
                fs::set_permissions(parent, fs::Permissions::from_mode(0o711))?;
            }
            if uid.is_some() || gid.is_some() {
                nix::unistd::chown(
                    &dir,
                    uid.map(nix::unistd::Uid::from_raw),
                    gid.map(nix::unistd::Gid::from_raw),
                )
                .map_err(|e| Error::Io(std::io::Error::from_raw_os_error(e as i32)))?;
            }
        }

        let mut children: Vec<Child> = Vec::with_capacity(specs.len());
        let mut pids = Vec::with_capacity(specs.len());

        for spec in specs {
            if let Err(err) = validate_volume_host_path(&spec.shared_dir.to_string_lossy()) {
                kill_children(&mut children);
                return Err(err);
            }
            if let Err(err) = fs::remove_file(&spec.socket_path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                kill_children(&mut children);
                return Err(err.into());
            }
            let stderr_path = spec.socket_path.with_extension("stderr");
            let stderr_file = fs::File::options()
                .create(true)
                .truncate(true)
                .write(true)
                .mode(0o600)
                .custom_flags(nix::libc::O_NOFOLLOW)
                .open(&stderr_path)
                .map_err(|e| {
                    kill_children(&mut children);
                    Error::Io(e)
                })?;

            let mut cmd = Command::new(virtiofsd_bin);
            cmd.args(build_virtiofsd_args(spec))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::from(stderr_file));
            // SAFETY: prctl(PR_SET_PDEATHSIG) is async-signal-safe.
            unsafe {
                cmd.pre_exec(|| {
                    if nix::libc::prctl(nix::libc::PR_SET_PDEATHSIG, nix::libc::SIGTERM) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let mut child = match cmd.spawn() {
                Ok(child) => child,
                Err(e) => {
                    kill_children(&mut children);
                    return Err(Error::Validation(format!(
                        "failed to spawn virtiofsd '{}' for tag '{}': {e}",
                        virtiofsd_bin.display(),
                        spec.mount_tag
                    )));
                }
            };

            if let Err(err) = wait_for_socket_ready(
                &mut child,
                &spec.socket_path,
                &stderr_path,
                SOCKET_READY_TIMEOUT,
            ) {
                let _ = child.kill();
                let _ = child.wait();
                kill_children(&mut children);
                return Err(err);
            }

            if let Some((uid, gid)) = socket_owner
                && (uid.is_some() || gid.is_some())
                && let Err(e) = nix::unistd::chown(
                    &spec.socket_path,
                    uid.map(nix::unistd::Uid::from_raw),
                    gid.map(nix::unistd::Gid::from_raw),
                )
            {
                let _ = child.kill();
                let _ = child.wait();
                kill_children(&mut children);
                return Err(Error::Io(std::io::Error::from_raw_os_error(e as i32)));
            }

            let pid = child.id();
            let pid_path = spec.socket_path.with_extension("pid");
            let _ = write_pid_file(&pid_path, pid);
            pids.push(pid);
            children.push(child);
            info!(
                "Spawned virtiofsd (pid={pid}) for ship='{ship_id}' tag='{}'",
                spec.mount_tag
            );
        }

        let marker = virtiofs_marker_path(ship_id)?;
        let content = pids
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let _ = fs::write(&marker, content);
        Ok(children)
    }

    pub fn is_active_for_ship(ship_id: &str) -> bool {
        virtiofs_marker_path(ship_id)
            .map(|p| p.exists())
            .unwrap_or(false)
    }

    pub fn cleanup_for_ship(ship_id: &str) {
        if let Ok(marker) = virtiofs_marker_path(ship_id) {
            if let Ok(contents) = fs::read_to_string(&marker) {
                for line in contents.lines() {
                    if let Ok(pid) = line.trim().parse::<i32>() {
                        terminate_pid_verified(pid, &["virtiofsd"], Duration::from_millis(500));
                    }
                }
            }
            if let Err(err) = fs::remove_file(&marker)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                warn!("Failed to remove virtiofs marker for '{ship_id}': {err}");
            }
        }
        if let Ok(dir) = virtiofs_socket_dir_path(ship_id)
            && dir.exists()
        {
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

fn kill_children(children: &mut Vec<Child>) {
    for child in children.iter_mut() {
        let _ = child.kill();
        let _ = child.wait();
    }
    children.clear();
}

fn wait_for_socket_ready(
    child: &mut Child,
    socket_path: &Path,
    stderr_path: &Path,
    timeout: Duration,
) -> Result<(), Error> {
    let deadline = Instant::now() + timeout;
    loop {
        if socket_path.exists() {
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            let stderr = fs::read_to_string(stderr_path).unwrap_or_default();
            return Err(Error::Validation(format!(
                "virtiofsd exited early with status {status} before creating '{}': {}",
                socket_path.display(),
                stderr.trim()
            )));
        }
        if Instant::now() >= deadline {
            return Err(Error::Validation(format!(
                "timed out waiting for virtiofsd socket '{}'",
                socket_path.display()
            )));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tugboat_vm_runtime_interface::run::{VmFsBackend, VmVolumeKind};

    #[test]
    fn validates_mount_tag_length_and_chars() {
        assert!(validate_mount_tag("data-vol_1.fs").is_ok());
        assert!(validate_mount_tag("").is_err());
        assert!(validate_mount_tag(&"a".repeat(37)).is_err());
        assert!(validate_mount_tag("bad/tag").is_err());
    }

    #[test]
    fn plans_unique_virtiofs_sockets_and_readonly_args() {
        let vols = vec![VmVolumeConfig {
            host_path: "/var/lib/tugboat-agent/csi/s1/data.fs".to_string(),
            kind: VmVolumeKind::Filesystem,
            format: "raw".to_string(),
            read_only: true,
            mount_tag: "data".to_string(),
            fs_backend: VmFsBackend::Virtiofs,
            fs_cache_mode: Some("never".to_string()),
        }];
        let mut dup = vols.clone();
        dup.push(vols[0].clone());
        assert!(plan_virtiofs_sockets("ship-1", &dup).is_err());

        let args = build_virtiofsd_args(&VirtiofsSocketSpec {
            mount_tag: "data".to_string(),
            shared_dir: PathBuf::from("/mnt/data"),
            socket_path: PathBuf::from("/run/virtiofs/data.sock"),
            read_only: true,
            cache_mode: "never".to_string(),
        });
        assert!(args.contains(&"--readonly".to_string()));
        assert!(args.contains(&"--cache=never".to_string()));
    }
}
