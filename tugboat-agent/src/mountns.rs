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

use nix::errno::Errno;
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use nix::sched::{CloneFlags, unshare};
use std::fs::{File, create_dir_all, remove_dir, remove_file};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use tracing::warn;
use tugboat_vm_runtime_interface::run::mount_namespace_path;

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
    #[error("System call error: {0}")]
    Syscall(#[from] Errno),
    #[error("Task join error: {0}")]
    Join(#[from] tokio::task::JoinError),
    #[error("Namespace path '{0}' has no parent directory")]
    NamespacePathHasNoParent(String),
    #[error("Mount namespace worker thread panicked")]
    ThreadPanic,
    #[error("Mount namespace setup channel closed unexpectedly")]
    ChannelClosed,
}

pub(crate) fn path_for_ship(ship_id: &str) -> PathBuf {
    PathBuf::from(mount_namespace_path(ship_id))
}

fn is_path_mounted(target: &Path) -> bool {
    tugboat_runtime_common::pre::is_path_mounted(target)
}

/// Returns whether the longest-prefix mount containing `path` in `mountinfo` shows
/// `shared:` or `master:` propagation, which CSI volume publishing requires.
pub(crate) fn mount_propagation_supports_sharing(mountinfo: &str, target_path: &str) -> bool {
    let target = target_path.trim_end_matches('/');
    let target = if target.is_empty() { "/" } else { target };
    let mut best_match: Option<(usize, &str)> = None;
    for line in mountinfo.lines() {
        let mut fields = line.split_whitespace();
        let Some(raw_mp) = fields.nth(4) else {
            continue;
        };
        let mp = tugboat_runtime_common::pre::unescape_mountinfo_field(raw_mp);
        let mp_trimmed = mp.trim_end_matches('/');
        let mp_norm = if mp_trimmed.is_empty() {
            "/"
        } else {
            mp_trimmed
        };
        let matches = if mp_norm == "/" {
            true
        } else {
            target == mp_norm || target.starts_with(&format!("{mp_norm}/"))
        };
        if matches && best_match.is_none_or(|(len, _)| mp_norm.len() >= len) {
            best_match = Some((mp_norm.len(), line));
        }
    }
    best_match
        .and_then(|(_, line)| line.split(" - ").next())
        .is_some_and(|prefix| prefix.contains("shared:") || prefix.contains("master:"))
}

/// Create and persist a per-ship mount namespace.
///
/// The child thread calls `unshare(CLONE_NEWNS)` and switches its mount tree to
/// `MS_REC | MS_SLAVE` (so host mounts propagate in, but ship mounts do not leak back),
/// then hands its kernel TID to the **parent thread**, which performs the `MS_BIND` of
/// `/proc/{pid}/task/{tid}/ns/mnt` onto `namespace_path` so the bind mount lives in the
/// host mount namespace.
pub(crate) fn ensure_for_ship(ship_id: &str) -> Result<PathBuf, Error> {
    let namespace_path = path_for_ship(ship_id);
    if is_path_mounted(&namespace_path) {
        return Ok(namespace_path);
    }

    if namespace_path.exists() || namespace_path.symlink_metadata().is_ok() {
        warn!(
            "Removing stale unmounted mntns file '{}'",
            namespace_path.display()
        );
        remove_file(&namespace_path)?;
    }

    let Some(parent) = namespace_path.parent() else {
        return Err(Error::NamespacePathHasNoParent(
            namespace_path.display().to_string(),
        ));
    };
    create_dir_all(parent)?;

    // Linux forbids bind-mounting a mntns fd under a MS_SHARED parent (EINVAL).
    // Serialize parent setup so concurrent first-ship reconciles never stack bind mounts.
    static PARENT_MOUNT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    {
        let _guard = PARENT_MOUNT_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !is_path_mounted(parent) {
            mount(
                Some(parent),
                parent,
                None::<&str>,
                MsFlags::MS_BIND,
                None::<&str>,
            )?;
        }
        mount(
            None::<&str>,
            parent,
            None::<&str>,
            MsFlags::MS_PRIVATE,
            None::<&str>,
        )?;
    }

    File::options()
        .create_new(true)
        .write(true)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(&namespace_path)?;

    let (tid_tx, tid_rx) = std::sync::mpsc::sync_channel::<Result<nix::libc::pid_t, Error>>(1);
    let (done_tx, done_rx) = std::sync::mpsc::sync_channel::<()>(1);

    let child = std::thread::spawn(move || {
        if let Err(err) = unshare(CloneFlags::CLONE_NEWNS) {
            let _ = tid_tx.send(Err(err.into()));
            return;
        }
        if let Err(err) = mount(
            None::<&str>,
            "/",
            None::<&str>,
            MsFlags::MS_REC | MsFlags::MS_SLAVE,
            None::<&str>,
        ) {
            let _ = tid_tx.send(Err(err.into()));
            return;
        }
        // SAFETY: `syscall(SYS_gettid)` returns the calling thread's kernel TID.
        let tid = unsafe { nix::libc::syscall(nix::libc::SYS_gettid) } as nix::libc::pid_t;
        let _ = tid_tx.send(Ok(tid));
        let _ = done_rx.recv();
    });

    let bind_result = (|| -> Result<(), Error> {
        let tid = tid_rx.recv().map_err(|_| Error::ChannelClosed)??;
        let src = format!("/proc/{}/task/{tid}/ns/mnt", std::process::id());
        match mount(
            Some(src.as_str()),
            namespace_path.as_path(),
            None::<&str>,
            MsFlags::MS_BIND,
            None::<&str>,
        ) {
            Ok(()) | Err(Errno::EBUSY) => Ok(()),
            Err(err) => Err(err.into()),
        }
    })();

    let _ = done_tx.send(());
    child.join().map_err(|_| Error::ThreadPanic)?;

    if bind_result.is_err() {
        let _ = remove_file(&namespace_path);
    }
    bind_result?;
    Ok(namespace_path)
}

pub(crate) fn cleanup_for_ship(ship_id: &str) -> Result<(), Error> {
    let namespace_path = path_for_ship(ship_id);

    match umount2(&namespace_path, MntFlags::empty()) {
        Ok(()) => {}
        Err(Errno::EINVAL | Errno::ENOENT) => {}
        Err(Errno::EBUSY) => {
            warn!(
                "Normal umount2 returned EBUSY for mntns '{}'; falling back to MNT_DETACH",
                namespace_path.display()
            );
            umount2(&namespace_path, MntFlags::MNT_DETACH)?;
        }
        Err(err) => return Err(err.into()),
    }

    match remove_file(&namespace_path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }

    let Some(parent) = namespace_path.parent() else {
        return Err(Error::NamespacePathHasNoParent(
            namespace_path.display().to_string(),
        ));
    };
    match remove_dir(parent) {
        Ok(()) => {}
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
            ) || err.raw_os_error() == Some(nix::libc::EBUSY) => {}
        Err(err) => return Err(err.into()),
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::path_for_ship;

    #[test]
    fn can_plan_mount_namespace_path() {
        assert_eq!(
            path_for_ship("ship-uid").display().to_string(),
            "/var/run/tugboat/mntns/ship-uid"
        );
    }

    #[test]
    fn mount_propagation_matches_longest_prefix() {
        let mountinfo = "\
36 35 98:0 / / rw,relatime shared:1 - ext4 /dev/sda1 rw
52 36 0:20 / /var/lib/tugboat rw,relatime - tmpfs tmpfs rw
";
        assert!(super::mount_propagation_supports_sharing(
            mountinfo,
            "/var/run/tugboat/mntns/ship-1"
        ));
        assert!(!super::mount_propagation_supports_sharing(
            mountinfo,
            "/var/lib/tugboat/csi/ship-1/vol"
        ));
    }

    #[test]
    fn mount_propagation_prefers_later_overmount() {
        let mountinfo = "\
36 35 98:0 / / rw,relatime shared:1 - ext4 /dev/sda1 rw
52 36 0:20 / /var/lib/tugboat rw,relatime shared:2 - tmpfs tmpfs rw
53 52 0:21 / /var/lib/tugboat rw,relatime - tmpfs tmpfs rw
";
        assert!(!super::mount_propagation_supports_sharing(
            mountinfo,
            "/var/lib/tugboat/csi/ship-1/vol"
        ));
    }
}
