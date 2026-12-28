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

use std::time::Duration;

fn default_state_dir() -> String {
    "/var/lib/tugboat-agent/cni".to_string()
}

fn default_command_timeout_seconds() -> u64 {
    30
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct CniOperatorConfig {
    #[serde(default)]
    pub(crate) location: LocationConfig,
    #[serde(default = "default_state_dir")]
    pub state_dir: String,
    #[serde(default = "default_command_timeout_seconds")]
    pub command_timeout_seconds: u64,
}

impl Default for CniOperatorConfig {
    fn default() -> Self {
        Self {
            location: LocationConfig::default(),
            state_dir: default_state_dir(),
            command_timeout_seconds: default_command_timeout_seconds(),
        }
    }
}

#[derive(Debug, Clone, serde::Deserialize)]
pub(crate) struct LocationConfig {
    pub(crate) bin: String,
    pub(crate) config: String,
    pub(crate) netns: String,
}

impl Default for LocationConfig {
    fn default() -> Self {
        Self {
            bin: "/opt/cni/bin".to_string(),
            config: "/etc/cni/net.d".to_string(),
            netns: "/var/run/netns".to_string(),
        }
    }
}

impl CniOperatorConfig {
    pub fn with_locations(bin: String, config: String, netns: String, state_dir: String) -> Self {
        Self {
            location: LocationConfig { bin, config, netns },
            state_dir,
            command_timeout_seconds: default_command_timeout_seconds(),
        }
    }

    pub fn bin_dir(&self) -> &str {
        &self.location.bin
    }

    pub fn config_dir(&self) -> &str {
        &self.location.config
    }

    pub fn netns_dir(&self) -> &str {
        &self.location.netns
    }

    pub fn state_dir(&self) -> &str {
        &self.state_dir
    }

    pub fn command_timeout(&self) -> Duration {
        Duration::from_secs(self.command_timeout_seconds.max(1))
    }
}
