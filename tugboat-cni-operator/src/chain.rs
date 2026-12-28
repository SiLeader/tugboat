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
use crate::caller::CniCaller;
use crate::spec::{
    CniPodArgs, CniSuccessResult, CniVersionResult, NormalizedConflist, RuntimeConfig,
    parse_semver, plugin_type_of,
};
use serde_json::Value;
use tracing::warn;

fn build_plugin_stdin(
    plugin: &Value,
    conflist: &NormalizedConflist,
    prev_result: Option<&Value>,
    runtime_config: Option<&RuntimeConfig>,
) -> Result<Vec<u8>, Error> {
    let mut obj = plugin
        .as_object()
        .cloned()
        .ok_or_else(|| Error::InvalidConfiguration("CNI plugin entry must be an object".into()))?;
    obj.insert(
        "cniVersion".to_string(),
        Value::String(conflist.cni_version.clone()),
    );
    obj.insert("name".to_string(), Value::String(conflist.name.clone()));
    if let Some(prev) = prev_result {
        obj.insert("prevResult".to_string(), prev.clone());
    }
    if let Some(rc) = runtime_config
        && let Some(filtered) = rc.filtered_for_capabilities(plugin)
    {
        obj.insert("runtimeConfig".to_string(), Value::Object(filtered));
    }
    Ok(serde_json::to_vec(&Value::Object(obj))?)
}

pub(crate) async fn add_chain(
    caller: &CniCaller,
    container_id: &str,
    netns_path: &str,
    ifname: &str,
    conflist: &NormalizedConflist,
    pod_args: &CniPodArgs,
    runtime_config: Option<&RuntimeConfig>,
) -> Result<(Value, CniSuccessResult), Error> {
    let cni_args = pod_args.format_env()?;
    let mut prev_result: Option<Value> = None;

    for (idx, plugin) in conflist.plugins.iter().enumerate() {
        let plugin_type = match plugin_type_of(plugin) {
            Ok(t) => t,
            Err(err) => {
                rollback_add_chain(
                    caller,
                    container_id,
                    netns_path,
                    ifname,
                    conflist,
                    idx,
                    prev_result.as_ref(),
                    &cni_args,
                    runtime_config,
                )
                .await;
                return Err(err);
            }
        };
        let stdin_json =
            match build_plugin_stdin(plugin, conflist, prev_result.as_ref(), runtime_config) {
                Ok(bytes) => bytes,
                Err(err) => {
                    rollback_add_chain(
                        caller,
                        container_id,
                        netns_path,
                        ifname,
                        conflist,
                        idx,
                        prev_result.as_ref(),
                        &cni_args,
                        runtime_config,
                    )
                    .await;
                    return Err(err);
                }
            };

        if let Some(ipam_type) = plugin
            .get("ipam")
            .and_then(|v| v.get("type"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            && let Err(err) = caller.resolve_and_validate_binary(ipam_type)
        {
            rollback_add_chain(
                caller,
                container_id,
                netns_path,
                ifname,
                conflist,
                idx,
                prev_result.as_ref(),
                &cni_args,
                runtime_config,
            )
            .await;
            return Err(err);
        }

        let out = match caller
            .call(
                "ADD",
                container_id,
                netns_path,
                ifname,
                plugin_type,
                &cni_args,
                stdin_json,
            )
            .await
        {
            Ok(bytes) => bytes,
            Err(err) => {
                rollback_add_chain(
                    caller,
                    container_id,
                    netns_path,
                    ifname,
                    conflist,
                    idx,
                    prev_result.as_ref(),
                    &cni_args,
                    runtime_config,
                )
                .await;
                return Err(err);
            }
        };

        if !out.iter().all(u8::is_ascii_whitespace) {
            let parsed: Value = match serde_json::from_slice(&out) {
                Ok(v) => v,
                Err(err) => {
                    // Roll back including the current plugin `idx` since ADD succeeded.
                    rollback_add_chain(
                        caller,
                        container_id,
                        netns_path,
                        ifname,
                        conflist,
                        idx + 1,
                        prev_result.as_ref(),
                        &cni_args,
                        runtime_config,
                    )
                    .await;
                    return Err(err.into());
                }
            };
            prev_result = Some(parsed);
        }
    }

    let raw_result = prev_result.unwrap_or_else(|| serde_json::json!({}));
    let raw_bytes = serde_json::to_vec(&raw_result)?;
    let parsed_result = match CniSuccessResult::from_json_bytes(&raw_bytes) {
        Ok(parsed) => parsed,
        Err(err) => {
            rollback_add_chain(
                caller,
                container_id,
                netns_path,
                ifname,
                conflist,
                conflist.plugins.len(),
                Some(&raw_result),
                &cni_args,
                runtime_config,
            )
            .await;
            return Err(err);
        }
    };
    Ok((raw_result, parsed_result))
}

#[allow(clippy::too_many_arguments)]
async fn rollback_add_chain(
    caller: &CniCaller,
    container_id: &str,
    netns_path: &str,
    ifname: &str,
    conflist: &NormalizedConflist,
    executed_count: usize,
    prev_result: Option<&Value>,
    cni_args: &str,
    runtime_config: Option<&RuntimeConfig>,
) {
    let inject_prev = parse_semver(&conflist.cni_version)
        .is_ok_and(|ver| ver >= (0, 4, 0))
        .then_some(prev_result)
        .flatten();
    for rollback_idx in (0..executed_count).rev() {
        let rb_plugin = &conflist.plugins[rollback_idx];
        let Ok(rb_type) = plugin_type_of(rb_plugin) else {
            continue;
        };
        let Ok(rb_stdin) = build_plugin_stdin(rb_plugin, conflist, inject_prev, runtime_config)
        else {
            continue;
        };
        if let Err(rb_err) = caller
            .call(
                "DEL",
                container_id,
                netns_path,
                ifname,
                rb_type,
                cni_args,
                rb_stdin,
            )
            .await
        {
            warn!(
                "CNI rollback DEL failed for plugin '{rb_type}' on container '{container_id}' iface '{ifname}': {rb_err}"
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn del_chain(
    caller: &CniCaller,
    container_id: &str,
    netns_path: &str,
    ifname: &str,
    conflist: &NormalizedConflist,
    last_result: Option<&Value>,
    pod_args: &CniPodArgs,
    runtime_config: Option<&RuntimeConfig>,
) -> Result<(), Error> {
    let cni_args = pod_args.format_env()?;
    let effective_netns = if !netns_path.is_empty() && std::path::Path::new(netns_path).exists() {
        netns_path
    } else {
        ""
    };
    let pass_prev = parse_semver(&conflist.cni_version).is_ok_and(|ver| ver >= (0, 4, 0));

    let mut errors: Vec<Error> = Vec::new();
    for plugin in conflist.plugins.iter().rev() {
        let plugin_type = match plugin_type_of(plugin) {
            Ok(t) => t,
            Err(err) => {
                errors.push(err);
                continue;
            }
        };
        let inject_prev = if pass_prev { last_result } else { None };
        let stdin_json = match build_plugin_stdin(plugin, conflist, inject_prev, runtime_config) {
            Ok(bytes) => bytes,
            Err(err) => {
                errors.push(err);
                continue;
            }
        };

        if let Some(ipam_type) = plugin
            .get("ipam")
            .and_then(|v| v.get("type"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            && let Err(err) = caller.resolve_and_validate_binary(ipam_type)
        {
            errors.push(err);
            continue;
        }

        match caller
            .call(
                "DEL",
                container_id,
                effective_netns,
                ifname,
                plugin_type,
                &cni_args,
                stdin_json,
            )
            .await
        {
            Ok(_) => {}
            Err(err) if err.is_container_unknown() => {
                // CNI error code 3 (Container unknown): treat as idempotent success.
            }
            Err(err) => {
                warn!(
                    "CNI DEL failed for plugin '{plugin_type}' container '{container_id}' iface '{ifname}': {err}"
                );
                errors.push(err);
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(Error::ChainDelFailed { errors })
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn check_chain(
    caller: &CniCaller,
    container_id: &str,
    netns_path: &str,
    ifname: &str,
    conflist: &NormalizedConflist,
    last_result: Option<&Value>,
    pod_args: &CniPodArgs,
    runtime_config: Option<&RuntimeConfig>,
) -> Result<(), Error> {
    if conflist.disable_check || parse_semver(&conflist.cni_version)? < (0, 4, 0) {
        return Ok(());
    }
    let cni_args = pod_args.format_env()?;
    for plugin in &conflist.plugins {
        let plugin_type = plugin_type_of(plugin)?;
        let stdin_json = build_plugin_stdin(plugin, conflist, last_result, runtime_config)?;
        caller
            .call(
                "CHECK",
                container_id,
                netns_path,
                ifname,
                plugin_type,
                &cni_args,
                stdin_json,
            )
            .await?;
    }
    Ok(())
}

pub(crate) async fn version_plugin(
    caller: &CniCaller,
    plugin_type: &str,
) -> Result<CniVersionResult, Error> {
    let out = caller
        .call("VERSION", "", "", "", plugin_type, "", b"{}".to_vec())
        .await?;
    Ok(serde_json::from_slice(&out)?)
}
