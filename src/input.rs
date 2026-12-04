//! Session bridge. Only an authenticated QUIC session may attach. Bounded queues,
//! epoch isolation and a short heartbeat lease prevent stale input from surviving disconnect.
use crate::protocol::Message;
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, sync::{Arc,Mutex,atomic::{AtomicBool,Ordering}}, time::{Duration,Instant}};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub const LEASE: Duration = Duration::from_millis(1500);
pub const MAX_AGE: Duration = Duration::from_millis(350);
const CAP: usize = 128;
#[derive(Clone,Copy,Debug,PartialEq,Eq,Serialize,Deserialize)]
#[serde(rename_all="snake_case")]
pub enum Side { Left, Right }
impl Side { pub fn opposite(self)->Self { match self {Self::Left=>Self::Right,Self::Right=>Self::Left} } }
#[derive(Clone,Copy,Debug,PartialEq,Eq,PartialOrd,Ord,Serialize,Deserialize)]
pub struct Key {pub vk:u16,pub scan:u16,pub extended:bool}
#[derive(Clone,Copy,Debug,Serialize,Deserialize)]
#[serde(tag="event",rename_all="snake_case")]
pub enum Event { Move{dx:i32,dy:i32}, Key{key:Key,down:bool}, Button{button:u8,down:bool}, Wheel{delta:i32,horizontal:bool} }
impl Event { pub fn valid(self)->bool { match self {
    Self::Move{dx,dy}=>dx.unsigned_abs()<=8192 && dy.unsigned_abs()<=8192,
    Self::Key{key,..}=> (1..=254).contains(&key.vk) && key.scan<=255 && key.vk!=0x91,
    Self::Button{button,..}=>(1..=5).contains(&button),
    Self::Wheel{delta,..}=>delta.unsigned_abs()<=32767,
} } }
#[derive(Clone,Copy,Debug,Serialize,Deserialize)]
#[serde(tag="action",rename_all="snake_case")]
pub enum Packet { Request{id:u64,side:Side,y:u16}, Grant{id:u64}, Stop{id:u64}, Event{id:u64,input:Event} }
impl Packet {pub fn valid(self)->bool {match self {Self::Event{id,input}=>id!=0 && input.valid(),Self::Request{id,..}|Self::Grant{id}|Self::Stop{id}=>id!=0}}}
pub struct Queued {pub at:Instant,pub msg:Message}
struct Link {tx:mpsc::Sender<Queued>,cancel:CancellationToken,last_rx:Instant,incoming:VecDeque<(Instant,Packet)>}
// Local-only gate: readiness belongs to a specific control attempt, never to the peer.
#[derive(Debug)]
struct VisualGate {required:bool,ready:bool,generation:u64,since:Instant}
impl VisualGate {
    fn new()->Self{Self{required:true,ready:false,generation:0,since:Instant::now()}}
    fn begin(&mut self){self.generation=self.generation.wrapping_add(1);self.ready=false;self.since=Instant::now();}
    fn permits(&self)->bool{!self.required||self.ready}
}
struct State {visual:VisualGate,ready:bool,enabled:bool,side:Side,epoch:u64,link:Option<Link>,mode:&'static str,detail:String}
pub struct Bridge {state:Mutex<State>,pub shutdown:AtomicBool,worker:Mutex<Option<std::thread::JoinHandle<()>>>}
pub struct Snapshot {pub visual_required:bool,pub visual_ready:bool,pub generation:u64,pub ready:bool,pub enabled:bool,pub side:Side,pub epoch:u64,pub live:bool,pub mode:&'static str,pub detail:String}
impl Bridge {
    pub fn new()->Arc<Self>{Arc::new(Self{state:Mutex::new(State{visual:VisualGate::new(),ready:false,enabled:false,side:Side::Right,epoch:0,link:None,mode:"Local",detail:"Windows input not initialized".into()}),shutdown:AtomicBool::new(false),worker:Mutex::new(None)})}
    pub fn snapshot(&self)->Snapshot{let s=self.state.lock().unwrap();Snapshot{visual_required:s.visual.required,visual_ready:s.visual.ready,generation:s.visual.generation,ready:s.ready,enabled:s.enabled,side:s.side,epoch:s.epoch,live:s.link.as_ref().is_some_and(|l|!l.cancel.is_cancelled() && l.last_rx.elapsed()<LEASE),mode:s.mode,detail:s.detail.clone()}}
    pub fn enable(&self,value:bool){let mut s=self.state.lock().unwrap();s.enabled=value && s.ready && s.link.is_some();if !s.enabled{s.visual.ready=false;}}
    pub fn visual_required(&self,value:bool){let mut s=self.state.lock().unwrap();if s.mode=="Local"{s.visual.required=value;s.visual.ready=false;}}
    pub fn visual_ready(&self,epoch:u64,generation:u64)->bool{let mut s=self.state.lock().unwrap();if s.epoch!=epoch||s.visual.generation!=generation||s.mode!="Outbound"||!s.enabled{return false;}s.visual.ready=true;true}
    #[cfg(any(windows,test))] pub fn can_forward(&self)->bool{let s=self.state.lock().unwrap();s.enabled&&s.visual.permits()&&s.link.as_ref().is_some_and(|l|!l.cancel.is_cancelled()&&l.last_rx.elapsed()<LEASE)}
    #[cfg(windows)] pub fn visual_expired(&self)->bool{let s=self.state.lock().unwrap();s.visual.required&&!s.visual.ready&&s.visual.since.elapsed()>Duration::from_secs(15)}
    pub fn side(&self,side:Side){let mut s=self.state.lock().unwrap();if s.mode=="Local"{s.side=side;}}
    pub fn status(&self,mode:&'static str,detail:&str){let mut s=self.state.lock().unwrap();if mode=="Pending"&&s.mode!="Pending"{s.visual.begin();}if mode=="Local"{s.visual.ready=false;}s.mode=mode;if !detail.is_empty(){s.detail=detail.into();}}
    pub fn available(&self,ready:bool,detail:&str){let mut s=self.state.lock().unwrap();s.ready=ready;s.detail=detail.into();if !ready{s.enabled=false;if let Some(l)=&s.link{l.cancel.cancel();}}}
    pub fn attach(self:&Arc<Self>,cancel:CancellationToken)->(Guard,mpsc::Sender<Queued>,mpsc::Receiver<Queued>){let (tx,rx)=mpsc::channel(CAP);let mut s=self.state.lock().unwrap();s.epoch=s.epoch.wrapping_add(1);s.enabled=false;s.visual.begin();s.link=Some(Link{tx:tx.clone(),cancel,last_rx:Instant::now(),incoming:VecDeque::new()});(Guard{bridge:self.clone(),epoch:s.epoch},tx,rx)}
    pub fn touch(&self){if let Some(l)=self.state.lock().unwrap().link.as_mut(){l.last_rx=Instant::now();}}
    pub fn receive(&self,p:Packet)->bool{let mut s=self.state.lock().unwrap();let Some(l)=s.link.as_mut() else{return false;};if !p.valid()||l.incoming.len()>=CAP{l.cancel.cancel();return false;}l.incoming.push_back((Instant::now(),p));true}
    pub fn drain(&self,epoch:u64)->Vec<(Instant,Packet)>{let mut s=self.state.lock().unwrap();if s.epoch!=epoch{return vec![];}s.link.as_mut().map(|l|l.incoming.drain(..).collect()).unwrap_or_default()}
    pub fn send(&self,epoch:u64,p:Packet)->bool{let s=self.state.lock().unwrap();if s.epoch!=epoch{return false;}let Some(l)=&s.link else{return false;};if l.cancel.is_cancelled(){return false;}if l.tx.try_send(Queued{at:Instant::now(),msg:Message::Input{packet:p}}).is_err(){l.cancel.cancel();return false;}true}
    pub fn fail(&self){let mut s=self.state.lock().unwrap();s.enabled=false;if let Some(l)=&s.link{l.cancel.cancel();}}
    pub fn stop(&self){self.shutdown.store(true,Ordering::Release);if let Some(t)=self.worker.lock().unwrap().take(){let _=t.join();}}
    #[cfg(windows)] pub fn start(self:&Arc<Self>){let b=self.clone();match std::thread::Builder::new().name("crossdesk-input".into()).spawn(move||crate::input_windows::run(b)){Ok(t)=>*self.worker.lock().unwrap()=Some(t),Err(e)=>self.available(false,&e.to_string())}}
    #[cfg(not(windows))] pub fn start(self:&Arc<Self>){self.available(false,"Windows only");}
}
pub struct Guard{bridge:Arc<Bridge>,epoch:u64}
impl Drop for Guard{fn drop(&mut self){let mut s=self.bridge.state.lock().unwrap();if s.epoch==self.epoch{s.link=None;s.enabled=false;s.visual.ready=false;s.epoch=s.epoch.wrapping_add(1);}}}
#[cfg(test)] mod tests{use super::*;
#[test]fn visual_gate_is_attempt_scoped(){let b=Bridge::new();let (_g,_,_rx)=b.attach(CancellationToken::new());b.available(true,"test");b.enable(true);b.status("Pending","");let a=b.snapshot();assert!(a.visual_required&&!a.visual_ready);b.status("Outbound","");assert!(!b.can_forward());assert!(b.visual_ready(a.epoch,a.generation));assert!(b.snapshot().visual_ready&&b.can_forward());b.status("Local","");b.status("Pending","");b.status("Outbound","");assert!(!b.visual_ready(a.epoch,a.generation));assert!(!b.snapshot().visual_ready);b.enable(false);let z=b.snapshot();assert!(!b.visual_ready(z.epoch,z.generation));}
#[test]fn pure_input_mode_does_not_wait_for_video(){let b=Bridge::new();let (_g,_,_rx)=b.attach(CancellationToken::new());b.available(true,"test");b.enable(true);b.visual_required(false);b.status("Pending","");b.status("Outbound","");assert!(b.can_forward());b.enable(false);assert!(!b.can_forward());}
#[test]fn bounds(){assert!(!Event::Move{dx:i32::MIN,dy:0}.valid());assert!(!Event::Button{button:0,down:true}.valid());assert_eq!(Side::Left.opposite(),Side::Right);}
#[test]fn session_isolation(){let b=Bridge::new();let (g,_,_rx)=b.attach(CancellationToken::new());let e=b.snapshot().epoch;assert!(b.receive(Packet::Grant{id:1}));drop(g);let (_g,_,_rx)=b.attach(CancellationToken::new());assert!(b.drain(e).is_empty());assert!(b.drain(b.snapshot().epoch).is_empty());assert!(!b.snapshot().enabled);assert!(!b.send(e,Packet::Stop{id:1}));}
#[test]fn wire_roundtrip(){let msg=Message::Input{packet:Packet::Event{id:7,input:Event::Key{key:Key{vk:65,scan:30,extended:false},down:true}}};let data=serde_json::to_vec(&msg).unwrap();let decoded:Message=serde_json::from_slice(&data).unwrap();assert!(matches!(decoded,Message::Input{packet:Packet::Event{id:7,input:Event::Key{down:true,..}}}));assert!(!Packet::Grant{id:0}.valid());}
#[test]fn stale_lease(){let b=Bridge::new();let (_g,_,_rx)=b.attach(CancellationToken::new());assert!(b.snapshot().live);b.state.lock().unwrap().link.as_mut().unwrap().last_rx=Instant::now()-LEASE;assert!(!b.snapshot().live);}
#[test]fn overflow_fails_closed(){let b=Bridge::new();let c=CancellationToken::new();let (_g,_,_rx)=b.attach(c.clone());for _ in 0..CAP{assert!(b.send(b.snapshot().epoch,Packet::Stop{id:1}));}assert!(!b.send(b.snapshot().epoch,Packet::Stop{id:1}));assert!(c.is_cancelled());}
}
