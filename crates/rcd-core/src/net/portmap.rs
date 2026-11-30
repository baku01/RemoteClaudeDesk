//! Asking the home router to forward a port to us: UPnP IGD, then PCP / NAT-PMP. When it
//! works, our socket becomes reachable from the internet as if the router were not there.
//! Behind a carrier NAT (CGNAT) the router's "public" address is itself private, so the
//! mapping only removes the inner NAT; the caller still has to punch through the outer one.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::num::NonZeroU16;
use std::time::Duration;

use anyhow::{anyhow, Context as _, Result};

/// Renewed at half this.
pub const LEASE: Duration = Duration::from_secs(3600);
const DESCRIPTION: &str = "RemoteClaudeDesk";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Upnp,
    Pcp,
    NatPmp,
}

impl Protocol {
    pub fn label(self) -> &'static str {
        match self {
            Protocol::Upnp => "UPnP",
            Protocol::Pcp => "PCP",
            Protocol::NatPmp => "NAT-PMP",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mapping {
    pub protocol: Protocol,
    /// The router's outside address for our port. Private (CGNAT) when there is a carrier NAT.
    pub external: SocketAddr,
}

/// The router and our address on its network.
fn gateway_and_local_ip() -> Result<(Ipv4Addr, Ipv4Addr)> {
    let gateway = netdev::get_default_gateway().map_err(|e| anyhow!("{e}"))?;
    let gateway_ip = *gateway.ipv4.first().context("the default gateway has no IPv4 address")?;
    let iface = netdev::get_default_interface().map_err(|e| anyhow!("{e}"))?;
    let local_ip = iface
        .ipv4
        .first()
        .map(|net| net.addr())
        .context("the default interface has no IPv4 address")?;
    Ok((gateway_ip, local_ip))
}

/// Tries to forward UDP `port` (on all protocols) to this machine for `LEASE`.
pub async fn map(port: u16) -> Result<Mapping> {
    let (gateway_ip, local_ip) = gateway_and_local_ip()?;
    match map_upnp(gateway_ip, local_ip, port).await {
        Ok(m) => Ok(m),
        Err(upnp) => map_pcp_or_natpmp(gateway_ip, local_ip, port)
            .await
            .map_err(|other| anyhow!("UPnP: {upnp:#}; PCP/NAT-PMP: {other:#}")),
    }
}

async fn map_upnp(gateway_ip: Ipv4Addr, local_ip: Ipv4Addr, port: u16) -> Result<Mapping> {
    use igd_next::{aio::tokio::search_gateway, PortMappingProtocol, SearchOptions};
    let mut options = SearchOptions::default();
    options.timeout = Some(Duration::from_secs(3));
    options.single_search_timeout = Some(Duration::from_secs(1));
    options.allowed_gateway_ips = vec![IpAddr::V4(gateway_ip)];
    let gateway = search_gateway(options).await?;
    let local = SocketAddr::V4(SocketAddrV4::new(local_ip, port));
    let lease = LEASE.as_secs() as u32;
    // Same port outside when free, otherwise whatever the router picks.
    let external_port = match gateway.add_port(PortMappingProtocol::UDP, port, local, lease, DESCRIPTION).await {
        Ok(()) => port,
        Err(_) => gateway.add_any_port(PortMappingProtocol::UDP, local, lease, DESCRIPTION).await?,
    };
    let external_ip = gateway.get_external_ip().await?;
    Ok(Mapping {
        protocol: Protocol::Upnp,
        external: SocketAddr::new(external_ip, external_port),
    })
}

async fn map_pcp_or_natpmp(gateway_ip: Ipv4Addr, local_ip: Ipv4Addr, port: u16) -> Result<Mapping> {
    use crab_nat::{InternetProtocol, PortMapping, PortMappingOptions, PortMappingType, TimeoutConfig};
    let internal = NonZeroU16::new(port).context("port 0 cannot be mapped")?;
    let options = PortMappingOptions {
        external_port: Some(internal),
        lifetime_seconds: Some(LEASE.as_secs() as u32),
        timeout_config: Some(TimeoutConfig {
            initial_timeout: Duration::from_millis(250),
            max_retries: 2,
            max_retry_timeout: Some(Duration::from_secs(1)),
        }),
    };
    let mapping = PortMapping::new(gateway_ip.into(), IpAddr::V4(local_ip), InternetProtocol::Udp, internal, options)
        .await
        .map_err(|e| anyhow!("{e}"))?;
    let external_port = mapping.external_port().get();
    let (protocol, external_ip) = match mapping.mapping_type() {
        PortMappingType::Pcp { external_ip, .. } => (Protocol::Pcp, Some(external_ip)),
        PortMappingType::NatPmp => (Protocol::NatPmp, None),
    };
    // NAT-PMP does not say the outside address in the mapping; the caller pairs the port with
    // the address STUN reported.
    Ok(Mapping {
        protocol,
        external: SocketAddr::new(external_ip.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED)), external_port),
    })
}
