//! Portable identity and trust. Persist before reporting successful changes.
//! Never copy data/ to a second computer: it contains private keys and credentials.
use crate::protocol::{clean_name, fingerprint, valid_id, DNS_NAME};
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::{Path, PathBuf}, collections::BTreeMap};

#[derive(Serialize, Deserialize)]
struct IdentityFile { cert: String, key: String }
pub struct Identity { pub id: String, pub name: String, pub cert: Vec<u8>, pub key: Vec<u8> }
#[derive(Clone, Serialize, Deserialize)]
pub struct Trusted { pub id: String, pub name: String, pub secret: String }
pub struct Store { pub identity: Identity, pub trusted: BTreeMap<String, Trusted>, dir: PathBuf }

pub(crate) fn write_atomic<T: Serialize>(path: &Path, data: &T) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().context("No parent directory")?)?;
    serde_json::to_writer_pretty(&mut tmp, data)?;
    tmp.write_all(b"\n")?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let data = fs::read(path).with_context(|| format!("Read {}",path.display()))?;
    ensure!(data.len() <= 1024*1024, "State file too large");
    serde_json::from_slice(&data).with_context(|| format!("Invalid state file {}",path.display()))
}
impl Store {
    pub fn data_dir(&self) -> &Path { &self.dir }
    pub fn open(dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&dir)?;
        let identity_path = dir.join("identity.json");
        let trust_path = dir.join("trusted.json");
        let file: IdentityFile = if identity_path.try_exists()? { read_json(&identity_path)? } else {
            ensure!(!trust_path.try_exists()?, "Identity missing but trust file exists; restore identity or move data folder aside");
            let rcgen::CertifiedKey { cert, key_pair } = rcgen::generate_simple_self_signed(vec![DNS_NAME.into()])?;
            let file = IdentityFile { cert: STANDARD.encode(cert.der().as_ref()), key: STANDARD.encode(key_pair.serialize_der()) };
            write_atomic(&identity_path, &file)?;
            file
        };
        let cert = STANDARD.decode(file.cert)?;
        let key = STANDARD.decode(file.key)?;
        ensure!(!cert.is_empty() && !key.is_empty(), "Empty identity");
        let name = clean_name(&std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "CrossDesk PC".into()));
        let trusted: BTreeMap<String, Trusted> = if trust_path.try_exists()? { read_json(&trust_path)? } else { BTreeMap::new() };
        for (id, t) in &trusted { ensure!(id == &t.id && valid_id(id) && valid_id(&t.secret), "Invalid trust record"); }
        Ok(Self { identity: Identity { id: fingerprint(&cert), name, cert, key }, trusted, dir })
    }
    pub fn trust(&mut self, record: Trusted) -> Result<()> {
        ensure!(valid_id(&record.id) && valid_id(&record.secret), "Invalid trust record");
        let mut next = self.trusted.clone(); next.insert(record.id.clone(), record);
        write_atomic(&self.dir.join("trusted.json"), &next)?; self.trusted = next; Ok(())
    }
    pub fn remove(&mut self, id: &str) -> Result<()> {
        let mut next = self.trusted.clone(); next.remove(id);
        write_atomic(&self.dir.join("trusted.json"), &next)?; self.trusted = next; Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn identity_and_trust_persist() -> Result<()> {
        let d = tempfile::tempdir()?; let mut a = Store::open(d.path().into())?;
        let id = a.identity.id.clone(); let peer = "a".repeat(64);
        a.trust(Trusted { id: peer.clone(), name: "PC".into(), secret: "b".repeat(64) })?;
        let mut b = Store::open(d.path().into())?; assert_eq!(id,b.identity.id); assert!(b.trusted.contains_key(&peer));
        b.remove(&peer)?; assert!(Store::open(d.path().into())?.trusted.is_empty()); Ok(())
    }
    #[test] fn corrupt_identity_is_not_overwritten() -> Result<()> {
        let d = tempfile::tempdir()?; let p = d.path().join("identity.json"); fs::write(&p,b"bad")?;
        assert!(Store::open(d.path().into()).is_err()); assert_eq!(fs::read(p)?, b"bad"); Ok(())
    }
}
