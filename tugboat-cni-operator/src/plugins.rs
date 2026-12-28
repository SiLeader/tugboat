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
use crate::spec::{NormalizedConflist, validate_plugin_type};
use serde_json::Value;
use std::collections::BTreeSet;

/// Pure-JSON extraction of required CNI plugin binary names (`type`, `ipam.type`, `delegate.type`).
pub fn extract_plugins_from_json(value: &Value) -> Result<Vec<String>, Error> {
    let mut out = BTreeSet::new();
    let Some(obj) = value.as_object() else {
        return Err(Error::InvalidConfiguration(
            "CNI configuration must be a JSON object".to_string(),
        ));
    };
    if let Some(plugins_val) = obj.get("plugins") {
        let Some(arr) = plugins_val.as_array() else {
            return Err(Error::InvalidConfiguration(
                "'plugins' must be a JSON array".to_string(),
            ));
        };
        if arr.is_empty() {
            return Err(Error::InvalidConfiguration(
                "CNI conflist must include at least one plugin".to_string(),
            ));
        }
        for plugin in arr {
            extract_single_plugin(plugin, &mut out)?;
        }
    } else {
        extract_single_plugin(value, &mut out)?;
    }
    Ok(out.into_iter().collect())
}

pub fn extract_plugins_from_conflist(conflist: &NormalizedConflist) -> Result<Vec<String>, Error> {
    let mut out = BTreeSet::new();
    for plugin in &conflist.plugins {
        extract_single_plugin(plugin, &mut out)?;
    }
    Ok(out.into_iter().collect())
}

pub(crate) fn validate_nested_plugin_types(plugin: &Value) -> Result<(), Error> {
    let mut dummy = BTreeSet::new();
    extract_single_plugin(plugin, &mut dummy)
}

fn extract_single_plugin(value: &Value, out: &mut BTreeSet<String>) -> Result<(), Error> {
    let Some(obj) = value.as_object() else {
        return Err(Error::InvalidConfiguration(
            "CNI plugin entry must be a JSON object".to_string(),
        ));
    };
    let Some(plugin_type) = obj.get("type").and_then(Value::as_str) else {
        return Err(Error::InvalidConfiguration(
            "CNI plugin entry missing string 'type'".to_string(),
        ));
    };
    validate_plugin_type(plugin_type)?;
    out.insert(plugin_type.to_string());

    if let Some(ipam_type) = obj
        .get("ipam")
        .and_then(Value::as_object)
        .and_then(|ipam| ipam.get("type"))
        .and_then(Value::as_str)
    {
        validate_plugin_type(ipam_type)?;
        out.insert(ipam_type.to_string());
    }

    if let Some(delegate) = obj.get("delegate") {
        let Some(delegate_obj) = delegate.as_object() else {
            return Err(Error::InvalidConfiguration(
                "CNI delegate must be a JSON object".to_string(),
            ));
        };
        if let Some(delegate_type) = delegate_obj.get("type").and_then(Value::as_str) {
            validate_plugin_type(delegate_type)?;
            out.insert(delegate_type.to_string());
        } else if plugin_type == "flannel" {
            out.insert("bridge".to_string());
        }
        if let Some(ipam_type) = delegate_obj
            .get("ipam")
            .and_then(Value::as_object)
            .and_then(|ipam| ipam.get("type"))
            .and_then(Value::as_str)
        {
            validate_plugin_type(ipam_type)?;
            out.insert(ipam_type.to_string());
        }
    } else if plugin_type == "flannel" {
        out.insert("bridge".to_string());
    }

    Ok(())
}
