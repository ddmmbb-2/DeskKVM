//! UDP discovery is only a hint; never treats computer names or advertised certificates as authenticated.
use crate::{core::Core, protocol::*};
use anyhow::{ensure, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::{net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4}, sync::Arc, time::{Duration, Instant}, collections::BTreeSet};
use tokio::net::UdpSocket;

pub fn private(ip: Ipv4Addr) -> bool { ip.is_private() || ip.is_link_local() }
fn on_subnet(ip: Ipv4Addr, local: Ipv4Addr, mask: Ipv4Addr) -> bool {
    let mask = u32::from(mask); mask != 0 && u32::from(ip)&mask == u32::from(local)&mask
}
pub fn allowed(addr: SocketAddr) -> bool {
    let IpAddr::V4(ip) = addr.ip() else { return false; };
    if !private(ip) { return false; }
    if_addrs::get_if_addrs().map(|xs| xs.iter().any(|x| match &x.addr {
        if_addrs::IfAddr::V4(v) => private(v.ip) && on_subnet(ip, v.ip, v.netmask), _ => false,
    })).unwrap_or(false)
}
pub async fn scan(socket: &UdpSocket, core: &Core, manual: Option<Ipv4Addr>) -> Result<()> {
    let mut targets = BTreeSet::new();
    if let Some(ip) = manual {
        ensure!(allowed(SocketAddrV4::new(ip, DISCOVERY_PORT).into()), "Only directly connected private IPv4 addresses are allowed");
        targets.insert(ip);
    } else {
        for iface in if_addrs::get_if_addrs()? {
            if let if_addrs::IfAddr::V4(v) = iface.addr {
                if private(v.ip) { if let Some(b) = v.broadcast { targets.insert(b); } }
            }
        }
        ensure!(!targets.is_empty(), "No private IPv4 LAN interface found");
        targets.insert(Ipv4Addr::BROADCAST);
    }
    let bytes = serde_json::to_vec(&Discovery::Query { v: VERSION })?;
    let mut successes = 0;
    let mut last_error = None;
    for ip in targets { match socket.send_to(&bytes, SocketAddrV4::new(ip, DISCOVERY_PORT)).await { Ok(_) => successes += 1, Err(e) => last_error = Some(e) } }
    if successes == 0 { return Err(anyhow::anyhow!("Discovery send failed: {:?}", last_error)); }
    core.state.lock().unwrap().last_scan = Some(Instant::now());
    Ok(())
}
pub async fn receive(socket: &UdpSocket, core: &Arc<Core>, buf: &[u8], addr: SocketAddr) -> Result<()> {
    if buf.len() > MAX_DISCOVERY || addr.port() != DISCOVERY_PORT || !allowed(addr) { return Ok(()); }
    let IpAddr::V4(ip) = addr.ip() else { return Ok(()); };
    let Ok(msg) = serde_json::from_slice::<Discovery>(buf) else { return Ok(()); };
    match msg {
        Discovery::Query { v } if v == VERSION => {
            let bytes = { let s = core.store.lock().unwrap(); serde_json::to_vec(&Discovery::Hello { v: VERSION, name: s.identity.name.clone(), cert: STANDARD.encode(&s.identity.cert) })? };
            ensure!(bytes.len() <= MAX_DISCOVERY, "Local certificate too large for discovery");
            socket.send_to(&bytes, addr).await?;
        }
        Discovery::Hello { v, name, cert } => {
            let Ok(peer) = Peer::from_hello(v, name, cert, ip) else { return Ok(()); };
            if peer.id == core.store.lock().unwrap().identity.id { return Ok(()); }
            let mut s = core.state.lock().unwrap();
            // Bound the untrusted discovery cache. Never evict trusted records here.
            if s.peers.len() < 128 || s.peers.contains_key(&peer.id) { s.peers.insert(peer.id.clone(), peer); }
        }
        _ => {}
    }
    Ok(())
}
pub fn prune(core: &Core) { core.state.lock().unwrap().peers.retain(|_, p| p.seen.elapsed() < Duration::from_secs(15)); }
#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn subnet() { assert!(on_subnet("192.168.1.20".parse().unwrap(),"192.168.1.2".parse().unwrap(),"255.255.255.0".parse().unwrap())); assert!(!on_subnet("192.168.2.20".parse().unwrap(),"192.168.1.2".parse().unwrap(),"255.255.255.0".parse().unwrap())); assert!(!private("8.8.8.8".parse().unwrap())); }
}
