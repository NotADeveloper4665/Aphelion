//! ENet transport admission for the stock Moonlight control socket.
//! An ENet connection is not permission to inject input. Only the launch peer
//! and its short-lived connection token are admitted. Modern encrypted startup
//! is verified here; input and other control payloads are not dispatched.

use std::{io, net::{IpAddr, SocketAddr, UdpSocket}, num::NonZeroU32};

use rand::{rngs::OsRng, RngCore};
use rusty_enet::{Event, Host, HostSettings, PacketKind, PeerID};

use crate::{
    moonlight_control_v2::{ControlReceiver, StartupMessage},
    moonlight_session::MediaPortPair,
    moonlight_video::ReservedUdpPortPair,
};

const MOONLIGHT_CONTROL_CHANNELS: usize = 0x30;
const GENERIC_CHANNEL: u8 = 0x00;
const MAX_CONTROL_PEERS: usize = 4;
const MAX_PACKET_BYTES: usize = 4096;
const MAX_PENDING_BYTES: usize = 32 * 1024;

pub(crate) enum EndpointEvent {
    Admitted(SocketAddr),
    StartupAuthenticated(SocketAddr),
    Disconnected(SocketAddr),
    Rejected,
}

pub(crate) struct ControlEndpoint {
    host: Host<UdpSocket>,
    _secondary: UdpSocket,
    ports: MediaPortPair,
    connect_token: NonZeroU32,
    owner: Option<(PeerID, SocketAddr)>,
    token_consumed: bool,
    receiver: ControlReceiver,
    startup: Startup,
}

#[derive(Clone, Copy)]
enum Startup {
    WaitingIdr,
    WaitingStartB,
    Authenticated,
}

impl ControlEndpoint {
    pub(crate) fn from_reserved(reserved: ReservedUdpPortPair, receiver: ControlReceiver) -> io::Result<Self> {
        let (ports, socket, secondary) = reserved.into_sockets();
        let mut host = Host::new(socket, HostSettings {
            peer_limit: MAX_CONTROL_PEERS,
            channel_limit: MOONLIGHT_CONTROL_CHANNELS,
            ..HostSettings::default()
        }).map_err(|error| io::Error::other(format!("cannot start ENet control host: {error:?}")))?;
        host.set_maximum_packet_size(MAX_PACKET_BYTES)
            .map_err(|_| io::Error::other("invalid ENet packet bound"))?;
        host.set_maximum_waiting_data(MAX_PENDING_BYTES)
            .map_err(|_| io::Error::other("invalid ENet pending-data bound"))?;
        let connect_token = loop {
            if let Some(token) = NonZeroU32::new(OsRng.next_u32()) { break token; }
        };
        Ok(Self {
            host, _secondary: secondary, ports, connect_token, owner: None, token_consumed: false,
            receiver, startup: Startup::WaitingIdr,
        })
    }

    pub(crate) fn ports(&self) -> MediaPortPair { self.ports }
    pub(crate) fn connect_token(&self) -> NonZeroU32 { self.connect_token }

    pub(crate) fn poll(&mut self, expected_ip: IpAddr) -> io::Result<Option<EndpointEvent>> {
        for _ in 0..8 {
            let Some(event) = self.host.service()? else { return Ok(None); };
            match event {
                Event::Connect { peer, data } => {
                    let address = peer.address();
                    if let Some(address) = address.filter(|addr| {
                        canonical_ip(addr.ip()) == canonical_ip(expected_ip)
                        && data == self.connect_token.get() && !self.token_consumed
                    }) {
                        self.owner = Some((peer.id(), address));
                        self.token_consumed = true;
                        return Ok(Some(EndpointEvent::Admitted(address)));
                    }
                    peer.disconnect_now(0);
                    return Ok(Some(EndpointEvent::Rejected));
                }
                Event::Disconnect { peer, .. } => {
                    if self.owner.is_some_and(|(owner, _)| owner == peer.id()) {
                        let (_, address) = self.owner.take().expect("matching owner above");
                        return Ok(Some(EndpointEvent::Disconnected(address)));
                    }
                }
                Event::Receive { peer, channel_id, packet } => {
                    let Some((owner, address)) = self.owner else { continue; };
                    if peer.id() != owner { continue; }

                    // Verify every record to maintain the replay window across
                    // channels. Only reliable startup on the generic channel can
                    // change state. In particular, no input payload is delivered.
                    let Ok(message) = self.receiver.decode(packet.data()) else { continue; };
                    if channel_id != GENERIC_CHANNEL || !matches!(packet.kind(), PacketKind::Reliable) {
                        continue;
                    }
                    match (self.startup, message) {
                        (Startup::WaitingIdr, StartupMessage::RequestIdr) => self.startup = Startup::WaitingStartB,
                        (Startup::WaitingStartB, StartupMessage::StartB) => {
                            self.startup = Startup::Authenticated;
                            return Ok(Some(EndpointEvent::StartupAuthenticated(address)));
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(None)
    }
}

fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        IpAddr::V4(_) => ip,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{thread, time::{Duration, Instant}};

    #[test]
    fn enet_rejects_wrong_token_and_source_and_cannot_reuse_a_consumed_token() {
        let host_ip = "127.0.0.1".parse::<IpAddr>().unwrap();
        let reserved = ReservedUdpPortPair::bind(host_ip).unwrap();
        let address = SocketAddr::new(host_ip, reserved.ports().rtp());
        let mut endpoint = ControlEndpoint::from_reserved(reserved, ControlReceiver::new(&[3; 16])).unwrap();
        let token = endpoint.connect_token().get();
        let (bad, _) = connect(&mut endpoint, address, "127.0.0.1:0", token ^ 1);
        assert!(matches!(bad, EndpointEvent::Rejected));
        let (bad, _) = connect(&mut endpoint, address, "127.0.0.2:0", token);
        assert!(matches!(bad, EndpointEvent::Rejected));
        let (good, mut client) = connect(&mut endpoint, address, "127.0.0.1:0", token);
        let source = client.socket().local_addr().unwrap();
        assert!(matches!(good, EndpointEvent::Admitted(peer) if peer == source));
        client.connected_peers_mut().next().unwrap().disconnect(0);

        let timeout = Instant::now() + Duration::from_secs(3);
        loop {
            assert!(Instant::now() < timeout);
            let _ = client.service().unwrap();
            if let Some(EndpointEvent::Disconnected(peer)) = endpoint.poll(host_ip).unwrap() {
                assert_eq!(peer, source);
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        let (again, _) = connect(&mut endpoint, address, "127.0.0.1:0", token);
        assert!(matches!(again, EndpointEvent::Rejected));
    }

    fn connect(
        endpoint: &mut ControlEndpoint, address: SocketAddr, bind: &str, data: u32,
    ) -> (EndpointEvent, Host<UdpSocket>) {
        let socket = UdpSocket::bind(bind).unwrap();
        let mut client = Host::new(socket, HostSettings {
            peer_limit: 1, channel_limit: MOONLIGHT_CONTROL_CHANNELS,
            ..HostSettings::default()
        }).unwrap();
        client.connect(address, MOONLIGHT_CONTROL_CHANNELS, data).unwrap();
        let timeout = Instant::now() + Duration::from_secs(3);
        loop {
            assert!(Instant::now() < timeout, "ENet event did not arrive");
            let _ = client.service().unwrap();
            if let Some(event) = endpoint.poll(address.ip()).unwrap() {
                return (event, client);
            }
            thread::sleep(Duration::from_millis(1));
        }
    }
}
