//! Wire protocol only. Keep discovery untrusted and separate from authenticated messages.
use anyhow::{bail, ensure, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Instant;

pub const VERSION: u16 = 6;
pub const QUIC_PORT: u16 = 55667;
pub const DISCOVERY_PORT: u16 = 55668;
pub const DNS_NAME: &str = "crossdesk.local";
pub const MAX_FRAME: usize = 4096;
pub const MAX_DISCOVERY: usize = 1400;

pub fn fingerprint(der: &[u8]) -> String { hex::encode(Sha256::digest(der)) }
pub fn valid_id(id: &str) -> bool { id.len() == 64 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) }
pub fn clean_name(name: &str) -> String {
    let name: String = name.chars().filter(|c| !c.is_control() && !matches!(*c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')).take(48).collect();
    if name.trim().is_empty() { "Unknown PC".into() } else { name }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Discovery { Query { v: u16 }, Hello { v: u16, name: String, cert: String } }
#[derive(Clone)]
pub struct Peer { pub id: String, pub name: String, pub addr: SocketAddrV4, pub cert: Vec<u8>, pub seen: Instant }
impl Peer {
    pub fn from_hello(v: u16, name: String, cert: String, ip: Ipv4Addr) -> Result<Self> {
        ensure!(v == VERSION, "Protocol version mismatch");
        let der = STANDARD.decode(cert)?;
        ensure!(!der.is_empty() && der.len() <= 900, "Invalid certificate length");
        Ok(Self { id: fingerprint(&der), name: clean_name(&name), addr: SocketAddrV4::new(ip, QUIC_PORT), cert: der, seen: Instant::now() })
    }
}

// Never derive Debug on messages containing credentials. Input messages are accepted only after authentication.
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Message {
    Hello { v: u16, id: String, name: String, proof: Option<String> },
    PairRequired, PairConfirmed, Accepted, Rejected,
    Ping { seq: u64 }, Pong { seq: u64 },
    ClipboardConsent { enabled: bool },
    VideoState { state: crate::video::Control },
    InputPulse, Input { packet: crate::input::Packet },
}
pub async fn send(s: &mut quinn::SendStream, m: &Message) -> Result<()> {
    let bytes = serde_json::to_vec(m)?;
    ensure!(bytes.len() <= MAX_FRAME, "Message too large");
    s.write_all(&(bytes.len() as u32).to_be_bytes()).await?;
    s.write_all(&bytes).await?;
    Ok(())
}
pub async fn recv(s: &mut quinn::RecvStream) -> Result<Message> {
    let mut header = [0u8; 4];
    s.read_exact(&mut header).await?;
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > MAX_FRAME { bail!("Invalid frame length"); }
    let mut bytes = vec![0u8; len];
    s.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("Malformed protocol message"))?)
}

// Pairing SAS and reconnect proof use distinct TLS exporter labels. A new connection
// always gets a new SAS; both users must compare the displayed code before approving.
pub fn exported(c: &quinn::Connection, label: &[u8]) -> Result<[u8; 32]> {
    let mut out = [0u8; 32];
    c.export_keying_material(&mut out, label, b"CrossDesk protocol 1").map_err(|_| anyhow::anyhow!("TLS exporter failed"))?;
    Ok(out)
}
pub fn pair_code(c: &quinn::Connection) -> Result<String> {
    let bytes = exported(c, b"crossdesk-v1-pair-code")?;
    let n = u32::from_be_bytes(bytes[..4].try_into().unwrap()) % 1_000_000;
    Ok(format!("{n:06}"))
}
pub fn pairing_secret(c: &quinn::Connection) -> Result<String> { Ok(hex::encode(exported(c, b"crossdesk-v1-pair-secret")?)) }
// Bind reconnect proof to the current TLS session. No saved secret is sent over the wire.
pub fn reconnect_proof(c: &quinn::Connection, secret: &str) -> Result<String> {
    use hmac::{Hmac, Mac};
    let key = hex::decode(secret)?;
    ensure!(key.len() == 32, "Invalid stored credential");
    let challenge = exported(c, b"crossdesk-v1-reconnect")?;
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).map_err(|_| anyhow::anyhow!("Invalid HMAC key"))?;
    mac.update(&challenge);
    Ok(hex::encode(mac.finalize().into_bytes()))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn identity_validation() { assert!(valid_id(&fingerprint(b"test"))); assert!(!valid_id(&"A".repeat(64))); assert!(!valid_id("abc")); }
    #[test] fn names_are_bounded() { assert_eq!(clean_name("\n\t"), "Unknown PC"); assert_eq!(clean_name(&"電".repeat(80)).chars().count(),48); }
    #[test] fn incompatible_discovery_rejected() { assert!(Peer::from_hello(4, "PC".into(), "AA==".into(), Ipv4Addr::LOCALHOST).is_err()); assert!(Peer::from_hello(99, "PC".into(), "AA==".into(), Ipv4Addr::LOCALHOST).is_err()); }
}
