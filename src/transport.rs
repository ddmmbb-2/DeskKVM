//! QUIC session lifecycle: TLS -> peer authentication -> user consent (new peers only)
//! -> authenticated ping/pong, input, clipboard and desktop updates.
use crate::{core::{Core, SessionGuard}, protocol::*, store::Trusted};
use anyhow::{bail, ensure, Context, Result};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use std::{net::SocketAddr, sync::Arc, time::{Duration, Instant}};
use subtle::ConstantTimeEq;
use tokio::time::timeout;
#[cfg(test)] use tokio::time::sleep;

const IO_TIMEOUT: Duration = Duration::from_secs(7);
const PAIR_TIMEOUT: Duration = Duration::from_secs(90);
// Application close codes: 0 = ordinary disconnect, 1 = authentication refused.
// Do not write a final rejection frame and immediately close: Quinn may discard
// pending stream data. The close frame itself carries the rejection outcome.
const AUTH_REJECTED: u32 = 1;

fn reject(c: &quinn::Connection, reason: &str) -> anyhow::Error {
    c.close(AUTH_REJECTED.into(), b"Authentication rejected");
    anyhow::anyhow!("{reason}")
}

// Inspect the peer's authenticated transport close reason BEFORE closing locally.
// Keep actual network errors/timeouts distinct from deliberate authentication refusal.
fn finish_session(c: &quinn::Connection, result: Result<()>) -> Result<()> {
    let close = c.close_reason();
    if result.is_err() {
        if let Some(quinn::ConnectionError::ApplicationClosed(ref remote)) = close {
            if remote.error_code == quinn::VarInt::from_u32(AUTH_REJECTED) {
                return Err(anyhow::anyhow!("Peer rejected authentication; if trust differs, remove it on BOTH PCs and pair again"));
            }
        }
    }
    if close.is_none() { c.close(0u32.into(), b"Session ended"); }
    result
}

pub fn endpoint(core: &Core, addr: SocketAddr) -> Result<quinn::Endpoint> {
    let (cert, key) = { let s = core.store.lock().unwrap(); (s.identity.cert.clone(), s.identity.key.clone()) };
    let mut config = quinn::ServerConfig::with_single_cert(vec![CertificateDer::from(cert)], PrivatePkcs8KeyDer::from(key).into())?;
    let mut transport = quinn::TransportConfig::default();
    transport.max_concurrent_bidi_streams(2u32.into()).max_concurrent_uni_streams(1u32.into()).keep_alive_interval(Some(Duration::from_secs(3)));
    config.transport_config(Arc::new(transport));
    config.migration(false);
    Ok(quinn::Endpoint::server(config, addr)?)
}
fn client_config(peer: &Peer) -> Result<quinn::ClientConfig> {
    ensure!(fingerprint(&peer.cert) == peer.id, "Discovery certificate mismatch");
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from(peer.cert.clone()))?;
    let mut cfg = quinn::ClientConfig::with_root_certificates(Arc::new(roots))?;
    let mut transport = quinn::TransportConfig::default();
    transport.max_concurrent_bidi_streams(1u32.into()).max_concurrent_uni_streams(1u32.into()).keep_alive_interval(Some(Duration::from_secs(3)));
    cfg.transport_config(Arc::new(transport)); Ok(cfg)
}
fn check_cert(c: &quinn::Connection, peer: &Peer) -> Result<()> {
    let identity = c.peer_identity().context("Missing TLS certificate")?;
    let certs = identity.downcast::<Vec<CertificateDer<'static>>>().map_err(|_| anyhow::anyhow!("Unexpected TLS certificate format"))?;
    ensure!(certs.first().map(|cert| cert.as_ref()) == Some(peer.cert.as_slice()), "TLS peer certificate differs from selected device"); Ok(())
}
async fn read(r: &mut quinn::RecvStream) -> Result<Message> { timeout(IO_TIMEOUT, recv(r)).await.context("Peer did not respond")? }
async fn write(s: &mut quinn::SendStream, m: &Message) -> Result<()> { timeout(IO_TIMEOUT, send(s,m)).await.context("Send timed out")? }
async fn consent(core: &Core, c: &quinn::Connection, name: String, id: String) -> Result<bool> {
    core.stage("Verify pairing code");
    let rx = core.prompt(name, c.remote_address().to_string(), id, pair_code(c)?);
    // Closing the peer's connection must dismiss an outstanding local dialog too.
    let accepted = tokio::select! {
        reply = timeout(PAIR_TIMEOUT, rx) => reply.context("Pairing expired").map(|r| r.unwrap_or(false)),
        error = c.closed() => Err(error.into()),
    };
    core.clear_prompt();
    accepted
}
fn authenticate_proof(c: &quinn::Connection, record: &Trusted, proof: Option<String>) -> Result<bool> {
    let Some(proof) = proof else { return Ok(false); };
    let expected = reconnect_proof(c, &record.secret)?;
    Ok(bool::from(proof.as_bytes().ct_eq(expected.as_bytes())))
}
async fn client_auth(core: &Core, c: &quinn::Connection, peer: &Peer, s: &mut quinn::SendStream, r: &mut quinn::RecvStream) -> Result<()> {
    check_cert(c, peer)?;
    let (id,name) = { let store = core.store.lock().unwrap(); (store.identity.id.clone(), store.identity.name.clone()) };
    let trusted = core.trusted(&peer.id);
    let proof = trusted.as_ref().map(|t| reconnect_proof(c, &t.secret)).transpose()?;
    write(s, &Message::Hello { v: VERSION, id, name, proof }).await?;
    match read(r).await? {
        Message::Accepted if trusted.is_some() => Ok(()),
        Message::PairRequired if trusted.is_none() => {
            if !consent(core,c,peer.name.clone(),peer.id.clone()).await? { return Err(reject(c, "Pairing rejected locally")); }
            write(s,&Message::PairConfirmed).await?;
            match timeout(PAIR_TIMEOUT + IO_TIMEOUT, recv(r)).await.context("Peer pairing timed out")?? {
                Message::Accepted => core.save_trust(Trusted { id: peer.id.clone(), name: peer.name.clone(), secret: pairing_secret(c)? }),
                _ => bail!("Peer rejected pairing"),
            }
        }
        Message::Rejected => bail!("Peer rejected authentication; if trust differs, remove it on BOTH PCs and pair again"),
        _ => bail!("Unexpected authentication response; remove mismatched trust on BOTH PCs"),
    }
}
async fn server_auth(core: &Core, c: &quinn::Connection, s: &mut quinn::SendStream, r: &mut quinn::RecvStream) -> Result<()> {
    let Message::Hello { v, id, name, proof } = read(r).await? else { bail!("Expected hello"); };
    ensure!(v == VERSION && valid_id(&id), "Invalid protocol or peer identity");
    ensure!(id != core.store.lock().unwrap().identity.id, "Duplicate identity: do not copy data between PCs");
    let name = clean_name(&name); core.identify(name.clone());
    if let Some(t) = core.trusted(&id) {
        if !authenticate_proof(c, &t, proof)? { return Err(reject(c, "Authentication rejected: trusted peer credential mismatch")); }
        write(s,&Message::Accepted).await?; return Ok(());
    }
    if proof.is_some() { return Err(reject(c, "Authentication rejected: peer has stale trust; remove on both PCs and pair again")); }
    write(s,&Message::PairRequired).await?;
    // Both sides approve independently, so neither waits for the other to show the code.
    let local = consent(core,c,name.clone(),id.clone());
    let remote = async { timeout(PAIR_TIMEOUT + IO_TIMEOUT, recv(r)).await.context("Peer pairing timed out")? };
    // Early rejection/cancellation should not wait out the other side's dialog.
    let local = async {
        if !local.await? { return Err(reject(c, "Pairing rejected locally")); }
        Ok(())
    };
    let remote = async {
        match remote.await? {
            Message::PairConfirmed => Ok(()),
            // Accept the previous version's rejection message, but don't send it.
            Message::Rejected => Err(reject(c, "Pairing rejected by peer")),
            _ => Err(reject(c, "Pairing rejected: unexpected confirmation message")),
        }
    };
    if let Err(e) = tokio::try_join!(local, remote) { core.clear_prompt(); return Err(e); }
    core.save_trust(Trusted { id, name, secret: pairing_secret(c)? })?;
    write(s,&Message::Accepted).await?; Ok(())
}
// One ordered input stream for MVP: key/button ordering is preserved. Separate
// writer and reader futures; never cancel a partially read frame and resume it.
async fn connected(core: &Core, c: &quinn::Connection, mut s: quinn::SendStream, mut r: quinn::RecvStream, client: bool) -> Result<()> {
    use crate::input::{Queued,MAX_AGE};
    let cancel=core.state.lock().unwrap().session.as_ref().context("No active session")?.cancel.clone();
    let (_link,tx,mut rx)=core.input.attach(cancel);
    let _clipboard_link=core.clipboard.attach();
    let _video_link=core.video.attach();
    s.set_priority(10)?;
    core.stage("Connected"); core.status("Authenticated QUIC connection");
    let pending=std::sync::Mutex::new(None::<(u64,Instant)>);
    let reader=async {
        loop {
            let m=read(&mut r).await?; core.input.touch();
            match m {
                Message::Ping{seq} if !client=>{
                    tx.try_send(Queued{at:Instant::now(),msg:Message::Pong{seq}}).map_err(|_|anyhow::anyhow!("Control queue full"))?;
                    core.record_rtt(c.rtt().as_secs_f64()*1000.);
                },
                Message::Pong{seq} if client=>{
                    let p=pending.lock().unwrap().take();
                    match p {Some((n,t)) if n==seq=>core.record_rtt(t.elapsed().as_secs_f64()*1000.),_=>bail!("Unexpected pong")}
                },
                Message::InputPulse=>{},
                Message::ClipboardConsent{enabled}=>core.clipboard.peer_enabled(enabled),
                Message::VideoState{state}=>core.video.peer_state(state),
                Message::Input{packet}=>ensure!(core.input.receive(packet),"Invalid input packet or queue overflow"),
                _=>bail!("Unexpected message after authentication"),
            }
        }
        #[allow(unreachable_code)] Ok::<(),anyhow::Error>(())
    };
    let writer=async {
        let mut pulse=tokio::time::interval(Duration::from_millis(250));
        let mut ping=tokio::time::interval(Duration::from_secs(1));
        pulse.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut seq=0u64;
        let mut clipboard_enabled=false;
        let mut video_state=crate::video::Control::default();
        loop {
            let m=tokio::select! {
                _=pulse.tick()=>{let enabled=core.clipboard.snapshot().local; if enabled!=clipboard_enabled {clipboard_enabled=enabled;Message::ClipboardConsent{enabled}} else {let state=core.video.control(); if state!=video_state {video_state=state;Message::VideoState{state}} else {Message::InputPulse}}},
                _=ping.tick(),if client=>{
                    let mut p=pending.lock().unwrap();
                    if let Some((_,t))=*p {ensure!(t.elapsed()<IO_TIMEOUT,"Ping timed out");continue;}
                    seq=seq.wrapping_add(1); *p=Some((seq,Instant::now())); Message::Ping{seq}
                },
                q=rx.recv()=>{let q=q.context("Control queue closed")?;ensure!(q.at.elapsed()<MAX_AGE,"Input queue is stale");q.msg}
            };
            timeout(MAX_AGE,send(&mut s,&m)).await.context("Control stream stalled")??;
        }
        #[allow(unreachable_code)] Ok::<(),anyhow::Error>(())
    };
    // Clipboard has independent bidirectional streams. Its errors must not end input.
    tokio::select! {r=reader=>r,r=writer=>r,_=crate::clipboard::run(core.clipboard.clone(),c.clone())=>Err(anyhow::anyhow!("Clipboard session ended")),_=crate::video::run(core.video.clone(),c.clone())=>Err(anyhow::anyhow!("Video session ended"))}
}
async fn client_session(core: &Core, c: &quinn::Connection, peer: &Peer) -> Result<()> {
    let (mut s,mut r) = timeout(IO_TIMEOUT,c.open_bi()).await.context("Open stream timed out")??;
    client_auth(core,c,peer,&mut s,&mut r).await?;
    connected(core,c,s,r,true).await
}
async fn server_session(core: &Core, c: &quinn::Connection) -> Result<()> {
    let (mut s,mut r) = timeout(IO_TIMEOUT,c.accept_bi()).await.context("No control stream received")??;
    server_auth(core,c,&mut s,&mut r).await?;
    connected(core,c,s,r,false).await
}
pub async fn outgoing(core: Arc<Core>, ep: quinn::Endpoint, peer: Peer, mut guard: SessionGuard) {
    let cancel = guard.cancel.clone();
    let work = async {
        let cfg = client_config(&peer)?;
        let c = timeout(IO_TIMEOUT,ep.connect_with(cfg,peer.addr.into(),DNS_NAME)?).await.context("TLS handshake timed out")??;
        let result = tokio::select! { _ = cancel.cancelled() => Ok(()), result = client_session(&core,&c,&peer) => result };
        finish_session(&c, result)
    };
    let result = tokio::select! { biased; r = work => r, _ = cancel.cancelled() => Ok(()) };
    guard.result = match result { Ok(()) => "Disconnected".into(), Err(e) => format!("Connection ended: {e:#}") };
}
pub async fn incoming(core: Arc<Core>, incoming: quinn::Incoming, mut guard: SessionGuard) {
    let cancel = guard.cancel.clone();
    let work = async {
        let c = timeout(IO_TIMEOUT,incoming).await.context("TLS handshake timed out")??;
        let result = tokio::select! { _ = cancel.cancelled() => Ok(()), result = server_session(&core,&c) => result };
        finish_session(&c, result)
    };
    let result = tokio::select! { biased; r = work => r, _ = cancel.cancelled() => Ok(()) };
    guard.result = match result { Ok(()) => "Disconnected".into(), Err(e) => format!("Connection ended: {e:#}") };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use std::net::SocketAddrV4;
    fn peer_of(core: &Core, addr: SocketAddr) -> Peer {
        let store = core.store.lock().unwrap();
        let SocketAddr::V4(addr) = addr else { panic!("IPv4 required") };
        Peer { id: store.identity.id.clone(), name: store.identity.name.clone(), cert: store.identity.cert.clone(), addr: SocketAddrV4::new(*addr.ip(),addr.port()), seen: Instant::now() }
    }
    async fn until(mut f: impl FnMut() -> bool) { timeout(Duration::from_secs(10),async { while !f() { sleep(Duration::from_millis(20)).await; } }).await.expect("condition timed out"); }
    fn assert_rejected(core: &Core) {
        let state = core.state.lock().unwrap();
        assert!(state.session.is_none() && state.prompt.is_none(), "Rejected session not cleared");
        assert!(state.status.contains("rejected"), "Expected explicit rejection, got: {}", state.status);
    }
    #[tokio::test]
    async fn pair_reconnect_and_revoke() -> Result<()> {
        let da = tempfile::tempdir()?; let db = tempfile::tempdir()?;
        let a = Core::new(Store::open(da.path().into())?); let b = Core::new(Store::open(db.path().into())?);
        let ea = endpoint(&a,"127.0.0.1:0".parse()?)?; let eb = endpoint(&b,"127.0.0.1:0".parse()?)?;
        let pa = peer_of(&a,ea.local_addr()?); let pb = peer_of(&b,eb.local_addr()?);
        let listener = { let b=b.clone(); let eb=eb.clone(); tokio::spawn(async move { while let Some(i)=eb.accept().await { let Ok(g)=b.begin("incoming".into(),i.remote_address().to_string()) else { i.refuse(); continue; }; tokio::spawn(incoming(b.clone(),i,g)); } }) };
        let start = || { let g=a.begin(pb.name.clone(),pb.addr.to_string()).unwrap(); tokio::spawn(outgoing(a.clone(),ea.clone(),pb.clone(),g)) };
        // Reject from either side while the other side's dialog is still open.
        // No arbitrary sleeps: wait for both sessions to end, then assert the actual outcome.
        for reject_on_a in [true, false] {
            let task=start(); until(|| a.state.lock().unwrap().prompt.is_some() && b.state.lock().unwrap().prompt.is_some()).await;
            if reject_on_a { a.approve(false); } else { b.approve(false); }
            timeout(Duration::from_secs(10),task).await??;
            until(|| b.state.lock().unwrap().session.is_none()).await;
            assert!(a.trusted(&pb.id).is_none() && b.trusted(&pa.id).is_none());
            assert_rejected(&a);
            assert_rejected(&b);
        }
        // Approve matching codes; both sides persist the same session-derived secret.
        let task=start(); until(|| a.state.lock().unwrap().prompt.is_some() && b.state.lock().unwrap().prompt.is_some()).await;
        assert_eq!(a.state.lock().unwrap().prompt.as_ref().unwrap().code,b.state.lock().unwrap().prompt.as_ref().unwrap().code);
        a.approve(true); b.approve(true);
        until(|| a.state.lock().unwrap().session.as_ref().is_some_and(|s| s.count>0)).await;
        assert_eq!(a.trusted(&pb.id).unwrap().secret,b.trusted(&pa.id).unwrap().secret);
        // Authenticated input frames traverse the ordered stream in both directions.
        use crate::input::{Packet,Side};
        assert!(a.input.send(a.input.snapshot().epoch,Packet::Request{id:7,side:Side::Right,y:32000}));
        let mut received=false;
        until(|| {received|=b.input.drain(b.input.snapshot().epoch).iter().any(|(_,p)|matches!(p,Packet::Request{id:7,side:Side::Right,y:32000}));received}).await;
        assert!(b.input.send(b.input.snapshot().epoch,Packet::Grant{id:7}));
        let mut received=false;
        until(|| {received|=a.input.drain(a.input.snapshot().epoch).iter().any(|(_,p)|matches!(p,Packet::Grant{id:7}));received}).await;
        a.disconnect(); task.await?; until(|| b.state.lock().unwrap().session.is_none()).await;
        // Reconnect without a prompt, then revoke B's trust and verify refusal.
        let task=start(); until(|| a.state.lock().unwrap().session.as_ref().is_some_and(|s| s.count>0)).await;
        assert!(a.state.lock().unwrap().prompt.is_none() && b.state.lock().unwrap().prompt.is_none());
        a.disconnect(); task.await?; until(|| b.state.lock().unwrap().session.is_none()).await;
        b.remove(&pa.id)?;
        // Repeat the original failure path; a stale credential must never connect.
        for _ in 0..3 {
            let task=start(); timeout(Duration::from_secs(10),task).await??;
            until(|| b.state.lock().unwrap().session.is_none()).await;
            assert_rejected(&a);
            assert_rejected(&b);
            assert!(a.trusted(&pb.id).is_some() && b.trusted(&pa.id).is_none());
        }
        // Both sides removing trust must allow a new, explicitly approved pairing.
        a.remove(&pb.id)?;
        let task=start(); until(|| a.state.lock().unwrap().prompt.is_some() && b.state.lock().unwrap().prompt.is_some()).await;
        a.approve(true); b.approve(true);
        until(|| a.state.lock().unwrap().session.as_ref().is_some_and(|s| s.count>0)).await;
        assert_eq!(a.trusted(&pb.id).unwrap().secret,b.trusted(&pa.id).unwrap().secret);
        a.disconnect(); task.await?; until(|| b.state.lock().unwrap().session.is_none()).await;
        ea.close(0u32.into(),b"test"); eb.close(0u32.into(),b"test"); listener.abort(); Ok(())
    }
}
