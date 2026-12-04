//! Shared UI state. Never hold a Mutex guard across an await. Only one session at a time.
use crate::{protocol::Peer, store::{Store, Trusted}};
use anyhow::{bail, Result};
use std::{collections::BTreeMap, sync::{Arc, Mutex}, time::Instant};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

pub struct Prompt { pub name: String, pub address: String, pub id: String, pub code: String, pub reply: oneshot::Sender<bool> }
pub struct Session { pub name: String, pub address: String, pub stage: &'static str, pub cancel: CancellationToken, pub last_ms: Option<f64>, pub count: u64, pub min_ms: Option<f64>, pub max_ms: Option<f64>, pub sum_ms: f64 }
#[derive(Default)]
pub struct State { pub ready: bool, pub status: String, pub peers: BTreeMap<String, Peer>, pub prompt: Option<Prompt>, pub session: Option<Session>, pub last_scan: Option<Instant> }
pub struct Core { pub video: Arc<crate::video::Bridge>, pub clipboard: Arc<crate::clipboard::Bridge>, pub input: Arc<crate::input::Bridge>, pub store: Mutex<Store>, pub state: Mutex<State> }
impl Core {
    pub fn new(store: Store) -> Arc<Self> { Arc::new(Self { video: crate::video::Bridge::new(), clipboard: crate::clipboard::Bridge::new(store.data_dir().join("clipboard-cache")), input: crate::input::Bridge::new(), store: Mutex::new(store), state: Mutex::new(State { status: "Starting network…".into(), ..Default::default() }) }) }
    pub fn begin(self: &Arc<Self>, name: String, address: String) -> Result<SessionGuard> {
        let mut s = self.state.lock().unwrap();
        if s.session.is_some() { bail!("A session is already active"); }
        let cancel = CancellationToken::new();
        s.session = Some(Session { name, address, stage: "Connecting", cancel: cancel.clone(), last_ms: None, count: 0, min_ms: None, max_ms: None, sum_ms: 0. });
        s.status = "Establishing encrypted connection…".into();
        Ok(SessionGuard { core: self.clone(), cancel, result: "Disconnected".into() })
    }
    pub fn status(&self, text: impl Into<String>) { self.state.lock().unwrap().status = text.into(); }
    pub fn stage(&self, stage: &'static str) { if let Some(s) = self.state.lock().unwrap().session.as_mut() { s.stage = stage; } }
    pub fn identify(&self, name: String) { if let Some(s) = self.state.lock().unwrap().session.as_mut() { s.name = name; } }
    pub fn prompt(&self, name: String, address: String, id: String, code: String) -> oneshot::Receiver<bool> {
        let (tx, rx) = oneshot::channel();
        let mut s = self.state.lock().unwrap(); s.prompt = Some(Prompt { name, address, id, code, reply: tx });
        rx
    }
    pub fn approve(&self, accepted: bool) { if let Some(p) = self.state.lock().unwrap().prompt.take() { let _ = p.reply.send(accepted); } }
    pub fn clear_prompt(&self) { self.state.lock().unwrap().prompt = None; }
    pub fn disconnect(&self) { if let Some(s) = &self.state.lock().unwrap().session { s.cancel.cancel(); } }
    pub fn record_rtt(&self, ms: f64) {
        if let Some(s) = self.state.lock().unwrap().session.as_mut() {
            s.count += 1; s.last_ms = Some(ms); s.sum_ms += ms;
            s.min_ms = Some(s.min_ms.map_or(ms, |x| x.min(ms))); s.max_ms = Some(s.max_ms.map_or(ms, |x| x.max(ms)));
        }
    }
    pub fn trusted(&self, id: &str) -> Option<Trusted> { self.store.lock().unwrap().trusted.get(id).cloned() }
    pub fn save_trust(&self, t: Trusted) -> Result<()> { self.store.lock().unwrap().trust(t) }
    pub fn remove(&self, id: &str) -> Result<()> {
        // Same mutex as begin(): prevent revocation racing with a new session.
        let mut s = self.state.lock().unwrap();
        if s.session.is_some() { bail!("Disconnect before removing a trusted device"); }
        self.store.lock().unwrap().remove(id)?;
        s.status = "Trust removed locally; remove this PC on the other side as well".into(); Ok(())
    }
}
pub struct SessionGuard { core: Arc<Core>, pub cancel: CancellationToken, pub result: String }
impl Drop for SessionGuard {
    fn drop(&mut self) { let mut s = self.core.state.lock().unwrap(); s.prompt = None; s.session = None; s.status = std::mem::take(&mut self.result); }
}
