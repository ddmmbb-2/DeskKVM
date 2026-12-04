//! Tokio runs on its own thread. UI never waits for network I/O.
use crate::{core::Core, discovery, protocol::{QUIC_PORT, MAX_DISCOVERY}, transport};
use anyhow::{Context, Result};
use std::{net::{Ipv4Addr, SocketAddrV4}, sync::Arc, time::Duration};
use tokio::{net::UdpSocket, sync::mpsc};

pub enum Command { Scan, Manual(Ipv4Addr), Connect(String), ConnectTrusted(String, tokio_util::sync::CancellationToken) }
pub fn start(core: Arc<Core>, socket: std::net::UdpSocket) -> Result<mpsc::UnboundedSender<Command>> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::Builder::new().name("crossdesk-network".into()).spawn(move || {
        let result = (|| -> Result<()> {
            let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
            rt.block_on(run(core.clone(),socket,rx))
        })();
        let mut s=core.state.lock().unwrap(); s.ready=false;
        if let Err(e)=result { s.status=format!("Network stopped: {e:#}"); }
    }).context("Start network thread")?;
    Ok(tx)
}
async fn run(core: Arc<Core>, socket: std::net::UdpSocket, mut rx: mpsc::UnboundedReceiver<Command>) -> Result<()> {
    let socket = UdpSocket::from_std(socket)?;
    let ep = transport::endpoint(&core, SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, QUIC_PORT).into()).context("Bind QUIC UDP 55667; check firewall or another CrossDesk instance")?;
    { let mut s=core.state.lock().unwrap(); s.ready=true; s.status="Ready — searching LAN".into(); }
    let mut interval=tokio::time::interval(Duration::from_secs(3)); interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut buf=[0u8;MAX_DISCOVERY+1];
    loop {
        tokio::select! {
            _=interval.tick()=>{
                discovery::prune(&core);
                if let Err(e)=discovery::scan(&socket,&core,None).await { if core.state.lock().unwrap().session.is_none() { core.status(format!("LAN discovery: {e:#}")); } }
            }
            result=socket.recv_from(&mut buf)=>{
                // Windows returns WSAEMSGSIZE for oversized UDP datagrams. Drop only those;
                // a real socket failure exits rather than repeatedly polling a broken socket.
                match result {
                    Ok((n,addr))=>{ if let Err(e)=discovery::receive(&socket,&core,&buf[..n],addr).await { if core.state.lock().unwrap().session.is_none() { core.status(format!("Discovery reply: {e:#}")); } } }
                    Err(e) if e.raw_os_error()==Some(10040)=>{},
                    Err(e) if e.raw_os_error()==Some(10054)=>{}, // Windows UDP ICMP port unreachable
                    Err(e)=>return Err(e.into()),
                }
            }
            incoming=ep.accept()=>{
                let Some(incoming)=incoming else { break; };
                let addr=incoming.remote_address();
                if !discovery::allowed(addr) { incoming.refuse(); continue; }
                match core.begin("Incoming PC".into(),addr.to_string()) {
                    Ok(g)=>{ tokio::spawn(transport::incoming(core.clone(),incoming,g)); }
                    Err(_)=>incoming.refuse(),
                }
            }
            cmd=rx.recv()=>{
                match cmd {
                    Some(Command::Scan)=> match discovery::scan(&socket,&core,None).await { Ok(())=>core.status("LAN scan sent"), Err(e)=>core.status(format!("Scan failed: {e:#}")) },
                    Some(Command::Manual(ip))=>match discovery::scan(&socket,&core,Some(ip)).await { Ok(())=>core.status(format!("Discovery query sent to {ip}")), Err(e)=>core.status(format!("Manual discovery: {e:#}")) },
                    Some(cmd @ (Command::Connect(_) | Command::ConnectTrusted(_, _)))=>{
                        let (id,ticket)=match cmd {Command::Connect(id)=>(id,None),Command::ConnectTrusted(id,t)=>(id,Some(t)),_=>unreachable!()};
                        if ticket.as_ref().is_some_and(|t|t.is_cancelled()||core.trusted(&id).is_none()){continue;}
                        let peer=core.state.lock().unwrap().peers.get(&id).cloned();
                        if let Some(peer)=peer {
                            if !discovery::allowed(peer.addr.into()) { core.status("Peer is outside the directly connected private LAN"); continue; }
                            match core.begin(peer.name.clone(),peer.addr.to_string()) {
                                Ok(g)=>{ if ticket.as_ref().is_some_and(|t|t.is_cancelled()||core.trusted(&id).is_none()){drop(g);continue;} tokio::spawn(transport::outgoing(core.clone(),ep.clone(),peer,g)); }
                                Err(e)=>core.status(e.to_string()),
                            }
                        } else { core.status("Peer discovery expired; scan again"); }
                    }
                    None=>break,
                }
            }
        }
    }
    core.disconnect(); ep.close(0u32.into(),b"Application closed");
    Ok(())
}
