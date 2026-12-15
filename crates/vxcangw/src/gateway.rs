//! `vxcangw run`: whole frames, by id, between a CAN bus and one UDP peer.
//!
//! A frame crosses only if a route of its direction names it, and then unchanged. Everything else
//! is dropped and counted. The gateway decodes no signal and reads no clock.
//!
//! Three threads each block on a socket of their own: UDP to the bus, the bus to UDP, and the
//! frames on the bus that no route names, which the kernel keeps away from the second one, so a
//! flood of them cannot fill the queue that routed frames wait in.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;
use vxagent_common::prom;

use crate::acf::{self, MAX_PACKET};
use crate::frame::{FD_SIZE, Frame};
use crate::route::{Routes, Verdict};
use crate::socket::{Accept, Receiver, Sender, lost_interface, wait_receiver};

#[derive(Debug, Clone)]
pub struct Config {
    pub interface: String,
    pub local: SocketAddr,
    pub peer: SocketAddr,
    pub to_bus_stream: u64,
    pub from_bus_stream: u64,
    /// UDP to CAN.
    pub to_bus: Routes,
    /// CAN to UDP.
    pub from_bus: Routes,
}

/// One direction's counts since the start.
#[derive(Debug, Default, Serialize)]
pub struct Direction {
    pub forwarded: AtomicU64,
    /// No route names the id.
    pub not_routed: AtomicU64,
    /// A routed id with another format or length than its message.
    pub mismatch: AtomicU64,
    /// Remote-transmission requests with a routed id.
    pub remote: AtomicU64,
    /// Not a packet of this stream, or not a frame.
    pub malformed: AtomicU64,
    /// Packets missing before one that arrived, by the 32-bit encapsulation number.
    pub sequence_gaps: AtomicU64,
    /// Dropped by the kernel because the socket's queue was full.
    pub overflow: AtomicU64,
    /// Routed, and the far side did not take it.
    pub send_errors: AtomicU64,
    /// Times the CAN socket was opened again after its interface went away.
    pub reopened: AtomicU64,
}

#[derive(Debug, Default, Serialize)]
pub struct Counters {
    pub to_bus: Direction,
    pub from_bus: Direction,
}

fn add(counter: &AtomicU64, n: u64) {
    counter.fetch_add(n, Ordering::Relaxed);
}

impl Direction {
    /// Count a frame that does not pass, and say whether it does.
    fn passes(&self, verdict: Verdict) -> bool {
        let dropped = match verdict {
            Verdict::Pass => return true,
            Verdict::NotRouted => &self.not_routed,
            Verdict::Mismatch => &self.mismatch,
            Verdict::Remote => &self.remote,
        };
        add(dropped, 1);
        false
    }
}

impl Counters {
    /// Prometheus text exposition.
    pub fn render(&self) -> String {
        let mut out = String::with_capacity(1024);
        for (name, d) in [("to_bus", &self.to_bus), ("from_bus", &self.from_bus)] {
            let get = |c: &AtomicU64| c.load(Ordering::Relaxed) as f64;
            let direction = ("direction", name);
            let total = "vxcangw_forwarded_total";
            prom::line(&mut out, total, &[direction], get(&d.forwarded));
            for (reason, counter) in [
                ("not_routed", &d.not_routed),
                ("mismatch", &d.mismatch),
                ("remote", &d.remote),
                ("malformed", &d.malformed),
                ("overflow", &d.overflow),
                ("send_error", &d.send_errors),
            ] {
                let labels = [direction, ("reason", reason)];
                prom::line(&mut out, "vxcangw_dropped_total", &labels, get(counter));
            }
            let gaps = "vxcangw_sequence_gaps_total";
            prom::line(&mut out, gaps, &[direction], get(&d.sequence_gaps));
            let reopened = "vxcangw_reopened_total";
            prom::line(&mut out, reopened, &[direction], get(&d.reopened));
        }
        out
    }
}

/// Packets missing between two numbers. A number that went back is a sender that started again,
/// not a gap.
fn gap(expected: Option<u32>, got: u32) -> u64 {
    match expected.map(|e| got.wrapping_sub(e)) {
        Some(ahead) if ahead < 1 << 31 => u64::from(ahead),
        _ => 0,
    }
}

/// Start the gateway's threads. They run until the process ends. The UDP socket is connected, so
/// the kernel drops what anyone but the peer sends: stream ids are predictable, and no access
/// control.
pub fn start(config: Config) -> io::Result<Arc<Counters>> {
    let udp = UdpSocket::bind(config.local)?;
    udp.connect(config.peer)?;
    let counters = Arc::new(Counters::default());
    let config = Arc::new(config);

    let from_peer = Receiver::new(udp.try_clone()?)?;
    let (c, n) = (config.clone(), counters.clone());
    spawn("to-bus", move || to_bus(&c, from_peer, &n.to_bus))?;
    let (c, n) = (config.clone(), counters.clone());
    spawn("from-bus", move || from_bus(&c, &udp, &n.from_bus))?;
    let n = counters.clone();
    spawn("not-routed", move || not_routed(&config, &n.from_bus))?;
    Ok(counters)
}

fn spawn(name: &str, run: impl FnOnce() + Send + 'static) -> io::Result<()> {
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(run)
        .map(drop)
}

fn to_bus(config: &Config, mut from_peer: Receiver<UdpSocket>, count: &Direction) {
    let mut bus = Sender::new(&config.interface);
    let mut opened_before = false;
    let mut expected = None;
    // One byte more than any packet, so a longer one is seen to be too long.
    let mut buffer = [0; MAX_PACKET + 1];
    loop {
        let received = match from_peer.receive(&mut buffer) {
            Ok(received) => received,
            Err(e) => {
                // The peer answered one of our packets with an error. It exists only while a
                // measurement runs, so this is normal.
                if !vxprobe::is_transient(&e) {
                    tracing::warn!(error = %e, "cannot receive from the peer");
                    std::thread::sleep(crate::socket::REOPEN_INTERVAL);
                }
                continue;
            }
        };
        add(&count.overflow, received.dropped.into());
        let decoded = acf::decode(config.to_bus_stream, &buffer[..received.size]);
        let Ok((sequence, frame)) = decoded else {
            add(&count.malformed, 1);
            continue;
        };
        add(&count.sequence_gaps, gap(expected, sequence));
        expected = Some(sequence.wrapping_add(1));
        if !count.passes(config.to_bus.judge(&frame)) {
            continue;
        }
        match bus.send(&frame) {
            Ok(opened) => {
                add(&count.forwarded, 1);
                if opened && opened_before {
                    add(&count.reopened, 1);
                }
                opened_before |= opened;
            }
            Err(_) => add(&count.send_errors, 1),
        }
    }
}

fn from_bus(config: &Config, udp: &UdpSocket, count: &Direction) {
    let accept = Accept::Only(config.from_bus.ids().collect());
    let mut sequence = 0u32;
    let mut packet = [0; MAX_PACKET];
    each_frame(&config.interface, &accept, count, true, |frame| {
        match config.from_bus.judge(&frame) {
            // The other thread counts these. One can arrive here before the filters are set.
            Verdict::NotRouted => return,
            verdict if !count.passes(verdict) => return,
            _ => {}
        }
        let size = acf::encode(config.from_bus_stream, sequence, &frame, &mut packet);
        sequence = sequence.wrapping_add(1);
        match udp.send(&packet[..size]) {
            Ok(_) => add(&count.forwarded, 1),
            Err(_) => add(&count.send_errors, 1),
        }
    });
}

fn not_routed(config: &Config, count: &Direction) {
    let accept = Accept::AllBut(config.from_bus.ids().collect());
    each_frame(&config.interface, &accept, count, false, |frame| {
        if config.from_bus.judge(&frame) == Verdict::NotRouted {
            add(&count.not_routed, 1);
        }
    });
}

/// Hand every accepted frame of `interface` to `handle`, opening a new socket whenever the
/// interface goes away and comes back. `primary` is the socket whose losses are the direction's:
/// the other one's queue holds only frames that would be dropped anyway.
fn each_frame(
    interface: &str,
    accept: &Accept,
    count: &Direction,
    primary: bool,
    mut handle: impl FnMut(Frame),
) {
    let mut bus = wait_receiver(interface, accept);
    let mut raw = [0; FD_SIZE];
    loop {
        match bus.receive(&mut raw) {
            Ok(received) => {
                let dropped = if primary {
                    &count.overflow
                } else {
                    &count.not_routed
                };
                add(dropped, received.dropped.into());
                match Frame::from_socket(&raw[..received.size]) {
                    Some(frame) => handle(frame),
                    None if primary => add(&count.malformed, 1),
                    None => {}
                }
            }
            Err(e) => {
                if !lost_interface(&e) {
                    tracing::warn!(interface, error = %e, "cannot read the CAN bus");
                    std::thread::sleep(crate::socket::REOPEN_INTERVAL);
                }
                bus = wait_receiver(interface, accept);
                if primary {
                    add(&count.reopened, 1);
                    tracing::info!(interface, "CAN interface is back");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gaps_count_missing_packets_only() {
        assert_eq!(gap(None, 700), 0, "the first packet starts the count");
        assert_eq!(gap(Some(5), 5), 0);
        assert_eq!(gap(Some(5), 8), 3);
        assert_eq!(gap(Some(5), 5 + 256), 256, "one wrap of the 8-bit number");
        assert_eq!(gap(Some(u32::MAX), 1), 2, "across the wrap");
        assert_eq!(gap(Some(60_000), 0), 0, "a new sender");
    }

    #[test]
    fn every_counter_is_exported_per_direction() {
        let counters = Counters::default();
        add(&counters.from_bus.not_routed, 3);
        let text = counters.render();
        assert!(
            text.contains(
                "vxcangw_dropped_total{direction=\"from_bus\",reason=\"not_routed\"} 3\n"
            )
        );
        assert!(text.contains("vxcangw_forwarded_total{direction=\"to_bus\"} 0\n"));
        assert_eq!(text.lines().count(), 18);
    }
}
