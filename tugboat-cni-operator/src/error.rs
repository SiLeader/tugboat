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

use crate::spec::CniErrorResult;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Invalid CNI configuration: {0}")]
    InvalidConfiguration(String),
    #[error("Invalid CNI plugin binary '{plugin}': {reason}")]
    InvalidPluginBinary { plugin: String, reason: String },
    #[error("CNI plugin '{plugin}' returned error code {}: {}", result.code, result.msg)]
    PluginError {
        plugin: String,
        result: CniErrorResult,
    },
    #[error("CNI command failed ({0}): stdout={1} stderr={2}")]
    CommandFailed(std::process::ExitStatus, String, String),
    #[error("CNI command timed out: {0}")]
    CommandTimeout(String),
    #[error("CNI command output exceeded {limit} bytes for {context}")]
    OutputTooLarge { context: String, limit: usize },
    #[error("CNI network '{0}' not found")]
    NetworkNotFound(String),
    #[error(
        "CNI version mismatch: requested '{requested}', plugin '{plugin}' supports {supported:?}"
    )]
    VersionMismatch {
        plugin: String,
        requested: String,
        supported: Vec<String>,
    },
    #[error("CNI DEL completed with errors: {errors:?}")]
    ChainDelFailed { errors: Vec<Error> },
}

impl Error {
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::PluginError { result, .. } => result.code == 11,
            Self::CommandTimeout(_) => true,
            Self::ChainDelFailed { errors } => errors.iter().any(Self::is_retryable),
            _ => false,
        }
    }

    pub fn is_container_unknown(&self) -> bool {
        matches!(self, Self::PluginError { result, .. } if result.code == 3)
    }
}
