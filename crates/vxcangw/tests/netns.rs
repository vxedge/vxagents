//! Integration tests over a real `vxcan` pair: an ECU namespace on the bus, a gateway namespace
//! between the bus and a veth, and an uplink namespace where the probe runs.
//!
//! They need no root. Everything happens in a user, mount and network namespace of its own, so
//! the host's network is never touched. The `vxcan` and `can_raw` modules must be loaded already,
//! and `can-utils` and iproute2 installed.
//!
//! Run with:
//!   BIN=$(cargo test -p vxcangw --test netns --no-run --message-format=json \
//!     | jq -r 'select(.target.name=="netns" and .executable) | .executable')
//!   podman unshare unshare -nm sh -ec 'mount -t tmpfs tmpfs /run; mkdir /run/netns; \
//!     exec "$0" --ignored --nocapture --test-threads 1' "$BIN"
//!
//! The Open1722 test also needs `OPEN1722_ACF_CAN`, the directory of its built Linux ACF-CAN
//! example `acf-can-bridge`, from commit `b695f712`.

#![cfg(target_os = "linux")]

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const COMMAND: &str = "WindowCommand=0x100:std:fd:64";
const STATUS: &str = "WindowStatus=0x101:std:fd:64";
const STREAMS: [&str; 4] = ["--to-bus-stream", "0xa1", "--from-bus-stream", "0xb2"];
const METRICS: &str = "127.0.0.1:17221";

fn sh(script: &str) -> String {
    let out = Command::new("sh").args(["-ec", script]).output().unwrap();
    assert!(
        out.status.success(),
        "{script}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A started program, killed if the test fails before it is stopped.
struct Running(Child);

impl Running {
    fn start(ns: &str, program: &[&str]) -> Self {
        let child = Command::new("ip")
            .args(["netns", "exec", ns])
            .args(program)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Self(child)
    }

    /// Stop it as a container is stopped, and return what it printed.
    fn stop(mut self) -> String {
        sh(&format!("kill -TERM {}", self.0.id()));
        self.finish()
    }

    fn finish(&mut self) -> String {
        let mut out = String::new();
        self.0
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        self.0.wait().unwrap();
        out
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The three namespaces, removed on drop.
struct Bench;

impl Bench {
    fn new() -> Self {
        let links = sh("ip -o link | wc -l");
        assert_eq!(
            links.trim(),
            "1",
            "run this in a network namespace of its own"
        );
        sh(
            "for n in ecu gw up; do ip netns add $n; ip -n $n link set lo up; done
            ip link add eth0 netns gw type veth peer name eth0 netns up
            ip -n gw addr add 10.101.0.11/24 dev eth0; ip -n gw link set eth0 up
            ip -n up addr add 10.101.0.1/24 dev eth0; ip -n up link set eth0 up",
        );
        Self::bus();
        Self
    }

    fn bus() {
        sh("ip link add va mtu 72 type vxcan peer name vb mtu 72
            ip link set va netns gw name can0; ip link set vb netns ecu name can0
            ip -n gw link set can0 up; ip -n ecu link set can0 up");
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        sh("for n in ecu gw up; do ip netns del $n; done
            while ip link show type vxcan | grep -q .; do sleep 0.05; done");
    }
}

fn vxcangw() -> &'static str {
    env!("CARGO_BIN_EXE_vxcangw")
}

fn gateway() -> Running {
    let mut command = vec![vxcangw(), "run", "--interface", "can0"];
    command.extend(["--local", "10.101.0.11:17220", "--peer", "10.101.0.1:17220"]);
    command.extend(STREAMS);
    command.extend([
        "--to-bus",
        COMMAND,
        "--from-bus",
        STATUS,
        "--metrics",
        METRICS,
    ]);
    let running = Running::start("gw", &command);
    wait("the gateway's sockets", || {
        // Three sockets on the bus need a moment, and CAN sockets are listed per interface.
        sh(
            "ip netns exec gw cat /proc/net/can/rcvlist_all /proc/net/can/rcvlist_sff \
            /proc/net/can/rcvlist_inv 2>/dev/null || true",
        )
        .contains("can0")
    });
    running
}

fn echo() -> Running {
    let mut command = vec![vxcangw(), "echo", "--interface", "can0"];
    command.extend(["--request", COMMAND, "--reply", STATUS]);
    Running::start("ecu", &command)
}

fn probe(pps: &str, seconds: &str) -> serde_json::Value {
    let mut command = vec![vxcangw(), "probe", "--local", "10.101.0.1:17220"];
    command.extend(["--gateway", "10.101.0.11:17220", "--timeout-ms", "300"]);
    command.extend(STREAMS);
    command.extend(["--request", COMMAND, "--reply", STATUS]);
    command.extend(["--pps", pps, "--duration-s", seconds]);
    let out = Running::start("up", &command).finish();
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"))
}

fn wait(what: &str, ready: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// One counter of the running gateway, read from its metrics.
fn metric(series: &str) -> u64 {
    let text = sh(&format!(
        "ip netns exec gw curl -sf --max-time 2 http://{METRICS}/metrics"
    ));
    let line = text.lines().find(|l| l.starts_with(series));
    let value = line.and_then(|l| l.rsplit(' ').next()?.parse().ok());
    value.unwrap_or_else(|| panic!("no {series} in\n{text}"))
}

fn dropped(reason: &str) -> u64 {
    metric(&format!(
        "vxcangw_dropped_total{{direction=\"from_bus\",reason=\"{reason}\"}}"
    ))
}

#[test]
#[ignore = "needs its own user, mount and network namespace, the vxcan module, can-utils and curl \
            (see module docs)"]
fn only_listed_frames_cross_and_the_gateway_survives_a_new_bus() {
    let _bench = Bench::new();
    let gw = gateway();
    let ecu = echo();
    std::thread::sleep(Duration::from_millis(200));

    let first = probe("500", "2");
    assert_eq!(first["sent"], 1000, "{first}");
    assert_eq!(
        (&first["lost"], &first["unexpected"]),
        (&0.into(), &0.into()),
        "{first}"
    );
    assert_eq!(
        metric("vxcangw_forwarded_total{direction=\"to_bus\"}"),
        1000
    );
    assert_eq!(
        metric("vxcangw_forwarded_total{direction=\"from_bus\"}"),
        1000
    );
    assert_eq!(
        dropped("not_routed"),
        0,
        "the gateway's own frames are not counted"
    );

    // What the ECU sends beside its one routed message stays on the bus, each under its reason.
    let send = |frame: &str| sh(&format!("ip netns exec ecu cansend can0 {frame}"));
    send("7FF#01");
    send("00000101##1AA"); // the routed number, as an extended id
    send("101#0102030405060708"); // the routed id, as a classic frame
    send("101##1AABB"); // and too short
    send("101#R");
    send("100##1AA"); // a command, in the wrong direction
    wait("the drops", || {
        dropped("not_routed") + dropped("mismatch") + dropped("remote") == 6
    });
    let drops = ["not_routed", "mismatch", "remote", "malformed"].map(dropped);
    assert_eq!(drops, [3, 2, 1, 0]);
    assert_eq!(
        metric("vxcangw_forwarded_total{direction=\"from_bus\"}"),
        1000
    );

    // The ECU's container is recreated: the pair goes, and a new one takes its place. The same
    // two processes carry on.
    sh("ip -n ecu link del can0");
    wait("the old pair to go", || {
        !sh("ip -n gw -br link").contains("can0")
    });
    let without = probe("100", "1");
    assert_eq!(
        (&without["received"], &without["lost"]),
        (&0.into(), &100.into())
    );
    assert_eq!(
        metric("vxcangw_dropped_total{direction=\"to_bus\",reason=\"send_error\"}"),
        100
    );
    Bench::bus();
    wait("the gateway to come back", || {
        metric("vxcangw_reopened_total{direction=\"from_bus\"}") >= 1
    });
    std::thread::sleep(Duration::from_millis(200));
    let after = probe("500", "1");
    assert_eq!(
        (&after["received"], &after["lost"]),
        (&500.into(), &0.into()),
        "{after}"
    );
    // The new socket has its filters, so unlisted frames are still refused.
    send("7FF#01");
    wait("the drop on the new bus", || dropped("not_routed") == 4);

    assert_eq!(ecu.stop(), "");
    let counters: serde_json::Value = serde_json::from_str(&gw.stop()).unwrap();
    assert_eq!(counters["to_bus"]["forwarded"], 1500);
    assert_eq!(counters["to_bus"]["sequence_gaps"], 0);
    assert_eq!(counters["from_bus"]["not_routed"], 4);
}

/// Open1722's examples at the other end of the UDP path, in place of our probe. With `--fd` they
/// write every frame as CAN FD and lose the extended flag of ids below 0x800, so this sends them
/// CAN FD frames with standard ids only.
#[test]
#[ignore = "needs OPEN1722_ACF_CAN, and what the other test needs (see module docs)"]
fn open1722_understands_the_gateway_and_is_understood() {
    let Ok(dir) = std::env::var("OPEN1722_ACF_CAN") else {
        panic!("set OPEN1722_ACF_CAN to Open1722's built examples/acf-can/linux directory");
    };
    let _bench = Bench::new();
    // Open1722's side has a CAN interface of its own; `far` holds its other end.
    sh("ip link add o1 mtu 72 type vxcan peer name o2 mtu 72
        ip link set o1 netns up; ip -n up link set o1 up
        ip link set o2 netns up; ip -n up link set o2 up");
    let _gw = gateway();
    let data = "0011223344556677".repeat(8);

    let dump = |ns: &str, interface: &str| {
        Running::start(ns, &["candump", "-L", "-n", "1", "-T", "3000", interface])
    };

    // The bridge, because it sends from the port it listens on: the gateway's socket is connected,
    // so it takes packets from that port alone.
    let program = format!("{dir}/acf-can-bridge");
    let mut command = vec![program.as_str(), "--ntscf=0", "--udp", "--fd"];
    command.extend(["--udp-port", "17220", "--dst-nw-addr", "10.101.0.11:17220"]);
    command.extend(["--talker-stream-id", "a1", "--listener-stream-id", "b2"]);
    command.extend(["--canif", "o1"]);
    let _bridge = Running::start("up", &command);

    for (from, interface, id, to, other) in [
        ("ecu", "can0", "101", "up", "o2"),
        ("up", "o2", "100", "ecu", "can0"),
    ] {
        let mut seen = dump(to, other);
        std::thread::sleep(Duration::from_millis(400));
        sh(&format!(
            "ip netns exec {from} cansend {interface} {id}##1{data}"
        ));
        let line = seen.finish();
        let frame = format!(" {id}##");
        assert!(
            line.contains(&frame) && line.trim_end().ends_with(&data),
            "{from} to {to}: {line}"
        );
    }
}
