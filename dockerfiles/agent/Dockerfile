# Copyright 2025- SiLeader (Cerussite).
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

FROM docker.io/library/rust:1.92-bookworm AS builder

RUN apt-get update && apt-get install -y protobuf-compiler openssl libssl-dev

WORKDIR /work

COPY . .

RUN --mount=type=cache,target=/work/target \
    --mount=type=cache,target=/work/.cargo \
    cargo build --release --package tugboat-agent && \
    cargo build --release --package tugboat-qemu-runtime && \
    cargo build --release --package tugboat-cloud-hypervisor-runtime && \
    cp /work/target/release/tugboat-agent /tugboat-agent && \
    cp /work/target/release/tugboat-qemu-runtime /tugboat-qemu-runtime && \
    cp /work/target/release/tugboat-cloud-hypervisor-runtime /tugboat-cloud-hypervisor-runtime

FROM debian:bookworm-slim AS cni-download

RUN apt-get update && apt-get install -y wget

WORKDIR /work

RUN wget https://github.com/containernetworking/plugins/releases/download/v1.9.0/cni-plugins-linux-amd64-v1.9.0.tgz && \
    echo '58c03705426e929658f45a851df15a86d06ef680cacbf3f2dc127731ca265c28  cni-plugins-linux-amd64-v1.9.0.tgz' > plugin.sum && \
    sha256sum --check plugin.sum && \
    mkdir /plugins && \
    tar --no-same-owner -xzvf cni-plugins-linux-amd64-v1.9.0.tgz -C /plugins

RUN wget https://github.com/flannel-io/flannel/releases/download/v0.28.2/flannel-v0.28.2-linux-amd64.tar.gz && \
    echo 'dda1d5120ae6678666eef492531a7ad04492f80bd7740e5f9739908ef12f1bee  flannel-v0.28.2-linux-amd64.tar.gz' > flannel.sum && \
    sha256sum --check flannel.sum && \
    tar --no-same-owner -xzvf flannel-v0.28.2-linux-amd64.tar.gz -C /plugins

FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y qemu-system qemu-utils && \
    apt-get clean && \
    rm -rf /var/lib/apt/lists/*

COPY --from=builder /tugboat-agent /usr/bin/tugboat-agent
COPY --from=builder /tugboat-qemu-runtime /usr/bin/tugboat-qemu-runtime
COPY --from=builder /tugboat-cloud-hypervisor-runtime /usr/bin/tugboat-cloud-hypervisor-runtime
COPY --from=cni-download /plugins/ /opt/cni/bin/
COPY ./dockerfiles/agent/entrypoint.sh /

ENTRYPOINT ["/entrypoint.sh"]
CMD ["/usr/bin/tugboat-agent"]
