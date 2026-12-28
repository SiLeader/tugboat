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
use crate::caller::validate_plugin_binary;
use crate::spec::NormalizedConflist;
use std::path::Path;
use tracing::warn;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredNetwork {
    pub file_name: String,
    pub conflist: NormalizedConflist,
    pub plugins: Vec<String>,
}

/// Scan `bin_dir` for valid, executable, non-group/other-writable plugin binaries.
pub fn discover_plugin_binaries(bin_dir: impl AsRef<Path>) -> Result<Vec<String>, Error> {
    let dir = bin_dir.as_ref();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(Error::Io(err)),
    };

    let mut plugins = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        match validate_plugin_binary(dir, &name) {
            Ok(_) => plugins.push(name),
            Err(err) => {
                warn!("Ignoring CNI plugin binary '{name}': {err}");
            }
        }
    }
    plugins.sort();
    plugins.dedup();
    Ok(plugins)
}

/// Scan `config_dir` in lexical order for `.conflist`, `.conf`, and `.json` files.
pub fn discover_networks(config_dir: impl AsRef<Path>) -> Result<Vec<DiscoveredNetwork>, Error> {
    let dir = config_dir.as_ref();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(Error::Io(err)),
    };

    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        let file_name = entry.file_name().to_string_lossy().to_string();
        if file_name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        if !matches!(ext, "conflist" | "conf" | "json") {
            continue;
        }
        files.push((file_name, path));
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut networks = Vec::new();
    for (file_name, path) in files {
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(err) => {
                warn!("Ignoring unreadable CNI config '{}': {err}", path.display());
                continue;
            }
        };
        let conflist = match NormalizedConflist::from_json_str(&raw) {
            Ok(c) => c,
            Err(err) => {
                warn!("Ignoring invalid CNI config '{}': {err}", path.display());
                continue;
            }
        };
        let plugins = match conflist.required_plugins() {
            Ok(p) => p,
            Err(err) => {
                warn!(
                    "Ignoring CNI config '{}' with invalid plugins: {err}",
                    path.display()
                );
                continue;
            }
        };
        networks.push(DiscoveredNetwork {
            file_name,
            conflist,
            plugins,
        });
    }
    Ok(networks)
}

/// Resolve an `existing_network` selector ("default" picks the first valid network lexically).
pub fn resolve_existing_network(
    config_dir: impl AsRef<Path>,
    target: &str,
) -> Result<NormalizedConflist, Error> {
    let trimmed = target.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('.')
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
    {
        return Err(Error::InvalidConfiguration(format!(
            "invalid existing CNI network selector '{target}'"
        )));
    }
    let networks = discover_networks(config_dir)?;
    let found = if trimmed == "default" {
        networks.into_iter().next()
    } else {
        networks.into_iter().find(|n| n.conflist.name == trimmed)
    };
    found
        .map(|n| n.conflist)
        .ok_or_else(|| Error::NetworkNotFound(trimmed.to_string()))
}
