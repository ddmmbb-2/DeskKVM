//! Authenticated, explicitly authorized lossless desktop preview. Capture on one
//! blocking thread; independent QUIC uni streams, one frame at a time. A frame
//! is not abandoned midway and followed by an invalid delta. Re-requesting
//! rotates the cancellation token and starts a new full baseline.
use serde::{Deserialize,Serialize};
use std::{sync::{Arc,Mutex},time::{Duration,Instant}};
use tokio_util::sync::CancellationToken;
use crate::video_wire::{Canvas,Packet};
pub const DEFAULT_FPS:u8=60;
pub const FPS_OPTIONS:[u8;4]=[15,30,60,90];
pub fn valid_fps(fps:u8)->bool{FPS_OPTIONS.contains(&fps)}
#[derive(Clone,Copy,Debug,PartialEq,Eq,Serialize,Deserialize)]
pub struct Request {pub id:u64,pub fps:u8}
impl Request{fn valid(self)->bool{self.id!=0&&valid_fps(self.fps)}}
#[derive(Clone,Copy,Debug,Default,PartialEq,Eq,Serialize,Deserialize)]
pub struct Control{pub allow:bool,pub request:Option<Request>}
struct State{live:bool,local:Control,peer:Control,next:u64,tx:CancellationToken,rx:CancellationToken,send:String,recv:String,canvas:Canvas,started:Option<Instant>,last:Option<Instant>,rate_at:Instant,frames:u64,bytes:u64,fps:f64,mbps:f64,resynced:bool}
pub struct Bridge{state:Mutex<State>}
pub struct Snapshot{pub live:bool,pub local:Control,pub peer:Control,pub send:String,pub recv:String,pub fps:f64,pub mbps:f64,pub size:[usize;2],pub cursor:Option<[usize;2]>,pub age:Option<Duration>}
fn rotate(t:&mut CancellationToken){t.cancel();*t=CancellationToken::new();}
impl Bridge{
    pub fn new()->Arc<Self>{Arc::new(Self{state:Mutex::new(State{live:false,local:Control::default(),peer:Control::default(),next:0,tx:CancellationToken::new(),rx:CancellationToken::new(),send:String::new(),recv:String::new(),canvas:Canvas::default(),started:None,last:None,rate_at:Instant::now(),frames:0,bytes:0,fps:0.,mbps:0.,resynced:false})})}
    fn reset_rx(s:&mut State){rotate(&mut s.rx);s.canvas=Canvas::default();s.started=None;s.last=None;s.frames=0;s.bytes=0;s.rate_at=Instant::now();s.fps=0.;s.mbps=0.;}
    fn reset(s:&mut State){rotate(&mut s.tx);Self::reset_rx(s);s.local=Control::default();s.peer=Control::default();s.send.clear();s.recv.clear();s.resynced=false;}
    pub fn attach(self:&Arc<Self>)->Guard{let mut s=self.state.lock().unwrap();Self::reset(&mut s);s.live=true;Guard(self.clone())}
    pub fn control(&self)->Control{self.state.lock().unwrap().local}
    pub fn snapshot(&self)->Snapshot{let s=self.state.lock().unwrap();let age=s.last.map(|t|t.elapsed());let idle=age.is_none_or(|a|a>Duration::from_secs(2));Snapshot{live:s.live,local:s.local,peer:s.peer,send:s.send.clone(),recv:s.recv.clone(),fps:if idle{0.}else{s.fps},mbps:if idle{0.}else{s.mbps},size:s.canvas.size,cursor:s.canvas.cursor,age}}
    pub fn allow(&self,allow:bool){let mut s=self.state.lock().unwrap();let allow=allow&&s.live&&cfg!(windows);if s.local.allow!=allow{rotate(&mut s.tx);s.local.allow=allow;s.send=if allow{"已允許對方觀看，等待請求"}else{"已停止分享"}.into();}}
    fn begin_view(s:&mut State,fps:u8){Self::reset_rx(s);s.next=s.next.wrapping_add(1).max(1);s.local.request=Some(Request{id:s.next,fps});s.started=Some(Instant::now());s.recv="等待初始完整畫面…".into();}
    pub fn view(&self,fps:u8){let mut s=self.state.lock().unwrap();if !s.live||!s.peer.allow||!valid_fps(fps){return;}s.resynced=false;Self::begin_view(&mut s,fps);}
    pub fn stop_view(&self){let mut s=self.state.lock().unwrap();Self::reset_rx(&mut s);s.local.request=None;s.recv="已停止觀看".into();}
    pub fn peer_state(&self,mut state:Control){let mut s=self.state.lock().unwrap();if !s.live{return;}state.request=state.request.filter(|r|r.valid());if s.peer.request!=state.request{rotate(&mut s.tx);s.send=if s.local.allow{"已允許對方觀看，等待請求"}else{"未允許畫面分享"}.into();}if s.peer.allow&&!state.allow&&s.local.request.is_some(){Self::reset_rx(&mut s);s.local.request=None;s.recv="對方已停止畫面分享".into();}s.peer=state;}
    #[cfg(windows)] fn send_job(&self)->Option<(Request,CancellationToken)>{let s=self.state.lock().unwrap();if s.live&&s.local.allow{s.peer.request.map(|r|(r,s.tx.clone()))}else{None}}
    #[cfg(windows)] fn recv_job(&self,id:u64)->Option<(Request,CancellationToken)>{let s=self.state.lock().unwrap();if !s.live||!s.peer.allow{return None;}s.local.request.filter(|r|r.id==id).map(|r|(r,s.rx.clone()))}
    #[cfg(windows)] fn send_status(&self,t:&CancellationToken,msg:String){let mut s=self.state.lock().unwrap();if !t.is_cancelled()&&s.live&&s.local.allow{s.send=msg;}}
    #[cfg(windows)] fn recv_failed(&self,t:&CancellationToken,msg:String){let mut s=self.state.lock().unwrap();if !t.is_cancelled()&&s.live{Self::reset_rx(&mut s);s.local.request=None;s.recv=msg;}}
    #[cfg(windows)] fn expire(&self){let mut s=self.state.lock().unwrap();if s.local.request.is_some()&&s.started.is_some_and(|t|t.elapsed()>Duration::from_secs(15))&&s.canvas.seq==0{Self::reset_rx(&mut s);s.local.request=None;s.recv="初始畫面逾時；請查看對方擷取狀態".into();}}
    #[cfg(windows)] fn receive(&self,t:&CancellationToken,r:Request,p:Packet,n:usize)->anyhow::Result<()>{let mut s=self.state.lock().unwrap();if t.is_cancelled()||s.local.request!=Some(r){return Ok(());}
        if !p.full&&(s.canvas.seq==0||s.canvas.seq.checked_add(1)!=Some(p.seq)||s.canvas.size!=p.size){if !s.resynced{s.resynced=true;Self::begin_view(&mut s,r.fps);s.recv="差分失步，重新要求完整畫面…".into();return Ok(());}anyhow::bail!("Repeated desktop baseline mismatch");}
        s.canvas.apply(p)?;s.last=Some(Instant::now());s.frames+=1;s.bytes+=n as u64;let elapsed=s.rate_at.elapsed().as_secs_f64();if elapsed>=1.{s.fps=s.frames as f64/elapsed;s.mbps=s.bytes as f64*8./1_000_000./elapsed;s.frames=0;s.bytes=0;s.rate_at=Instant::now();}s.recv="正在觀看遠端桌面".into();Ok(())}
    // No UI frame queue: only reconstruct the latest pixel state. Cursor-only
    // packets are drawn separately and don't upload a whole texture.
    pub fn image_after(&self,seq:u64)->Option<(u64,eframe::egui::ColorImage)>{let (seq,size,bgra)={let s=self.state.lock().unwrap();let c=&s.canvas;if c.pixel_seq==0||c.pixel_seq==seq{return None;}(c.pixel_seq,c.size,c.bgra.clone())};let mut rgb=Vec::with_capacity(size[0]*size[1]*3);for p in bgra.chunks_exact(4){rgb.extend_from_slice(&[p[2],p[1],p[0]]);}Some((seq,eframe::egui::ColorImage::from_rgb(size,&rgb)))}
}
pub struct Guard(Arc<Bridge>);impl Drop for Guard{fn drop(&mut self){let mut s=self.0.state.lock().unwrap();Bridge::reset(&mut s);s.live=false;}}
#[cfg(not(windows))] pub async fn run(_:Arc<Bridge>,_:quinn::Connection){std::future::pending::<()>().await;}
#[cfg(windows)] pub async fn run(b:Arc<Bridge>,c:quinn::Connection){let _=tokio::join!(media::outgoing(b.clone(),c.clone()),media::incoming(b,c));std::future::pending::<()>().await;}
#[cfg(windows)] mod media{
    use super::*;use anyhow::{ensure,Context,Result};use crate::{video_windows::Capture,video_wire::MAX_PACKET};use tokio::time::{sleep,timeout};
    const IO:Duration=Duration::from_secs(8);
    async fn send_one(c:&quinn::Connection,id:u64,code:u8,bytes:&[u8],t:&CancellationToken)->Result<bool>{
        let mut s=tokio::select!{biased;_=t.cancelled()=>return Ok(false),_=c.closed()=>return Ok(false),x=timeout(IO,c.open_uni())=>x??};s.set_priority(0)?;let mut header=[0;9];header[..8].copy_from_slice(&id.to_be_bytes());header[8]=code;
        let result=tokio::select!{biased;_=t.cancelled()=>None,_=c.closed()=>None,x=timeout(IO,async{s.write_all(&header).await?;s.write_all(bytes).await?;s.finish()?;ensure!(s.stopped().await?.is_none(),"Receiver stopped screen stream");Ok::<(),anyhow::Error>(())})=>Some(x)};
        match result{None=>{let _=s.reset(2u32.into());Ok(false)},Some(Ok(Ok(())))=>Ok(true),Some(Ok(Err(e)))=>{let _=s.reset(2u32.into());Err(e)},Some(Err(e))=>{let _=s.reset(2u32.into());Err(e).context("Screen stream timeout")}}
    }
    fn capture(b:Arc<Bridge>,c:quinn::Connection,r:Request,t:CancellationToken,handle:tokio::runtime::Handle)->Result<()>{
        let mut cap=Capture::new()?;let mut seq=1u64;let period=Duration::from_secs_f64(1./f64::from(r.fps));
        while !t.is_cancelled()&&c.close_reason().is_none(){let start=Instant::now();let Some(p)=cap.next(seq)? else{continue;};if t.is_cancelled(){break;}let bytes=p.encode()?;let size=p.size;
            let sent=handle.block_on(send_one(&c,r.id,0,&bytes,&t))?;if !sent{break;}seq=seq.checked_add(1).context("Screen sequence exhausted")?;
            b.send_status(&t,format!("分享中：DXGI / LZ4 · {}×{} · 上限 {} FPS",size[0],size[1],r.fps));
            if let Some(left)=period.checked_sub(start.elapsed()){handle.block_on(async{tokio::select!{_=t.cancelled()=>{},_=sleep(left)=>{}}});}
        }Ok(())
    }
    pub async fn outgoing(b:Arc<Bridge>,c:quinn::Connection){let mut last=None;loop{if c.close_reason().is_some(){return;}let Some((r,t))=b.send_job()else{last=None;sleep(Duration::from_millis(30)).await;continue;};if last==Some(r){sleep(Duration::from_millis(30)).await;continue;}last=Some(r);b.send_status(&t,"正在啟動 DXGI 擷取…".into());
        let (bb,cc,tt,h)=(b.clone(),c.clone(),t.clone(),tokio::runtime::Handle::current());let result=tokio::task::spawn_blocking(move||capture(bb,cc,r,tt,h)).await;
        let result=result.map_err(anyhow::Error::from).and_then(|x|x);if let Err(e)=result{b.send_status(&t,format!("畫面傳送停止：{e:#}"));let _=send_one(&c,r.id,1,&[],&t).await;}
    }}
    pub async fn incoming(b:Arc<Bridge>,c:quinn::Connection){loop{b.expire();let mut s=match timeout(Duration::from_millis(200),c.accept_uni()).await{Ok(Ok(s))=>s,Ok(Err(_))=>return,Err(_)=>continue};let mut h=[0;9];if !matches!(timeout(IO,s.read_exact(&mut h)).await,Ok(Ok(()))){let _=s.stop(2u32.into());continue;}let id=u64::from_be_bytes(h[..8].try_into().unwrap());let Some((r,t))=b.recv_job(id)else{let _=s.stop(2u32.into());continue;};if h[8]!=0{let _=s.stop(2u32.into());b.recv_failed(&t,"對方 DXGI 擷取或網路串流停止，請查看對方狀態".into());continue;}
        let received=tokio::select!{biased;_=t.cancelled()=>{let _=s.stop(2u32.into());continue;},_=c.closed()=>return,x=timeout(IO,s.read_to_end(MAX_PACKET))=>x};
        let result=async{let bytes=received.context("Screen receive timeout")??;let n=bytes.len()+9;let p=tokio::task::spawn_blocking(move||Packet::decode(&bytes)).await??;b.receive(&t,r,p,n)?;Ok::<(),anyhow::Error>(())}.await;
        if let Err(e)=result{let _=s.stop(2u32.into());b.recv_failed(&t,format!("畫面接收停止：{e:#}"));}
    }}
}
#[cfg(test)] mod tests{use super::*;
#[test] fn request_bounds(){assert_eq!(DEFAULT_FPS,60);for fps in FPS_OPTIONS{assert!(Request{id:1,fps}.valid());}assert!(!Request{id:0,fps:60}.valid());assert!(!Request{id:1,fps:10}.valid());assert!(!Request{id:1,fps:0}.valid());assert!(!Request{id:1,fps:120}.valid());}
#[test] fn session_reset_and_consent(){let b=Bridge::new();let g=b.attach();b.peer_state(Control{allow:true,request:Some(Request{id:1,fps:30})});assert!(!b.control().allow);b.view(DEFAULT_FPS);assert_eq!(b.control().request.unwrap().fps,DEFAULT_FPS);let t=b.state.lock().unwrap().rx.clone();b.peer_state(Control::default());assert!(t.is_cancelled());assert!(b.control().request.is_none());drop(g);assert_eq!(b.control(),Control::default());assert!(!b.snapshot().live);}
#[test] fn invalid_remote_request(){let b=Bridge::new();let _g=b.attach();b.peer_state(Control{allow:true,request:Some(Request{id:0,fps:30})});assert!(b.snapshot().peer.request.is_none());}
}
