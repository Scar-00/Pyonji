//! Letting clients in.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result};
use pyonji_protocol::{
    ClientMessage,
    endpoint::with_default_port,
    transport::{self, Identity, Opening, Reader, Writer},
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    time::sleep,
};

use crate::{settings::Config, state::Shared};

/// Connections that may be yet to say what they want at any one time.
const MAX_OPENING: usize = 32;

/// Listen at `address`, or where only this machine gets to.
pub async fn bind(address: Option<&str>) -> Result<TcpListener> {
    let address = match address {
        Some(address) => with_default_port(address),
        None => SocketAddr::from((Ipv4Addr::LOCALHOST, 0)).to_string(),
    };
    TcpListener::bind(&address)
        .await
        .with_context(|| format!("can't listen on {address}"))
}

/// Where a server listening on `address` is reached from its own machine.
pub fn own_address(address: SocketAddr) -> SocketAddr {
    let ip = match address.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
        IpAddr::V6(ip) if ip.is_unspecified() => std::net::Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    SocketAddr::new(ip, address.port())
}

/// Whether `address` is on this machine, its local network or Tailscale. All
/// that keeps a server from strangers, should its port be open to the internet.
fn is_near(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(ip) => {
            // Tailscale hands out 100.64.0.0/10.
            let tailscale = matches!(ip.octets(), [100, 64..=127, ..]);
            ip.is_loopback() || ip.is_private() || ip.is_link_local() || tailscale
        }
        // Tailscale's are unique local addresses.
        IpAddr::V6(ip) => {
            ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local()
        }
    }
}

/// Whether whoever connected from `peer` to `own` is on this machine too.
fn is_here(peer: IpAddr, own: IpAddr) -> bool {
    let peer = peer.to_canonical();
    peer.is_loopback() || peer == own.to_canonical()
}

pub async fn accept(
    listener: TcpListener,
    shared: Shared,
    identity: Arc<Identity>,
    config: Arc<Config>,
) {
    let opening = Arc::new(Semaphore::new(MAX_OPENING));
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                eprintln!("failed to accept a connection: {error}");
                // Likely out of descriptors, and that not over at once.
                sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        if !is_near(peer.ip()) {
            eprintln!("turned away {peer}: not on the local network or Tailscale");
            continue;
        }
        // Strangers can't have more than a few connections open.
        let Ok(permit) = opening.clone().try_acquire_owned() else {
            continue;
        };
        let (shared, identity, config) = (shared.clone(), identity.clone(), config.clone());
        tokio::spawn(async move {
            let opened = open(stream, peer, &shared, &identity).await;
            drop(permit);
            match opened {
                Ok(Opening::Connect(reader, writer)) => {
                    if let Err(error) =
                        attend(&shared, identity.id, &config, reader, writer).await
                    {
                        eprintln!("lost client {peer}: {error}");
                    }
                }
                Ok(Opening::Probe) => {}
                Ok(Opening::Stop) => shared.stop(),
                Err(error) => eprintln!("turned away {peer}: {error}"),
            }
        });
    }
}

async fn open(
    stream: TcpStream,
    peer: SocketAddr,
    shared: &Shared,
    identity: &Identity,
) -> io::Result<Opening> {
    let may_stop = is_here(peer.ip(), stream.local_addr()?.ip());
    transport::accept(stream, identity, || shared.sessions(), may_stop).await
}

/// Serve one client until it leaves.
async fn attend(
    shared: &Shared,
    instance: u64,
    config: &Arc<Config>,
    mut reader: Reader,
    mut writer: Writer,
) -> io::Result<()> {
    let (client, outbox) = shared.join(instance);
    let receive = async {
        loop {
            let message = match reader.read().await {
                Ok(message) => message,
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(error) => return Err(error),
            };
            match message {
                // Read out here, for nobody else to wait for it.
                ClientMessage::Create(new) => {
                    shared.create(client, new, &config.settings().await);
                }
                message => shared.handle(client, message),
            }
        }
    };
    // The connection is over as soon as either way of it is.
    let result = tokio::select! {
        result = receive => result,
        result = shared.send_to(client, &outbox, &mut writer) => result,
    };
    shared.leave(client);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_near_addresses_are_served() {
        for near in [
            "127.0.0.1",
            "192.168.178.22",
            "10.1.2.3",
            "172.16.0.1",
            "100.82.24.95",
            "::1",
            "fe80::1",
            "fd7a:115c:a1e0::1",
            "::ffff:192.168.1.2",
        ] {
            assert!(is_near(near.parse().unwrap()), "{near}");
        }
        for far in ["8.8.8.8", "100.128.0.1", "172.32.0.1", "2001:db8::1", "::ffff:8.8.8.8"] {
            assert!(!is_near(far.parse().unwrap()), "{far}");
        }
    }

    #[test]
    fn only_the_own_machine_counts_as_here() {
        let here = |peer: &str, own: &str| is_here(peer.parse().unwrap(), own.parse().unwrap());
        assert!(here("127.0.0.1", "127.0.0.1"));
        assert!(here("192.168.1.5", "192.168.1.5"));
        assert!(here("::ffff:192.168.1.5", "192.168.1.5"));
        assert!(!here("192.168.1.6", "192.168.1.5"));
        assert!(!here("100.64.0.2", "100.64.0.1"));
    }

    #[test]
    fn a_server_listening_everywhere_is_reached_on_loopback() {
        let own = |address: &str| own_address(address.parse().unwrap()).to_string();
        assert_eq!(own("0.0.0.0:7717"), "127.0.0.1:7717");
        assert_eq!(own("[::]:7717"), "[::1]:7717");
        assert_eq!(own("100.64.0.1:7717"), "100.64.0.1:7717");
    }
}
