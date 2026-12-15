//! `vxcangw probe`: the uplink side of a CAN round trip. It sends a request message as IEEE 1722
//! packets at a fixed rate and times the reply that the ECU sends for each.
//!
//! It is open-loop: it sends on schedule whatever is still unanswered, so a slow path cannot slow
//! the load that measures it. Both stamps are this process's monotonic clock.
//!
//! The payload is an 8-byte big-endian sequence number, as `vxprobe` sends, then a fixed pattern.
//! A reply must carry it back unchanged, up to the shorter of the two messages.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::net::UdpSocket;
use vxagent_common::packet;
use vxprobe::{ProbeState, Summary};

use crate::acf::{self, MAX_PACKET};
use crate::frame::{Format, Frame, MAX_DATA};
use crate::route::{Route, Routes, Verdict};

#[derive(Debug, Clone)]
pub struct Config {
    /// The address the gateway knows as its peer.
    pub local: SocketAddr,
    pub gateway: SocketAddr,
    pub to_bus_stream: u64,
    pub from_bus_stream: u64,
    pub request: Route,
    pub reply: Route,
    pub pps: u64,
    pub duration: Duration,
    /// A request unanswered for this long counts as lost.
    pub timeout: Duration,
    /// How long the first answer may take to come, before anything is counted.
    pub wait: Duration,
}

/// The sequence number of the requests sent before a run, which no run reaches.
const WAITING: u64 = u64::MAX;
/// How often one is sent.
const WAIT_PERIOD: Duration = Duration::from_millis(100);

#[derive(Debug, Serialize)]
pub struct ProbeSummary {
    /// The same fields as `vxprobe send` prints.
    #[serde(flatten)]
    pub round_trips: Summary,
    /// Requests that left more than one period after their time.
    pub late: u64,
    /// Packets that were no reply to a request: another message, a changed payload, or a repeat.
    pub unexpected: u64,
}

/// What byte `at` of every payload holds, after the sequence number.
fn pattern(at: usize) -> u8 {
    (at as u8).wrapping_mul(37) ^ 0xA5
}

fn request(route: &Route, seq: u64) -> Option<Frame> {
    let mut data: [u8; MAX_DATA] = std::array::from_fn(pattern);
    packet::encode(seq, &mut data);
    let format = if route.fd {
        Format::Fd {
            brs: true,
            esi: false,
        }
    } else {
        Format::Classic
    };
    let length = usize::from(route.length);
    Frame::new(route.id, route.extended, false, format, &data[..length])
}

/// The sequence number of a reply that came back whole. `carried` is how much of it the request
/// filled.
fn sequence_of(reply: &Frame, carried: usize) -> Option<u64> {
    let payload = reply.payload();
    let seq = packet::decode(payload)?;
    let whole = payload
        .iter()
        .enumerate()
        .take(carried)
        .skip(packet::MIN_PAYLOAD)
        .all(|(at, byte)| *byte == pattern(at));
    whole.then_some(seq)
}

/// The sequence number `packet` answers, when it is a whole reply.
fn answer(stream: u64, replies: &Routes, packet: &[u8], carried: usize) -> Option<u64> {
    let (_, frame) = acf::decode(stream, packet).ok()?;
    (replies.judge(&frame) == Verdict::Pass)
        .then(|| sequence_of(&frame, carried))
        .flatten()
}

/// Send a request now and then until the ECU answers one. The gateway or the ECU may still be
/// starting, and their silence is not the path's loss.
async fn wait_for_answer(
    config: &Config,
    replies: &Routes,
    socket: &UdpSocket,
) -> Result<(), ProbeError> {
    if config.wait.is_zero() {
        return Ok(());
    }
    let asked = request(&config.request, WAITING)
        .ok_or_else(|| ProbeError::TooShort(config.request.name.clone()))?;
    let mut out = [0; MAX_PACKET];
    let size = acf::encode(config.to_bus_stream, 0, &asked, &mut out);
    let carried = usize::from(config.request.length);
    let exchange = async {
        let mut buffer = [0; MAX_PACKET + 1];
        let mut tick = tokio::time::interval(WAIT_PERIOD);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    // Nobody may be listening yet, which a connected socket reports here.
                    let _ = socket.send(&out[..size]).await;
                }
                got = socket.recv(&mut buffer) => {
                    let Ok(got) = got else { continue };
                    let seq = answer(config.from_bus_stream, replies, &buffer[..got], carried);
                    if seq == Some(WAITING) {
                        return;
                    }
                }
            }
        }
    };
    tokio::time::timeout(config.wait, exchange)
        .await
        .map_err(|_| ProbeError::NoAnswer {
            request: config.request.name.clone(),
            reply: config.reply.name.clone(),
            seconds: config.wait.as_secs(),
        })
}

pub async fn run(config: Config, state: Arc<ProbeState>) -> Result<ProbeSummary, ProbeError> {
    for route in [&config.request, &config.reply] {
        if usize::from(route.length) < packet::MIN_PAYLOAD {
            return Err(ProbeError::TooShort(route.name.clone()));
        }
    }
    if config.pps == 0 {
        return Err(ProbeError::NoRate);
    }
    let replies = Routes::new(std::slice::from_ref(&config.reply))?;
    let socket = Arc::new(UdpSocket::bind(config.local).await?);
    socket.connect(config.gateway).await?;

    wait_for_answer(&config, &replies, &socket).await?;

    let unexpected = Arc::new(AtomicU64::new(0));
    let receiver = {
        let (socket, state, unexpected) = (socket.clone(), state.clone(), unexpected.clone());
        let carried = usize::from(config.request.length);
        tokio::spawn(async move {
            let mut buffer = [0; MAX_PACKET + 1];
            loop {
                let size = match socket.recv(&mut buffer).await {
                    Ok(size) => size,
                    Err(e) if vxprobe::is_transient(&e) => continue,
                    Err(e) => {
                        tracing::warn!(error = %e, "cannot receive from the gateway");
                        return;
                    }
                };
                let now = Instant::now();
                let seq = answer(config.from_bus_stream, &replies, &buffer[..size], carried);
                if seq == Some(WAITING) {
                    continue; // A late answer from before the run.
                }
                if !seq.is_some_and(|seq| state.answered(seq, now)) {
                    unexpected.fetch_add(1, Ordering::Relaxed);
                }
            }
        })
    };
    let reaper = {
        let (state, timeout) = (state.clone(), config.timeout);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(100));
            loop {
                tick.tick().await;
                state.expire(timeout);
            }
        })
    };

    let period = Duration::from_nanos(1_000_000_000 / config.pps);
    let total = config.pps * config.duration.as_secs().max(1);
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
    let mut late = 0;
    let mut out = [0; MAX_PACKET];
    for seq in 0..total {
        let due = ticker.tick().await;
        if due.elapsed() > period {
            late += 1;
        }
        // Both messages are valid routes, so a frame always exists.
        let Some(frame) = request(&config.request, seq) else {
            return Err(ProbeError::TooShort(config.request.name));
        };
        let size = acf::encode(config.to_bus_stream, seq as u32, &frame, &mut out);
        state.sending(seq);
        let left = socket.send(&out[..size]).await.is_ok();
        state.sent(seq, left);
    }

    tokio::time::sleep(config.timeout).await;
    receiver.abort();
    reaper.abort();
    state.expire(Duration::ZERO);
    Ok(ProbeSummary {
        round_trips: state.summary(),
        late,
        unexpected: unexpected.load(Ordering::Relaxed),
    })
}

#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
    #[error("message `{0}` is shorter than the 8-byte sequence number a probe carries")]
    TooShort(String),
    #[error("`--pps` must be at least 1")]
    NoRate,
    #[error("no `{reply}` came back for `{request}` within {seconds} s: is the ECU up?")]
    NoAnswer {
        request: String,
        reply: String,
        seconds: u64,
    },
    #[error(transparent)]
    Route(#[from] crate::route::RouteError),
    #[error("cannot use the probe's address: {0}")]
    Io(#[from] std::io::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_counts_only_when_whole() {
        let route: Route = "C=0x100:std:fd:64".parse().unwrap();
        let sent = request(&route, 0xDEAD_BEEF).unwrap();
        assert_eq!(sequence_of(&sent, 64), Some(0xDEAD_BEEF));
        let mut changed = sent.payload().to_vec();
        changed[40] ^= 1;
        let changed = Frame::new(0x101, false, false, sent.format, &changed).unwrap();
        assert_eq!(sequence_of(&changed, 64), None);
        assert_eq!(sequence_of(&changed, 32), Some(0xDEAD_BEEF), "padding");
    }
}
