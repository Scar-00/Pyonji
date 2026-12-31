//! Finding servers on the local network and Tailscale.
//!
//! Every address a server may be at is asked whether one is there. Unlike a
//! broadcast, that needs nothing from firewalls beyond what connecting needs,
//! and works the same over Tailscale, which carries no broadcasts.

use std::{
    collections::BTreeSet,
    net::{IpAddr, Ipv4Addr},
    process::Stdio,
    time::Duration,
};

use async_channel::{Receiver, Sender};
use futures::{StreamExt as _, future::join_all, stream};
use pyonji_protocol::{
    SessionInfo,
    transport::{self, Identity},
};
use serde_json::Value;
use tokio::{
    net::{TcpStream, lookup_host},
    process::Command,
    runtime::Handle,
    time::timeout,
};

const LAN_TIMEOUT: Duration = Duration::from_millis(700);
/// Machines named in the config may be anywhere, and on Tailscale the first
/// packet may have to wait for a path to be found.
const SLOW_TIMEOUT: Duration = Duration::from_secs(4);
/// Local addresses asked at a time.
const MAX_ASKING: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    Config,
    LocalNetwork,
    Tailscale,
}

#[derive(Clone, Debug)]
pub struct Found {
    pub identity: Identity,
    pub address: String,
    pub via: Via,
    /// `None` if this Pyonji can't talk to it.
    pub sessions: Option<Vec<SessionInfo>>,
}

/// Servers as they are found, at the `configured` addresses or anywhere near.
/// Ends when all have been, and stops looking when dropped.
pub fn search(configured: Vec<String>, runtime: &Handle) -> Receiver<Found> {
    let (found, results) = async_channel::unbounded();
    runtime.spawn(async move {
        let ask = |address: String, via, limit| probe(address, via, limit, found.clone());
        let configured = join_all(
            configured
                .into_iter()
                .map(|address| ask(address, Via::Config, SLOW_TIMEOUT)),
        );
        let near = stream::iter(lan_addresses().into_iter().map(|address| {
            ask(address.to_string(), Via::LocalNetwork, LAN_TIMEOUT)
        }))
        .buffer_unordered(MAX_ASKING)
        .collect::<()>();
        let peers = async {
            let peers = tailscale_peers().await.into_iter();
            join_all(peers.map(|address| ask(address.to_string(), Via::Tailscale, SLOW_TIMEOUT)))
                .await
        };
        tokio::select! {
            _ = async { tokio::join!(configured, near, peers) } => {}
            () = found.closed() => {}
        }
    });
    results
}

async fn probe(address: String, via: Via, limit: Duration, found: Sender<Found>) {
    let Ok(candidates) = lookup_host(pyonji_server::with_default_port(&address)).await else {
        return;
    };
    for candidate in candidates {
        let Ok(Ok(stream)) = timeout(limit, TcpStream::connect(candidate)).await else {
            continue;
        };
        if let Ok((identity, sessions)) = transport::probe(stream, limit).await {
            _ = found
                .send(Found {
                    identity,
                    address,
                    via,
                    sessions,
                })
                .await;
            return;
        }
    }
}

/// The other addresses on this machine's own networks.
fn lan_addresses() -> BTreeSet<Ipv4Addr> {
    // Networks this machine only shares with its own containers.
    const VIRTUAL: [&str; 4] = ["docker", "br-", "veth", "virbr"];
    let interfaces = if_addrs::get_if_addrs()
        .inspect_err(|error| tracing::warn!(%error, "can't look for servers on the network"))
        .unwrap_or_default();
    let own: Vec<_> = interfaces
        .iter()
        .filter(|interface| !VIRTUAL.iter().any(|name| interface.name.starts_with(name)))
        .filter_map(|interface| match &interface.addr {
            if_addrs::IfAddr::V4(v4) if v4.ip.is_private() => Some((v4.ip, v4.prefixlen)),
            _ => None,
        })
        .collect();
    let mut addresses: BTreeSet<_> = own
        .iter()
        .flat_map(|(ip, prefix)| neighbours(*ip, *prefix))
        .collect();
    for (ip, _) in own {
        addresses.remove(&ip);
    }
    addresses
}

/// The hosts in the network of `ip`, or in the 254 around it when that is
/// larger.
fn neighbours(ip: Ipv4Addr, prefix: u8) -> impl Iterator<Item = Ipv4Addr> {
    let size = 1u32 << (32 - u32::from(prefix.clamp(24, 32)));
    let first = ip.to_bits() & !(size - 1);
    (first + 1..first + size.max(2) - 1).map(Ipv4Addr::from_bits)
}

async fn tailscale_peers() -> Vec<IpAddr> {
    // Only Linux puts it in the path for certain.
    const PROGRAMS: [&str; 3] = [
        "tailscale",
        r"C:\Program Files\Tailscale\tailscale.exe",
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    ];
    for program in PROGRAMS {
        let mut command = Command::new(program);
        command
            .args(["status", "--json"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        if let Ok(output) = command.output().await
            && let Ok(status) = serde_json::from_slice(&output.stdout)
        {
            return online_peers(&status);
        }
    }
    vec![]
}

/// One address for each peer that is online, from `tailscale status --json`.
fn online_peers(status: &Value) -> Vec<IpAddr> {
    let Some(peers) = status["Peer"].as_object() else {
        return vec![];
    };
    peers
        .values()
        .filter(|peer| peer["Online"].as_bool() == Some(true))
        .filter_map(|peer| peer["TailscaleIPs"][0].as_str()?.parse().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neighbours_are_the_hosts_of_the_network() {
        let of = |ip: &str, prefix| -> Vec<String> {
            neighbours(ip.parse().unwrap(), prefix)
                .map(|ip| ip.to_string())
                .collect()
        };
        assert_eq!(of("192.168.1.6", 30), ["192.168.1.5", "192.168.1.6"]);
        assert!(of("192.168.1.6", 32).is_empty());
        let wide = of("10.1.2.3", 8);
        assert_eq!(wide.len(), 254);
        assert_eq!((&*wide[0], &*wide[253]), ("10.1.2.1", "10.1.2.254"));
    }

    #[test]
    fn only_peers_that_are_online_are_asked() {
        let status = serde_json::json!({ "Peer": {
            "a": { "Online": true, "TailscaleIPs": ["100.64.0.1", "fd7a:115c:a1e0::1"] },
            "b": { "Online": false, "TailscaleIPs": ["100.64.0.2"] },
            "c": { "Online": true, "TailscaleIPs": null },
        }});
        assert_eq!(
            online_peers(&status),
            ["100.64.0.1".parse::<IpAddr>().unwrap()]
        );
        assert!(online_peers(&serde_json::json!({ "Peer": null })).is_empty());
    }
}
