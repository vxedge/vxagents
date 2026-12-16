# vxagents

Lightweight Rust measurement agents for vxedge experiments: RTT/jitter/loss probes, rate-accurate traffic generation, and Prometheus exporters. They are built not to perturb what they measure. Agents are started per experiment by `vxedged`; they are not baked into guest images.

[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![CI](https://github.com/vxedge/vxagents/actions/workflows/ci.yml/badge.svg)](https://github.com/vxedge/vxagents/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/tag/vxedge/vxagents?label=release)](https://github.com/vxedge/vxagents/tags)

`vxagents` holds the measurement agents of vxedge, a virtual vehicle with environmental parity, for packaged, measured SDV experiments. Every result ships with the manifest and image digests that produced it.

## Crates

| Crate | What |
|---|---|
| `vxprobe` | Paced UDP probes plus a reflector. Reports RTT percentiles, jitter and loss, and can serve live Prometheus metrics |
| `vxtraffic` | Rate-accurate load generator backing `TrafficService` profiles (pps, bandwidth, payload) |
| `vxcangw` | Gateway of a CAN FD zone bus: routes the listed frames, and no others, between a bus and IEEE 1722 ACF-CAN in UDP. Also the test ECU (`echo`) and the round-trip probe (`probe`) |
| `vxagent-common` | Shared timestamping, histogram and exporter helpers |

## Quickstart

```bash
cargo build --workspace
cargo test --workspace            # includes a loopback end-to-end probe test

# reflector in one terminal, sender in another
./target/debug/vxprobe reflect --help
./target/debug/vxprobe send --help
```

The gateway's tests over a real `vxcan` bus run without root, in namespaces of their own. The commands are at the top
of [`crates/vxcangw/tests/netns.rs`](crates/vxcangw/tests/netns.rs).

## What it measures

vxprobe produces every latency, jitter and loss number in
[`docs/RESULTS.md`](https://github.com/vxedge/docs/blob/main/RESULTS.md) (p50/p95/p99 per
slice, 1000 pps × 60 s per point). Probes use userspace monotonic clocks; kernel timestamps
(SO_TIMESTAMPING) are not supported today.

`vxcangw probe` is a message-path test: it times a CAN request and its reply from the uplink side, through the gateway
and the bus to an ECU and back. The request carries a sequence number and filler, so the ECU must run a program that
copies them into its reply, as `vxcangw echo` does. Its numbers say nothing about how fast an ECU's software reacts. The
bus is a Linux `vxcan` pair, which has no bit timing, arbitration, bus load or electrical faults, so its numbers are not
those of a physical bus. No campaign has measured it yet.

## Links

- Site: <https://vxedge.dev>
- Architecture: [`docs/ARCHITECTURE.md`](https://github.com/vxedge/docs/blob/main/ARCHITECTURE.md)
- Results: [`docs/RESULTS.md`](https://github.com/vxedge/docs/blob/main/RESULTS.md)
- Contributing: [CONTRIBUTING](https://github.com/vxedge/.github/blob/main/CONTRIBUTING.md) · Security: [SECURITY](https://github.com/vxedge/.github/blob/main/SECURITY.md)
- License: Apache-2.0 ([`LICENSE`](LICENSE))
