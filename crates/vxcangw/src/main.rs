//! vxcangw — vxedge CAN FD gateway (thin CLI over the library).
//!
//! `vxcangw run --interface can0 --local 10.101.0.11:17220 --peer 10.101.0.1:17220 \
//!    --to-bus-stream 0x1 --from-bus-stream 0x2 \
//!    --to-bus WindowCommand=0x100:std:fd:64 --from-bus WindowStatus=0x101:std:fd:64`
//! `vxcangw echo --interface can0 --request <route> --reply <route>`   # the test ECU
//! `vxcangw probe --local ... --gateway ... --request <route> --reply <route> --pps 200`

use clap::{Args, Parser, Subcommand};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::signal::unix::{SignalKind, signal};
use vxcangw::route::{Route, Routes};
use vxcangw::{echo, gateway, probe};

/// `--version`: the version, then the build profile, which vxedged records with a run's results.
/// `debug` is a build with debug assertions on.
const VERSION: &str = if cfg!(debug_assertions) {
    concat!(env!("CARGO_PKG_VERSION"), " (debug)")
} else {
    concat!(env!("CARGO_PKG_VERSION"), " (release)")
};

#[derive(Parser)]
#[command(
    name = "vxcangw",
    version = VERSION,
    about = "vxedge CAN FD gateway (IEEE 1722 ACF-CAN in UDP)",
    after_help = "A route is <name>=<id>:<std|ext>:<classic|fd>:<length>, such as \
                  WindowCommand=0x100:std:fd:64."
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Args)]
struct Streams {
    /// IEEE 1722 stream id of packets to the bus.
    #[arg(long, value_parser = stream_id)]
    to_bus_stream: u64,
    /// IEEE 1722 stream id of packets from the bus.
    #[arg(long, value_parser = stream_id)]
    from_bus_stream: u64,
}

#[derive(Subcommand)]
enum Cmd {
    /// Route the listed frames between a CAN interface and one UDP peer, and drop the rest.
    /// Prints its counters as JSON when stopped.
    Run {
        #[arg(long)]
        interface: String,
        #[arg(long)]
        local: SocketAddr,
        #[arg(long)]
        peer: SocketAddr,
        #[command(flatten)]
        streams: Streams,
        /// A message to carry from UDP to CAN, repeatable.
        #[arg(long)]
        to_bus: Vec<Route>,
        /// A message to carry from CAN to UDP, repeatable.
        #[arg(long)]
        from_bus: Vec<Route>,
        /// Serve live Prometheus metrics on this address.
        #[arg(long)]
        metrics: Option<SocketAddr>,
    },
    /// Answer each request frame on a CAN interface with a reply that has the same payload.
    Echo {
        #[arg(long)]
        interface: String,
        #[arg(long)]
        request: Route,
        #[arg(long)]
        reply: Route,
    },
    /// Send paced requests to a gateway and report round trips, loss and jitter.
    Probe {
        /// The address the gateway was given as its peer.
        #[arg(long)]
        local: SocketAddr,
        #[arg(long)]
        gateway: SocketAddr,
        #[command(flatten)]
        streams: Streams,
        #[arg(long)]
        request: Route,
        #[arg(long)]
        reply: Route,
        #[arg(long, default_value_t = 100)]
        pps: u64,
        #[arg(long, default_value_t = 10)]
        duration_s: u64,
        #[arg(long, default_value_t = 1000)]
        timeout_ms: u64,
        /// Wait up to this long for a first answer before counting anything, then fail. 0 starts
        /// at once.
        #[arg(long, default_value_t = 0)]
        wait_s: u64,
        /// Serve live Prometheus metrics on this address during the run.
        #[arg(long)]
        metrics: Option<SocketAddr>,
    },
}

fn stream_id(text: &str) -> Result<u64, std::num::ParseIntError> {
    match text.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => text.parse(),
    }
}

fn serve(address: Option<SocketAddr>, render: impl Fn() -> String + Send + Sync + 'static) {
    if let Some(address) = address {
        tokio::spawn(async move {
            if let Err(e) = vxagent_common::exporter::serve(address, Arc::new(render)).await {
                tracing::error!(%address, error = %e, "metrics are not served");
            }
        });
    }
}

/// Wait to be stopped. As a container's first process it gets no default signal handling.
async fn stopped() -> std::io::Result<()> {
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = terminate.recv() => Ok(()),
        result = tokio::signal::ctrl_c() => result,
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr) // stdout is the machine-readable JSON contract
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    match Cli::parse().cmd {
        Cmd::Run {
            interface,
            local,
            peer,
            streams,
            to_bus,
            from_bus,
            metrics,
        } => {
            Routes::new(&[to_bus.clone(), from_bus.clone()].concat())?;
            let counters = gateway::start(gateway::Config {
                interface,
                local,
                peer,
                to_bus_stream: streams.to_bus_stream,
                from_bus_stream: streams.from_bus_stream,
                to_bus: Routes::new(&to_bus)?,
                from_bus: Routes::new(&from_bus)?,
            })?;
            let live = counters.clone();
            serve(metrics, move || live.render());
            stopped().await?;
            println!("{}", serde_json::to_string_pretty(&*counters)?);
        }
        Cmd::Echo {
            interface,
            request,
            reply,
        } => {
            Routes::new(&[request.clone(), reply.clone()])?;
            std::thread::spawn(move || echo::run(&interface, &request, &reply));
            stopped().await?;
        }
        Cmd::Probe {
            local,
            gateway,
            streams,
            request,
            reply,
            pps,
            duration_s,
            timeout_ms,
            wait_s,
            metrics,
        } => {
            let state = vxprobe::ProbeState::new();
            let live = state.clone();
            serve(metrics, move || live.render());
            let config = probe::Config {
                local,
                gateway,
                to_bus_stream: streams.to_bus_stream,
                from_bus_stream: streams.from_bus_stream,
                request,
                reply,
                pps,
                duration: Duration::from_secs(duration_s),
                timeout: Duration::from_millis(timeout_ms),
                wait: Duration::from_secs(wait_s),
            };
            let summary = probe::run(config, state).await?;
            println!("{}", serde_json::to_string_pretty(&summary)?);
            if summary.round_trips.received == 0 {
                // A probe that heard nothing is a failed measurement.
                std::process::exit(1);
            }
        }
    }
    Ok(())
}
