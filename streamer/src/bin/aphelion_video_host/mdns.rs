//! Opt-in, per-interface IPv4 DNS-SD through the existing Avahi daemon.
use ashpd::zbus::{zvariant::OwnedObjectPath, Connection, Proxy};
use nix::{
    ifaddrs::getifaddrs,
    net::if_::{if_nametoindex, InterfaceFlags},
};
use std::{io, net::{IpAddr, Ipv4Addr, SocketAddr}, time::Duration};
use tokio::{runtime::{Builder, Runtime}, time::{sleep, timeout}};

const AVAHI: &str = "org.freedesktop.Avahi";
const ENTRY_GROUP: &str = "org.freedesktop.Avahi.EntryGroup";
const IPV4: i32 = 0;
const NO_REVERSE: u32 = 16;
const NO_COOKIE: u32 = 32;
const ESTABLISHED: i32 = 2;

type Error = Box<dyn std::error::Error + Send + Sync>;

pub struct Scope {
    name: String,
    index: i32,
    ipv4: Ipv4Addr,
}

impl Scope {
    pub fn new(name: String, bind: IpAddr) -> io::Result<Self> {
        let IpAddr::V4(ipv4) = bind else {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "discovery requires a private IPv4 address"));
        };
        if !ipv4.is_private() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "discovery requires an RFC1918 bind address"));
        }
        let index = i32::try_from(if_nametoindex(name.as_str())?)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid discovery interface index"))?;
        let scope = Self { name, index, ipv4 };
        if !scope.is_current() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                "discovery bind address must belong to the selected active multicast-capable LAN interface"));
        }
        Ok(scope)
    }

    pub fn is_current(&self) -> bool {
        if if_nametoindex(self.name.as_str()).ok().and_then(|index| i32::try_from(index).ok()) != Some(self.index) { return false; }
        let Ok(mut addrs) = getifaddrs() else { return false; };
        let required = InterfaceFlags::IFF_UP | InterfaceFlags::IFF_RUNNING
            | InterfaceFlags::IFF_BROADCAST | InterfaceFlags::IFF_MULTICAST;
        addrs.any(|interface| {
            interface.interface_name == self.name
                && interface.flags.contains(required)
                && !interface.flags.intersects(InterfaceFlags::IFF_LOOPBACK | InterfaceFlags::IFF_POINTOPOINT)
                && interface.address.and_then(|address| address.as_sockaddr_in().map(|v4| v4.ip())) == Some(self.ipv4)
        })
    }
}

pub struct Announcement {
    runtime: Runtime,
    connection: Connection,
    group: OwnedObjectPath,
    scope: Scope,
}

impl Announcement {
    pub fn publish(scope: Scope, http: SocketAddr, https: SocketAddr) -> Result<Self, Error> {
        if http.ip() != IpAddr::V4(scope.ipv4) || https.ip() != http.ip()
            || http.port() == 0 || https.port() == 0 || !scope.is_current()
        {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "discovery endpoint no longer matches the selected LAN interface").into());
        }
        let runtime = Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let name = format!("aphelion-{:016x}", rand::random::<u64>());
        let (connection, group) = runtime.block_on(async {
            timeout(Duration::from_secs(3), async {
                let connection = Connection::system().await?;
                let server = Proxy::new(&connection, AVAHI, "/", "org.freedesktop.Avahi.Server").await?;
                let group_path: OwnedObjectPath = server.call("EntryGroupNew", &()).await?;
                let group = Proxy::new(&connection, AVAHI, group_path.as_str(), ENTRY_GROUP).await?;
                let address = scope.ipv4.to_string();
                let target = format!("{name}.local");
                let txt: Vec<Vec<u8>> = Vec::new();
                group.call::<_, _, ()>("AddAddress",
                    &(scope.index, IPV4, NO_REVERSE, target.as_str(), address.as_str())).await?;
                group.call::<_, _, ()>("AddService", &(scope.index, IPV4, NO_COOKIE,
                    name.as_str(), "_nvstream._tcp", "local", target.as_str(), http.port(), txt)).await?;
                group.call::<_, _, ()>("Commit", &()).await?;
                loop {
                    let state: i32 = group.call("GetState", &()).await?;
                    if state == ESTABLISHED { break; }
                    if !matches!(state, 0 | 1) {
                        return Err(io::Error::other(format!("Avahi did not establish the service (state {state})")).into());
                    }
                    sleep(Duration::from_millis(25)).await;
                }
                drop(group);
                drop(server);
                Ok::<_, Error>((connection, group_path))
            }).await?
        })?;
        println!("mDNS: published {name} on {}", scope.name);
        Ok(Self { runtime, connection, group, scope })
    }

    pub fn scope_is_current(&self) -> bool { self.scope.is_current() }
}

impl Drop for Announcement {
    fn drop(&mut self) {
        let _ = self.runtime.block_on(async {
            timeout(Duration::from_secs(1), async {
                let group = Proxy::new(&self.connection, AVAHI, self.group.as_str(), ENTRY_GROUP).await?;
                group.call::<_, _, ()>("Free", &()).await
            }).await
        });
        // The group is scoped to this connection. Avahi also removes it when
        // the publisher disconnects, including if a normal Free cannot finish.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_refuses_unspecified_public_loopback_and_ipv6_bindings() {
        for address in ["0.0.0.0", "127.0.0.1", "1.1.1.1", "169.254.1.1", "fd00::1"] {
            assert!(Scope::new("lo".into(), address.parse().unwrap()).is_err(), "{address}");
        }
        assert!(Scope::new("lo".into(), "192.168.1.2".parse().unwrap()).is_err());
    }
}
