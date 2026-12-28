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

use nix::libc::{dup2, umask};
use nix::mount::{MsFlags, mount};
use nix::sched::{CloneFlags, setns, unshare};
use nix::sys::signal::{SigHandler, Signal, signal};
use nix::unistd::{Gid, Uid, chdir, fork, pipe, read, setgid, setgroups, setsid, setuid, write};
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Component, Path, PathBuf};
use std::process::exit;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};
use tugboat_vm_runtime_interface::run::VmExecUser;
use tugboat_vm_runtime_interface::run::mount_namespace_path;

use crate::validate::validate_safe_id;

pub const DEFAULT_NETNS_DIR: &str = "/var/run/netns";
pub const RUNTIME_STATE_DIR: &str = "/var/run/tugboat/runtime";

pub fn ensure_runtime_state_dir() -> Result<PathBuf, crate::Error> {
    let dir = PathBuf::from(RUNTIME_STATE_DIR);
    if !dir.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o711)
            .create(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o711))?;
    }
    Ok(dir)
}

/// Change ownership of a runtime file (e.g. boot disk, UEFI vars) to match `VmExecUser`.
pub fn chown_for_exec_user(path: &Path, user: &VmExecUser) -> Result<(), crate::Error> {
    if user.user.is_none() && user.group.is_none() {
        return Ok(());
    }
    let uid = user.user.map(Uid::from_raw);
    let gid = user.group.map(Gid::from_raw);
    nix::unistd::chown(path, uid, gid)
        .map_err(|e| crate::Error::Io(std::io::Error::from_raw_os_error(e as i32)))
}

pub fn runtime_pid_path(ship_id: &str) -> Result<PathBuf, crate::Error> {
    validate_safe_id(ship_id, "ship_id")?;
    Ok(ensure_runtime_state_dir()?.join(format!("{ship_id}.pid")))
}

pub fn remove_runtime_pid_file(ship_id: &str) -> Result<(), crate::Error> {
    validate_safe_id(ship_id, "ship_id")?;
    let path = PathBuf::from(RUNTIME_STATE_DIR).join(format!("{ship_id}.pid"));
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub fn enter_mount_namespace(ship_id: &str) -> Result<(), crate::Error> {
    validate_safe_id(ship_id, "ship_id")?;
    let mountns = mount_namespace_path(ship_id);
    if !PathBuf::from(&mountns).exists() {
        debug!("No mount namespace found for ship '{ship_id}', skipping");
        return Ok(());
    }

    debug!("Entering mount namespace '{mountns}'");
    let namespace = File::open(&mountns)?;
    setns(&namespace, CloneFlags::CLONE_NEWNS)?;
    info!("Successfully entered mount namespace '{mountns}'");
    Ok(())
}

pub fn validate_netns_dir(netns_dir: &str) -> Result<PathBuf, crate::Error> {
    let path = Path::new(netns_dir);
    if !path.is_absolute() {
        return Err(crate::Error::Validation(format!(
            "netns_dir must be an absolute path: '{netns_dir}'"
        )));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(crate::Error::Validation(format!(
            "netns_dir must not contain '..': '{netns_dir}'"
        )));
    }
    Ok(path.to_path_buf())
}

pub fn unescape_mountinfo_field(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let oct = &bytes[i + 1..i + 4];
            if oct.iter().all(|b| (b'0'..=b'7').contains(b)) {
                let val = ((oct[0] - b'0') << 6) | ((oct[1] - b'0') << 3) | (oct[2] - b'0');
                out.push(val as char);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn canonicalize_mount_target(target: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(target) {
        return canon;
    }
    if let (Some(parent), Some(name)) = (target.parent(), target.file_name())
        && let Ok(canon_parent) = fs::canonicalize(parent)
    {
        return canon_parent.join(name);
    }
    target.to_path_buf()
}

pub fn is_path_mounted(target: &Path) -> bool {
    let canonical = canonicalize_mount_target(target);
    let target_str = target.to_string_lossy();
    let canonical_str = canonical.to_string_lossy();

    if let Ok(mountinfo) = fs::read_to_string("/proc/self/mountinfo")
        && mountinfo.lines().any(|line| {
            let mut fields = line.split_whitespace();
            let Some(raw_mp) = fields.nth(4) else {
                return false;
            };
            let mp = unescape_mountinfo_field(raw_mp);
            mp == target_str.as_ref() || mp == canonical_str.as_ref()
        })
    {
        return true;
    }

    // Fallback: a mounted target (including bind-mounted nsfs) has a different st_dev than its parent.
    if let (Ok(target_meta), Some(parent)) = (target.symlink_metadata(), target.parent())
        && let Ok(parent_meta) = parent.symlink_metadata()
        && target_meta.dev() != parent_meta.dev()
    {
        return true;
    }
    false
}

pub fn create_and_enter_to_network_namespace(ship_id: &str) -> Result<(), crate::Error> {
    create_and_enter_to_network_namespace_in(ship_id, None)
}

pub fn create_and_enter_to_network_namespace_in(
    ship_id: &str,
    netns_dir: Option<&str>,
) -> Result<(), crate::Error> {
    validate_safe_id(ship_id, "ship_id")?;
    let dir = validate_netns_dir(netns_dir.unwrap_or(DEFAULT_NETNS_DIR))?;
    let netns_path = dir.join(ship_id);

    if is_path_mounted(&netns_path) {
        let existing = File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(&netns_path)?;
        setns(&existing, CloneFlags::CLONE_NEWNET)?;
        info!(
            "Entered pre-created network namespace '{}'",
            netns_path.display()
        );
        return Ok(());
    }

    if netns_path.exists() || netns_path.symlink_metadata().is_ok() {
        warn!(
            "Removing stale unmounted netns file '{}'",
            netns_path.display()
        );
        fs::remove_file(&netns_path)?;
    }

    debug!(
        "Create and enter to network namespace. pid = {}",
        std::process::id()
    );
    unshare(CloneFlags::CLONE_NEWNET)?;
    info!(
        "Successfully created network namespace. pid = {}",
        std::process::id()
    );

    debug!("Creating bind mount netns path '{}'", netns_path.display());
    fs::create_dir_all(&dir)?;
    // Use O_NOFOLLOW to prevent symlink attacks between file creation and bind mount.
    File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(&netns_path)?;
    mount(
        Some("/proc/self/ns/net"),
        netns_path.as_path(),
        Option::<&Path>::None,
        MsFlags::MS_BIND,
        Option::<&Path>::None,
    )?;

    info!(
        "Successfully created bind mount netns path '{}'",
        netns_path.display()
    );

    Ok(())
}

pub fn change_running_user_and_group(user: &VmExecUser) -> Result<(), crate::Error> {
    debug!("Change running user and group");
    if (user.group.is_some() || user.user.is_some()) && Uid::effective().is_root() {
        info!("Dropping supplementary groups");
        setgroups(&[])?;
    }
    if let Some(group) = user.group {
        info!("Change running group to {}", group);
        setgid(Gid::from_raw(group))?;
    }
    if let Some(user) = user.user {
        info!("Change running user to {}", user);
        setuid(Uid::from_raw(user))?;
    }

    Ok(())
}

pub fn write_pid_file(path: &Path, pid: u32) -> Result<(), crate::Error> {
    if let Some(parent) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{pid}"));
    {
        let mut f = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(&tmp)?;
        writeln!(f, "{pid}")?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn daemonize() -> Result<(), crate::Error> {
    daemonize_with_pid_file(None)
}

pub fn daemonize_with_pid_file(pid_file: Option<&Path>) -> Result<(), crate::Error> {
    debug!("Daemonize start");
    let sync_pipe = if pid_file.is_some() {
        Some(pipe()?)
    } else {
        None
    };

    let pid = unsafe { fork() }?;
    if pid.is_parent() {
        if let Some((read_fd, write_fd)) = sync_pipe {
            drop(write_fd);
            let mut buf = [0u8; 1];
            let ready = loop {
                match read(&read_fd, &mut buf) {
                    Ok(1) => break buf[0] == b'1',
                    Ok(_) => break false,
                    Err(nix::errno::Errno::EINTR) => continue,
                    Err(_) => break false,
                }
            };
            drop(read_fd);
            if !ready {
                exit(1);
            }
        }
        exit(0);
    }

    let write_fd = sync_pipe.map(|(read_fd, write_fd)| {
        drop(read_fd);
        write_fd
    });

    setsid()?;

    unsafe { signal(Signal::SIGHUP, SigHandler::SigIgn) }?;
    // Keep SIGCHLD default so child.wait() / waitpid() works reliably.

    let pid = unsafe { fork() }?;
    if pid.is_parent() {
        drop(write_fd);
        exit(0);
    }
    unsafe { umask(0o077) };
    chdir("/")?;
    let devnull = File::open("/dev/null")?;
    let null_fd = devnull.as_raw_fd();
    unsafe {
        if dup2(null_fd, 0) == -1 || dup2(null_fd, 1) == -1 || dup2(null_fd, 2) == -1 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    if let Some(path) = pid_file {
        write_pid_file(path, std::process::id())?;
    }
    if let Some(write_fd) = write_fd {
        let _ = write(&write_fd, b"1");
        drop(write_fd);
    }
    info!("Successfully daemonized (pid={})", std::process::id());
    Ok(())
}

/// Checks whether `/proc/{pid}/cmdline` matches any expected substring.
pub fn pid_cmdline_matches(pid: i32, markers: &[&str]) -> bool {
    let Ok(bytes) = fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let text = String::from_utf8_lossy(&bytes);
    markers.iter().any(|marker| text.contains(marker))
}

/// Sends SIGTERM, waits briefly, then escalates to SIGKILL if the process is still alive.
pub fn terminate_pid_verified(pid: i32, expected_markers: &[&str], timeout: Duration) {
    if pid <= 1 || !pid_cmdline_matches(pid, expected_markers) {
        return;
    }
    unsafe {
        nix::libc::kill(pid, nix::libc::SIGTERM);
    }
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        // SAFETY: signal 0 only checks process existence.
        let alive = unsafe { nix::libc::kill(pid, 0) } == 0;
        if !alive {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if pid_cmdline_matches(pid, expected_markers) {
        unsafe {
            nix::libc::kill(pid, nix::libc::SIGKILL);
        }
    }
}

/// Cleans up a runtime grandchild process that may still be waiting on its exec FIFO.
pub fn cleanup_orphan_runtime_process(ship_id: &str) {
    if validate_safe_id(ship_id, "ship_id").is_err() {
        return;
    }
    let pid_path = PathBuf::from(RUNTIME_STATE_DIR).join(format!("{ship_id}.pid"));
    if let Ok(contents) = fs::read_to_string(&pid_path)
        && let Ok(pid) = contents.trim().parse::<i32>()
    {
        terminate_pid_verified(
            pid,
            &["tugboat-", "qemu", "cloud-hypervisor"],
            Duration::from_millis(500),
        );
    }
    let _ = fs::remove_file(&pid_path);
    let fifo_path = PathBuf::from(RUNTIME_STATE_DIR).join(format!("{ship_id}-exec.fifo"));
    let _ = fs::remove_file(&fifo_path);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_netns_dir_accepts_absolute_clean_paths() {
        assert_eq!(
            validate_netns_dir("/var/run/netns").unwrap(),
            PathBuf::from("/var/run/netns")
        );
        assert_eq!(
            validate_netns_dir("/var/run/tugboat/netns").unwrap(),
            PathBuf::from("/var/run/tugboat/netns")
        );
    }

    #[test]
    fn validate_netns_dir_rejects_relative_and_parent_traversal() {
        assert!(validate_netns_dir("var/run/netns").is_err());
        assert!(validate_netns_dir("/var/run/../etc").is_err());
    }

    #[test]
    fn unescapes_mountinfo_octal_sequences() {
        assert_eq!(unescape_mountinfo_field("/run/my\\040dir"), "/run/my dir");
        assert_eq!(
            unescape_mountinfo_field("/run/netns/ship-1"),
            "/run/netns/ship-1"
        );
    }
}
