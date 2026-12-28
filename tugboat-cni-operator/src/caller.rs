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

use crate::Error;
use crate::spec::{CniErrorResult, validate_plugin_type};
use nix::errno::Errno;
use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
use nix::unistd::geteuid;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::{Duration, timeout};
use tracing::debug;

#[derive(Debug, Clone)]
pub(crate) struct CniCaller {
    bin_path: PathBuf,
    command_timeout: Duration,
}

impl CniCaller {
    const MAX_CAPTURE_BYTES: usize = 64 * 1024;

    pub(crate) fn new(bin_path: impl AsRef<Path>, command_timeout: Duration) -> Self {
        Self {
            bin_path: bin_path.as_ref().to_path_buf(),
            command_timeout,
        }
    }

    async fn read_bounded<R>(reader: &mut R, cap: usize, context: &str) -> Result<Vec<u8>, Error>
    where
        R: tokio::io::AsyncRead + Unpin,
    {
        let mut out = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) => break,
                Ok(n) => {
                    if out.len().saturating_add(n) > cap {
                        return Err(Error::OutputTooLarge {
                            context: context.to_string(),
                            limit: cap,
                        });
                    }
                    out.extend_from_slice(&chunk[..n]);
                }
                Err(err) => return Err(Error::Io(err)),
            }
        }
        Ok(out)
    }

    pub(crate) fn resolve_and_validate_binary(&self, cni_type: &str) -> Result<PathBuf, Error> {
        validate_plugin_binary(&self.bin_path, cni_type)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn call(
        &self,
        command: &str,
        container_id: &str,
        netns_path: &str,
        iface_name: &str,
        cni_type: &str,
        cni_args: &str,
        stdin_json: Vec<u8>,
    ) -> Result<Vec<u8>, Error> {
        let (_binary_path, binary_file) =
            open_and_validate_plugin_binary(&self.bin_path, cni_type)?;
        let raw_fd = binary_file.as_raw_fd();
        let context = format!("{cni_type} {command}");
        debug!(
            "Executing CNI command '{}' for type '{}' container '{}' iface '{}' netns '{}'",
            command, cni_type, container_id, iface_name, netns_path
        );

        // Execute the exact validated inode via /proc/self/fd/{raw_fd} to eliminate
        // path-based TOCTOU between validation and exec while still supporting #! scripts.
        let mut cmd = Command::new(format!("/proc/self/fd/{raw_fd}"));
        cmd.env("CNI_COMMAND", command)
            .env("CNI_CONTAINERID", container_id)
            .env("CNI_NETNS", netns_path)
            .env("CNI_IFNAME", iface_name)
            .env("CNI_PATH", &self.bin_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if !cni_args.is_empty() {
            cmd.env("CNI_ARGS", cni_args);
        }
        // Clear FD_CLOEXEC only in the forked child right before exec.
        // SAFETY: `fcntl(F_SETFD, 0)` is async-signal-safe and `raw_fd` is kept alive
        // by `binary_file` until `cmd.spawn()` returns.
        unsafe {
            cmd.pre_exec(move || {
                fcntl(
                    std::os::fd::BorrowedFd::borrow_raw(raw_fd),
                    FcntlArg::F_SETFD(FdFlag::empty()),
                )
                .map_err(|e| std::io::Error::from_raw_os_error(e as i32))?;
                Ok(())
            });
        }

        let mut child = cmd.spawn()?;
        drop(binary_file);
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| Error::InvalidConfiguration("stdin is not piped".to_string()))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| Error::InvalidConfiguration("stdout is not piped".to_string()))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| Error::InvalidConfiguration("stderr is not piped".to_string()))?;

        let write_task = tokio::spawn(async move {
            let _ = stdin.write_all(&stdin_json).await;
            let _ = stdin.shutdown().await;
        });
        let stdout_ctx = format!("{context} stdout");
        let stderr_ctx = format!("{context} stderr");
        let stdout_task = tokio::spawn(async move {
            Self::read_bounded(&mut stdout, Self::MAX_CAPTURE_BYTES, &stdout_ctx).await
        });
        let stderr_task = tokio::spawn(async move {
            Self::read_bounded(&mut stderr, Self::MAX_CAPTURE_BYTES, &stderr_ctx).await
        });

        let status = match timeout(self.command_timeout, child.wait()).await {
            Ok(Ok(status)) => status,
            Ok(Err(e)) => {
                let _ = write_task.await;
                return Err(Error::Io(e));
            }
            Err(_) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                write_task.abort();
                stdout_task.abort();
                stderr_task.abort();
                return Err(Error::CommandTimeout(context));
            }
        };

        let _ = write_task.await;
        let stdout_bytes = stdout_task
            .await
            .map_err(|err| Error::Io(std::io::Error::other(err.to_string())))??;
        let stderr_bytes = stderr_task
            .await
            .map_err(|err| Error::Io(std::io::Error::other(err.to_string())))??;

        if status.success() {
            Ok(stdout_bytes)
        } else {
            if let Ok(err_res) = serde_json::from_slice::<CniErrorResult>(&stdout_bytes) {
                return Err(Error::PluginError {
                    plugin: cni_type.to_string(),
                    result: err_res,
                });
            }
            Err(Error::CommandFailed(
                status,
                String::from_utf8_lossy(&stdout_bytes).to_string(),
                String::from_utf8_lossy(&stderr_bytes).to_string(),
            ))
        }
    }
}

pub(crate) fn validate_plugin_binary(bin_dir: &Path, cni_type: &str) -> Result<PathBuf, Error> {
    let (path, _file) = open_and_validate_plugin_binary(bin_dir, cni_type)?;
    Ok(path)
}

pub(crate) fn open_and_validate_plugin_binary(
    bin_dir: &Path,
    cni_type: &str,
) -> Result<(PathBuf, File), Error> {
    validate_plugin_type(cni_type)?;
    let canonical_bin_dir =
        std::fs::canonicalize(bin_dir).map_err(|err| Error::InvalidPluginBinary {
            plugin: cni_type.to_string(),
            reason: format!(
                "cannot canonicalize CNI bin dir '{}': {err}",
                bin_dir.display()
            ),
        })?;
    let euid = geteuid().as_raw();
    let dir_meta = std::fs::metadata(&canonical_bin_dir)?;
    let dir_mode = dir_meta.permissions().mode();
    if dir_meta.uid() != 0 && dir_meta.uid() != euid {
        return Err(Error::InvalidPluginBinary {
            plugin: cni_type.to_string(),
            reason: format!(
                "CNI bin dir '{}' must be owned by root or current euid ({euid})",
                canonical_bin_dir.display()
            ),
        });
    }
    if dir_mode & 0o022 != 0 {
        return Err(Error::InvalidPluginBinary {
            plugin: cni_type.to_string(),
            reason: format!(
                "CNI bin dir '{}' has unsafe write permissions ({dir_mode:#o}); must not be group/other writable",
                canonical_bin_dir.display()
            ),
        });
    }

    let flags = (OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC).bits();
    let candidate = canonical_bin_dir.join(cni_type);
    let (resolved_path, file) = match OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(&candidate)
    {
        Ok(file) => (candidate, file),
        Err(err) if err.raw_os_error() == Some(Errno::ELOOP as i32) => {
            // Allow symlinks only if they resolve inside `canonical_bin_dir`.
            let canonical_plugin =
                std::fs::canonicalize(&candidate).map_err(|e| Error::InvalidPluginBinary {
                    plugin: cni_type.to_string(),
                    reason: format!(
                        "plugin binary '{}' not accessible: {e}",
                        candidate.display()
                    ),
                })?;
            if !canonical_plugin.starts_with(&canonical_bin_dir) {
                return Err(Error::InvalidPluginBinary {
                    plugin: cni_type.to_string(),
                    reason: format!(
                        "resolved path '{}' escapes bin dir '{}'",
                        canonical_plugin.display(),
                        canonical_bin_dir.display()
                    ),
                });
            }
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(flags)
                .open(&canonical_plugin)
                .map_err(|e| Error::InvalidPluginBinary {
                    plugin: cni_type.to_string(),
                    reason: format!(
                        "cannot open plugin binary '{}': {e}",
                        canonical_plugin.display()
                    ),
                })?;
            (canonical_plugin, file)
        }
        Err(err) => {
            return Err(Error::InvalidPluginBinary {
                plugin: cni_type.to_string(),
                reason: format!(
                    "plugin binary '{}' not accessible: {err}",
                    candidate.display()
                ),
            });
        }
    };

    // fstat the opened fd directly (no path re-lookup).
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(Error::InvalidPluginBinary {
            plugin: cni_type.to_string(),
            reason: "plugin path is not a regular file".to_string(),
        });
    }
    if metadata.uid() != 0 && metadata.uid() != euid {
        return Err(Error::InvalidPluginBinary {
            plugin: cni_type.to_string(),
            reason: format!(
                "plugin binary '{}' must be owned by root or current euid ({euid})",
                resolved_path.display()
            ),
        });
    }
    let mode = metadata.permissions().mode();
    if mode & 0o111 == 0 {
        return Err(Error::InvalidPluginBinary {
            plugin: cni_type.to_string(),
            reason: "plugin binary is not executable".to_string(),
        });
    }
    if mode & 0o022 != 0 {
        return Err(Error::InvalidPluginBinary {
            plugin: cni_type.to_string(),
            reason: format!(
                "plugin binary has unsafe write permissions ({mode:#o}); must not be group/other writable"
            ),
        });
    }
    Ok((resolved_path, file))
}
