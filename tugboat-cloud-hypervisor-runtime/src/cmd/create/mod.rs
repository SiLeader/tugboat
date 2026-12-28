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

use crate::CloudHypervisorVmConfig;
use crate::execute::run;
use clap::Parser;
use tugboat_runtime_common::config::load_config;
use tugboat_runtime_common::pre::{
    create_and_enter_to_network_namespace_in, daemonize_with_pid_file, enter_mount_namespace,
    runtime_pid_path,
};
use tugboat_runtime_common::signal::{create_signal_fifo, wait_signal_using_fifo};
use tugboat_vm_runtime_interface::run::VmRunRequest;

#[derive(Debug, Parser)]
pub(crate) struct CreateArgs {
    #[arg(help = "Path to the VM config file")]
    config: String,
}

pub(crate) fn prepare(args: &CreateArgs) -> Result<VmRunRequest, crate::Error> {
    let config = load_config::<VmRunRequest>(args.config.clone())?;
    enter_mount_namespace(&config.id)?;
    create_and_enter_to_network_namespace_in(&config.id, config.netns_dir.as_deref())?;
    create_signal_fifo(&config.id)?;
    let pid_file = runtime_pid_path(&config.id)?;
    daemonize_with_pid_file(Some(&pid_file))?;
    wait_signal_using_fifo(&config.id)?;
    Ok(config)
}

pub(crate) async fn create(
    vm: CloudHypervisorVmConfig,
    config: VmRunRequest,
) -> Result<(), crate::Error> {
    run(vm, config).await?;
    Ok(())
}
