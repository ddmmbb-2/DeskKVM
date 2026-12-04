//! AI maintenance: background lifecycle, preferences and auto-connect policy.
//! Same mutex serializes UI edits with background sync; never wait on network I/O.
//! The UI may be invisible; session grants and retry must not depend on a repaint.
use crate::{core::Core,network::Command,preferences::Preferences};
use std::{path::PathBuf,sync::{Arc,Mutex,atomic::{AtomicBool,Ordering}},time::{Duration,Instant}};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

pub struct Runtime {
    pub prefs:Preferences, saved:Preferences, path:PathBuf,
    pub error:Option<String>, applied_epoch:Option<u64>,
    pub paused:bool, next_retry:Instant, attempted:bool, ticket:CancellationToken,
}
impl Runtime {
    pub fn new(path:PathBuf)->Self {
        let (prefs,error)=match Preferences::load(&path) {
            Ok(p)=>{let error=if !path.join("settings.json").exists(){p.save(&path).err().map(|e|format!("設定儲存失敗：{e:#}"))}else{None};(p,error)},
            Err(e)=>(Preferences::safe(),Some(format!("設定讀取失敗，授權已停用：{e:#}"))),
        };
        Self {saved:prefs.clone(),prefs,path,error,applied_epoch:None,paused:false,next_retry:Instant::now(),attempted:false,ticket:CancellationToken::new()}
    }
    pub fn failed()->Self {let prefs=Preferences::safe();Self{saved:prefs.clone(),prefs,path:PathBuf::new(),error:None,applied_epoch:None,paused:true,next_retry:Instant::now(),attempted:false,ticket:CancellationToken::new()}}
    pub fn sync_session(&mut self,c:&Core) {
        let i=c.input.snapshot();let clip=c.clipboard.snapshot();let v=c.video.snapshot();
        let authenticated=c.state.lock().unwrap().session.as_ref().is_some_and(|s|s.stage=="Connected"&&!s.cancel.is_cancelled());
        if !authenticated||!i.live||!clip.live||!v.live{return;}
        if self.applied_epoch!=Some(i.epoch){
            if !i.ready{return;}
            c.input.side(self.prefs.side);c.input.visual_required(self.prefs.fullscreen);
            c.video.allow(self.prefs.video);c.clipboard.enable(self.prefs.clipboard);c.input.enable(self.prefs.input);
            self.applied_epoch=Some(i.epoch);
        }else{
            self.prefs.input=i.enabled;self.prefs.clipboard=clip.local;self.prefs.video=v.local.allow;
        }
    }
    pub fn save(&mut self) {
        if self.prefs!=self.saved {
            match self.prefs.save(&self.path) {Ok(())=>self.error=None,Err(e)=>self.error=Some(format!("設定儲存失敗：{e:#}"))}
            self.saved=self.prefs.clone(); // report failure; don't hammer the disk on every tick
        }
    }
    pub fn pause(&mut self){self.ticket.cancel();self.paused=true;self.attempted=false;}
    pub fn resume(&mut self){self.ticket.cancel();self.ticket=CancellationToken::new();self.paused=false;self.attempted=false;self.next_retry=Instant::now();}
    pub fn retry(&mut self,c:&Core,tx:&UnboundedSender<Command>){
        if self.paused||!self.prefs.auto_connect{return;}
        let Some(target)=self.prefs.auto_target.clone() else{return;};
        let (known,local)={let s=c.store.lock().unwrap();(s.trusted.contains_key(&target),s.identity.id.clone())};
        if !known {return;}
        // Unequal retry periods break simultaneous outgoing attempts on two PCs.
        let delay=retry_delay(&local,&target);
        let (ready,busy,discovered,status)={let s=c.state.lock().unwrap();(s.ready,s.session.is_some(),s.peers.contains_key(&target),s.status.clone())};
        if busy{self.next_retry=Instant::now()+delay;return;}
        if self.attempted&&auth_refused(&status){self.pause();return;}
        if ready&&discovered&&Instant::now()>=self.next_retry{
            self.next_retry=Instant::now()+delay;
            if tx.send(Command::ConnectTrusted(target,self.ticket.clone())).is_ok(){self.attempted=true;}
        }
    }
}
fn retry_delay(local:&str,target:&str)->Duration {Duration::from_secs(if local<target {3}else{7})}
fn auth_refused(s:&str)->bool {let s=s.to_ascii_lowercase();s.contains("rejected auth")||s.contains("authentication rejected")||s.contains("mismatched trust")}

pub struct Worker {stop:Arc<AtomicBool>,thread:Option<std::thread::JoinHandle<()>>}
impl Worker {
    pub fn start(rt:Arc<Mutex<Runtime>>,core:Arc<Core>,tx:UnboundedSender<Command>,
        #[cfg(windows)] window:Option<Arc<crate::desktop::WindowControl>>,
    )->std::io::Result<Self>{
        let stop=Arc::new(AtomicBool::new(false));let done=stop.clone();
        let thread=std::thread::Builder::new().name("crossdesk-resident".into()).spawn(move||{
            while !done.load(Ordering::Acquire){
                {
                    let mut r=rt.lock().unwrap();
                    #[cfg(windows)] if let Some(w)=&window {w.poll(&mut r,&core);}
                    r.sync_session(&core);r.save();r.retry(&core,&tx);
                }
                std::thread::park_timeout(Duration::from_millis(50));
            }
        })?;
        Ok(Self{stop,thread:Some(thread)})
    }
}
impl Drop for Worker {fn drop(&mut self){self.stop.store(true,Ordering::Release);if let Some(t)=self.thread.take(){t.thread().unpark();let _=t.join();}}}

#[cfg(test)] mod tests{use super::*;
    #[test] fn simultaneous_retry_has_distinct_periods(){assert_ne!(retry_delay("a","b"),retry_delay("b","a"));}
    #[test] fn auth_refusal_stops_retry(){assert!(auth_refused("Peer rejected authentication; remove trust"));assert!(!auth_refused("Connection timed out"));}
    #[test] fn queued_auto_connect_is_cancelled_on_pause(){let d=tempfile::tempdir().unwrap();let core=Core::new(crate::store::Store::open(d.path().into()).unwrap());let (tx,mut rx)=tokio::sync::mpsc::unbounded_channel();let mut r=Runtime::new(d.path().into());let id="a".repeat(64);core.save_trust(crate::store::Trusted{id:id.clone(),name:"peer".into(),secret:"b".repeat(64)}).unwrap();{let mut s=core.state.lock().unwrap();s.ready=true;s.peers.insert(id.clone(),crate::protocol::Peer{id:id.clone(),name:"peer".into(),addr:"192.168.1.2:55667".parse().unwrap(),cert:vec![],seen:Instant::now()});}r.prefs.auto_connect=true;r.prefs.auto_target=Some(id.clone());r.retry(&core,&tx);let Command::ConnectTrusted(target,ticket)=rx.try_recv().unwrap()else{panic!("Expected auto-connect command")};assert_eq!(target,id);r.pause();assert!(ticket.is_cancelled());}
    #[test] fn auto_connect_requires_explicit_trusted_target(){let d=tempfile::tempdir().unwrap();let core=Core::new(crate::store::Store::open(d.path().into()).unwrap());let (tx,mut rx)=tokio::sync::mpsc::unbounded_channel();let mut r=Runtime::new(d.path().into());core.state.lock().unwrap().ready=true;
        r.prefs.auto_connect=true;r.prefs.auto_target=Some("a".repeat(64));r.retry(&core,&tx);assert!(rx.try_recv().is_err());r.pause();r.retry(&core,&tx);assert!(rx.try_recv().is_err());}
}
