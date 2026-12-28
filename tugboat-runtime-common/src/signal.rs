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

use nix::libc::{S_IRUSR, S_IWUSR};
use nix::sys::stat::Mode;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use tracing::{debug, info};

use crate::Error;
use crate::pre::ensure_runtime_state_dir;
use crate::validate::validate_safe_id;

fn create_fifo_path(container_id: &str) -> Result<PathBuf, Error> {
    validate_safe_id(container_id, "container_id")?;
    Ok(ensure_runtime_state_dir()?.join(format!("{container_id}-exec.fifo")))
}

pub fn create_signal_fifo(container_id: &str) -> Result<(), Error> {
    debug!("Create fifo for signal. id = {container_id}");
    let path = create_fifo_path(container_id)?;

    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }

    nix::unistd::mkfifo(&path, Mode::from_bits_truncate(S_IRUSR | S_IWUSR))?;
    info!("FIFO for signal created. path = {path:?}");
    Ok(())
}

pub fn start_signal_using_fifo(container_id: &str) -> Result<(), Error> {
    debug!("Sending signal using fifo. id = {container_id}");
    let path = create_fifo_path(container_id)?;

    let mut file = File::options()
        .write(true)
        .create_new(false)
        .read(false)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(&path)?;
    file.write_all(&[0u8])?;
    file.flush()?;

    info!(
        "Successfully sent signal using fifo. path = {}",
        path.display()
    );
    Ok(())
}

pub fn wait_signal_using_fifo(container_id: &str) -> Result<(), Error> {
    debug!("Waiting signal using fifo. id = {container_id}");
    let path = create_fifo_path(container_id)?;

    info!("Waiting signal using fifo. path = {}", path.display());
    let mut file = File::options()
        .read(true)
        .write(false)
        .create_new(false)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(&path)?;
    let mut buf = [0u8; 1];
    file.read_exact(&mut buf)?;
    info!("Received signal using fifo. path = {}", path.display());

    if let Err(e) = fs::remove_file(&path) {
        tracing::warn!("Failed to remove FIFO '{}': {e}", path.display());
    }

    Ok(())
}
