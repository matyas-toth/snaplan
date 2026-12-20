mod packets;
mod protocol;
mod session;

use std::{
    io::{self, Read},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use packets::Tunnel;
use protocol::{CONTROL, HOST, Invite, MAX_INVITE, MESH, Subnet};
use session::NetworkOptions;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start a temporary room and print an invitation
    Create {
        /// RFC 1918 /24 to assign to the room
        #[arg(long, default_value = "10.77.0.0/24")]
        subnet: Subnet,
        /// End the room automatically after this many minutes
        #[arg(long, default_value_t = 480, value_parser = clap::value_parser!(u32).range(1..=1440))]
        ttl_minutes: u32,
        #[command(flatten)]
        network: NetworkOptions,
    },
    /// Join a room, with '-' to read the invite from standard input
    Join {
        invite: String,
        #[command(flatten)]
        network: NetworkOptions,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("snaplan=info")),
        )
        .init();

    match cli.command {
        Command::Create {
            subnet,
            ttl_minutes,
            network,
        } => create(subnet, ttl_minutes, network).await,
        Command::Join { invite, network } => join(read_invite(invite)?, network).await,
    }
}

fn read_invite(value: String) -> Result<Invite> {
    if value != "-" {
        return Invite::decode(&value);
    }
    let mut line = Vec::new();
    use std::io::BufRead;
    io::stdin()
        .lock()
        .take((MAX_INVITE + 2) as u64)
        .read_until(b'\n', &mut line)?;
    ensure!(line.len() <= MAX_INVITE + 1, "invite is too long");
    Invite::decode(std::str::from_utf8(&line).context("invite must be UTF-8")?)
}

async fn create(subnet: Subnet, ttl_minutes: u32, network: NetworkOptions) -> Result<()> {
    let endpoint = network.bind(subnet, CONTROL).await?;
    let result = async {
        let invite = network.invite(&endpoint, subnet).await?;
        let mut tunnel = Tunnel::open(subnet, HOST)?;
        let routes = tunnel.routes();
        println!("Network created");
        println!("Invite: {}", invite.encode()?);
        println!("Address: {} ({})", subnet.ip(HOST), tunnel.name()?);
        tokio::select! {
            result = session::host(&endpoint, &invite, routes) => result,
            result = tunnel.run() => result,
            result = shutdown() => result,
            () = tokio::time::sleep(Duration::from_secs(u64::from(ttl_minutes) * 60)) => {
                println!("Room expired");
                Ok(())
            }
        }
    }
    .await;
    endpoint.close().await;
    result
}

async fn join(invite: Invite, network: NetworkOptions) -> Result<()> {
    let endpoint = network.bind(invite.subnet, MESH).await?;
    let result = async {
        let guest = session::admit(&endpoint, &invite, &network).await?;
        let mut tunnel = Tunnel::open(invite.subnet, guest.slot)?;
        let routes = tunnel.routes();
        println!("Connected");
        println!(
            "Address: {} ({})",
            invite.subnet.ip(guest.slot),
            tunnel.name()?
        );
        tokio::select! {
            result = guest.run(&endpoint, &invite, &network, routes) => result,
            result = tunnel.run() => result,
            result = shutdown() => result,
        }
    }
    .await;
    endpoint.close().await;
    result
}

async fn shutdown() -> Result<()> {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = term.recv() => {},
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}
