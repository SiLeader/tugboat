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
use crate::spec::{CniSuccessResult, NormalizedConflist, RuntimeConfig};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachedCniState {
    pub ship_id: String,
    pub ifname: String,
    pub tap_name: String,
    pub mac_address: String,
    pub mtu: Option<u16>,
    pub binding_mode: String,
    pub guest_config_mode: String,
    pub conflist: NormalizedConflist,
    pub raw_result: Value,
    pub result: CniSuccessResult,
    #[serde(default)]
    pub pod_namespace: String,
    #[serde(default)]
    pub pod_name: String,
    #[serde(default)]
    pub extra_args: BTreeMap<String, String>,
    #[serde(default)]
    pub runtime_config: Option<RuntimeConfig>,
    #[serde(default)]
    pub network_key: String,
    #[serde(default)]
    pub masquerade_cidr: Option<String>,
}

pub fn state_file_path(state_dir: &Path, ship_id: &str, ifname: &str) -> PathBuf {
    state_dir.join(ship_id).join(format!("{ifname}.json"))
}

pub fn save_state_atomic(state_dir: &Path, state: &AttachedCniState) -> Result<(), Error> {
    let path = state_file_path(state_dir, &state.ship_id, &state.ifname);
    let parent = path.parent().ok_or_else(|| {
        Error::InvalidConfiguration(format!("state path '{}' has no parent", path.display()))
    })?;
    std::fs::create_dir_all(parent)?;

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(
        ".{}.tmp-{}-{}",
        state.ifname,
        std::process::id(),
        seq
    ));

    let write_res = (|| -> Result<(), Error> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        let bytes = serde_json::to_vec_pretty(state)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp_path, &path)?;
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();

    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_res
}

pub fn load_ship_states(state_dir: &Path, ship_id: &str) -> Result<Vec<AttachedCniState>, Error> {
    let dir = state_dir.join(ship_id);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(Error::Io(err)),
    };
    let mut states: Vec<AttachedCniState> = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let bytes = std::fs::read(&path)?;
        states.push(serde_json::from_slice(&bytes)?);
    }
    states.sort_by(|a, b| a.ifname.cmp(&b.ifname));
    Ok(states)
}

pub fn remove_state(state_dir: &Path, ship_id: &str, ifname: &str) -> Result<(), Error> {
    let path = state_file_path(state_dir, ship_id, ifname);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(Error::Io(err)),
    }
    let ship_dir = state_dir.join(ship_id);
    match std::fs::remove_dir(&ship_dir) {
        Ok(()) => {}
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
            ) => {}
        Err(err) => return Err(Error::Io(err)),
    }
    Ok(())
}
