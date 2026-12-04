//! Authenticated clipboard service. Consent travels in the small control stream;
//! data travels on separate, low-priority bidirectional QUIC streams. One transfer
//! per direction. UI may cancel by disabling consent; no input hook changes.
use std::{path::PathBuf,sync::{Arc,Mutex}};
use tokio_util::sync::CancellationToken;

struct State {live:bool,local:bool,remote:bool,token:CancellationToken,send:String,recv:String}
pub struct Bridge {state:Mutex<State>, #[cfg(windows)] native:Mutex<crate::clipboard_windows::Native>, pub cache:PathBuf}
pub struct Snapshot {pub live:bool,pub local:bool,pub remote:bool,pub send:String,pub recv:String}
impl Bridge {
    pub fn new(cache:PathBuf)->Arc<Self>{Arc::new(Self{state:Mutex::new(State{live:false,local:false,remote:false,token:CancellationToken::new(),send:String::new(),recv:String::new()}),#[cfg(windows)]native:Mutex::new(Default::default()),cache})}
    fn rotate(s:&mut State){s.token.cancel();s.token=CancellationToken::new();s.send.clear();s.recv.clear();}
    pub fn attach(self:&Arc<Self>)->Guard{let mut s=self.state.lock().unwrap();Self::rotate(&mut s);s.live=true;s.local=false;s.remote=false;Guard(self.clone())}
    pub fn enable(&self,enabled:bool){let mut s=self.state.lock().unwrap();let next=enabled&&s.live&&cfg!(windows);if next!=s.local{s.local=next;Self::rotate(&mut s);}}
    pub fn peer_enabled(&self,enabled:bool){let mut s=self.state.lock().unwrap();let next=enabled&&s.live;if next!=s.remote{s.remote=next;Self::rotate(&mut s);}}
    pub fn snapshot(&self)->Snapshot{let s=self.state.lock().unwrap();Snapshot{live:s.live,local:s.local,remote:s.remote,send:s.send.clone(),recv:s.recv.clone()}}
    fn ticket(&self)->Option<CancellationToken>{let s=self.state.lock().unwrap();(s.live&&s.local&&s.remote).then(||s.token.clone())}
    fn status(&self,t:&CancellationToken,outgoing:bool,msg:impl Into<String>){let mut s=self.state.lock().unwrap();if !t.is_cancelled()&&s.live&&s.local&&s.remote {if outgoing{s.send=msg.into();}else{s.recv=msg.into();}}}
}
pub struct Guard(Arc<Bridge>);
impl Drop for Guard{fn drop(&mut self){let mut s=self.0.state.lock().unwrap();Self::clear(&mut s);}}
impl Guard{fn clear(s:&mut State){Bridge::rotate(s);s.live=false;s.local=false;s.remote=false;}}

#[cfg(not(windows))]
pub async fn run(_:Arc<Bridge>,_:quinn::Connection){std::future::pending::<()>().await;}
#[cfg(windows)]
pub async fn run(b:Arc<Bridge>,c:quinn::Connection){
    // If a clipboard loop exits due to a closed connection, the control reader
    // owns session teardown. Do not turn an isolated clipboard error into input loss.
    let _=tokio::join!(windows::outgoing(b.clone(),c.clone()),windows::incoming(b,c));
    std::future::pending::<()>().await;
}

#[cfg(windows)]
mod windows {
    use super::*;
    use crate::{clipboard_windows::{self as native,Content},clipboard_wire::{self as wire,Entry,Offer}};
    use anyhow::{ensure,Context,Result};
    use sha2::{Digest,Sha256};
    use std::{fs,io::ErrorKind,path::{Path,PathBuf},time::{Duration,Instant,SystemTime}};
    use tokio::io::{AsyncReadExt,AsyncWriteExt};
    const TIMEOUT:Duration=Duration::from_secs(10);
    const RATE:u64=8*1024*1024; // per direction; control stream has higher priority
    const READY:u8=1;
    const COMPLETE:u8=2;
    const FAILED:u8=3;
    async fn send(s:&mut quinn::SendStream,b:&[u8])->Result<()>{tokio::time::timeout(TIMEOUT,s.write_all(b)).await.context("Clipboard send timeout")??;Ok(())}
    async fn read(r:&mut quinn::RecvStream,b:&mut [u8])->Result<()>{tokio::time::timeout(TIMEOUT,r.read_exact(b)).await.context("Clipboard read timeout")??;Ok(())}
    async fn ack(r:&mut quinn::RecvStream,expected:u8)->Result<()>{let mut b=[0];read(r,&mut b).await?;ensure!(b[0]==expected,"Peer declined, cancelled, or could not install clipboard");Ok(())}
    async fn finish_read(r:&mut quinn::RecvStream)->Result<()> {let mut extra=[0];let n=tokio::time::timeout(TIMEOUT,r.read(&mut extra)).await.context("Clipboard end timeout")??;ensure!(n.is_none(),"Unexpected trailing clipboard data");Ok(())}
    async fn pace(start:Instant,n:usize){let d=Duration::from_secs_f64(n as f64/RATE as f64);if let Some(left)=d.checked_sub(start.elapsed()){tokio::time::sleep(left).await;}}
    fn progress(b:&Bridge,t:&CancellationToken,outgoing:bool,n:u64,total:u64){b.status(t,outgoing,format!("{} {:.1} / {:.1} MiB ({}%)",if outgoing{"傳送"}else{"接收"},n as f64/1048576.,total as f64/1048576.,if total==0{100}else{n.saturating_mul(100)/total}));}
    struct Source {path:PathBuf,modified:Option<SystemTime>}
    struct Prepared {offer:Offer,bytes:Option<Vec<u8>>,sources:Vec<Source>}
    fn add_file(path:PathBuf,parts:Vec<String>,entries:&mut Vec<Entry>,sources:&mut Vec<Source>,total:&mut u64,t:&CancellationToken)->Result<()> {
        ensure!(!t.is_cancelled(),"Sharing stopped");ensure!(entries.len()<wire::MAX_ITEMS && parts.len()<=32,"Too many files or directory levels");
        ensure!(parts.iter().all(|p|wire::valid_component(p)),"Unsupported file name");
        let m=wire::check_source(&path)?;let size=if m.is_dir(){0}else{m.len()};*total=total.checked_add(size).context("File size overflow")?;ensure!(*total<=wire::MAX_FILES,"Transfer exceeds 8 GiB");
        entries.push(Entry{path:parts.clone(),dir:m.is_dir(),size});sources.push(Source{path:path.clone(),modified:m.modified().ok()});
        if m.is_dir(){for child in fs::read_dir(&path)?{let child=child?;let name=child.file_name().into_string().map_err(|_|anyhow::anyhow!("Unsupported file name encoding"))?;let mut p=parts.clone();p.push(name);add_file(child.path(),p,entries,sources,total,t)?;}}
        Ok(())
    }
    fn prepare(data:Content,t:&CancellationToken)->Result<Prepared>{
        match data {
            Content::Text(b)=>{wire::validate_text(&b)?;Ok(Prepared{offer:Offer::Text{size:b.len() as u64},bytes:Some(b),sources:vec![]})},
            Content::Image(b)=>{ensure!(wire::dib_length(&b)?==b.len(),"Invalid image");Ok(Prepared{offer:Offer::Image{size:b.len() as u64},bytes:Some(b),sources:vec![]})},
            Content::Files(paths)=>{let mut entries=Vec::new();let mut sources=Vec::new();let mut total=0;for path in paths{let name=path.file_name().and_then(|s|s.to_str()).context("Drive roots and unsupported file names cannot be copied")?.to_owned();add_file(path,vec![name],&mut entries,&mut sources,&mut total,t)?;}let offer=Offer::Files{entries};offer.encode()?;Ok(Prepared{offer,bytes:None,sources})}
        }
    }
    fn verify_source(src:&Source,size:u64)->Result<()> {let m=wire::check_source(&src.path)?;ensure!(m.is_file()&&m.len()==size&&m.modified().ok()==src.modified,"Source file changed during copy");Ok(())}
    async fn open_source(src:&Source,size:u64)->Result<tokio::fs::File>{
        let src=Source{path:src.path.clone(),modified:src.modified};
        let f=tokio::task::spawn_blocking(move||{
            use std::os::windows::fs::OpenOptionsExt;
            // OPEN_REPARSE_POINT prevents a substituted leaf symlink from being followed.
            verify_source(&src,size)?;let f=fs::OpenOptions::new().read(true).custom_flags(0x00200000).open(&src.path)?;let m=f.metadata()?;ensure!(m.is_file()&&!wire::is_reparse(&m)&&m.len()==size&&m.modified().ok()==src.modified,"Source file changed");Ok::<_,anyhow::Error>(f)
        }).await??;Ok(tokio::fs::File::from_std(f))
    }
    async fn verify_source_after(src:&Source,size:u64)->Result<()> {let src=Source{path:src.path.clone(),modified:src.modified};tokio::task::spawn_blocking(move||verify_source(&src,size)).await?}
    async fn transmit(b:&Bridge,t:&CancellationToken,c:&quinn::Connection,p:Prepared)->Result<()> {
        let total=p.offer.validate()?;let meta=p.offer.encode()?;
        let (mut s,mut r)=tokio::time::timeout(TIMEOUT,c.open_bi()).await.context("Clipboard stream timeout")??;s.set_priority(-10)?;
        let result=tokio::select!{biased;_=t.cancelled()=>Err(anyhow::anyhow!("Sharing stopped")),result=async{
            send(&mut s,&(meta.len() as u32).to_be_bytes()).await?;send(&mut s,&meta).await?;ack(&mut r,READY).await?;
            let mut done=0u64;
            if let Some(bytes)=p.bytes {let mut hash=Sha256::new();for chunk in bytes.chunks(wire::CHUNK){let start=Instant::now();send(&mut s,chunk).await?;hash.update(chunk);done+=chunk.len() as u64;progress(b,t,true,done,total);pace(start,chunk.len()).await;}send(&mut s,&hash.finalize()).await?;}
            else if let Offer::Files{entries}=p.offer {let mut buf=vec![0;wire::CHUNK];for (e,src) in entries.iter().zip(&p.sources){if e.dir{continue;}let mut f=open_source(src,e.size).await?;let mut left=e.size;let mut hash=Sha256::new();while left>0{let start=Instant::now();let n=left.min(buf.len() as u64) as usize;tokio::time::timeout(TIMEOUT,f.read_exact(&mut buf[..n])).await.context("File read timeout")??;send(&mut s,&buf[..n]).await?;hash.update(&buf[..n]);left-=n as u64;done+=n as u64;progress(b,t,true,done,total);pace(start,n).await;}verify_source_after(src,e.size).await?;send(&mut s,&hash.finalize()).await?;}}
            s.finish()?;ack(&mut r,COMPLETE).await?;Ok::<(),anyhow::Error>(())
        }=>result};
        if result.is_err(){let _=s.reset(3u32.into());let _=r.stop(3u32.into());}result
    }
    // Cache is intentionally retained after successful publication: Explorer may
    // paste long after the transfer or after CrossDesk exits. Never auto-delete a
    // path possibly referenced by the clipboard. A quota bounds disk growth.
    fn cache_usage(root:&Path,depth:usize,count:&mut usize,t:&CancellationToken)->Result<u64>{
        ensure!(!t.is_cancelled()&&depth<=34,"Invalid cache hierarchy");let mut total=0u64;
        for entry in fs::read_dir(root)?{let entry=entry?;let m=wire::plain_meta(&entry.path())?;*count+=1;ensure!(*count<=wire::MAX_BATCHES*(wire::MAX_ITEMS+1),"Cache entry quota reached");let n=if m.is_dir(){cache_usage(&entry.path(),depth+1,count,t)?}else{m.len()};total=total.checked_add(n).context("Cache size overflow")?;ensure!(total<=wire::MAX_CACHE,"Cache quota reached; clean cache while CrossDesk is closed");}Ok(total)
    }
    struct Stage(Option<tempfile::TempDir>);
    impl Stage {fn path(&self)->&Path{self.0.as_ref().unwrap().path()}#[allow(deprecated)]fn keep(mut self){let _=self.0.take().unwrap().into_path();}}
    impl Drop for Stage {fn drop(&mut self){if let Some(d)=self.0.take(){// Remove partial batches off the network/input runtime.
        if let Ok(handle)=tokio::runtime::Handle::try_current(){handle.spawn_blocking(move||drop(d));}else{drop(d);}
    }}}
    fn create_stage(root:&Path,total:u64,t:&CancellationToken)->Result<Stage>{
        let parent=root.parent().context("No clipboard cache parent")?;ensure!(wire::check_source(parent)?.is_dir(),"Unsafe cache parent");
        match fs::create_dir(root){Ok(())=>{},Err(e) if e.kind()==ErrorKind::AlreadyExists=>{},Err(e)=>return Err(e.into())};ensure!(wire::plain_meta(root)?.is_dir(),"Unsafe clipboard cache");
        let count=fs::read_dir(root)?.take(wire::MAX_BATCHES).count();ensure!(count<wire::MAX_BATCHES,"Cache batch limit; clean cache while CrossDesk is closed");
        let mut count=0;let used=cache_usage(root,0,&mut count,t)?;ensure!(used.checked_add(total).is_some_and(|n|n<=wire::MAX_CACHE),"Cache exceeds 16 GiB; clean cache while CrossDesk is closed");
        ensure!(!t.is_cancelled(),"Sharing stopped");Ok(Stage(Some(tempfile::Builder::new().prefix("copy-").tempdir_in(root)?)))
    }
    async fn verify_hash(r:&mut quinn::RecvStream,hash:Sha256)->Result<()> {let mut received=[0u8;32];read(r,&mut received).await?;ensure!(hash.finalize().as_slice()==received.as_slice(),"Clipboard checksum mismatch");Ok(())}
    async fn receive(b:Arc<Bridge>,t:CancellationToken,mut s:quinn::SendStream,mut r:quinn::RecvStream)->Result<()> {
        s.set_priority(-10)?;
        let result=tokio::select!{biased;_=t.cancelled()=>Err(anyhow::anyhow!("Sharing stopped")),result=async{
            // Capture the destination sequence BEFORE accepting data. A local copy
            // during the transfer wins; never silently overwrite a newer clipboard.
            let expected=native::sequence()?;
            let mut h=[0;4];read(&mut r,&mut h).await?;let n=u32::from_be_bytes(h) as usize;ensure!(n>0&&n<=wire::MAX_META,"Invalid clipboard manifest length");let mut meta=vec![0;n];read(&mut r,&mut meta).await?;let offer:Offer=serde_json::from_slice(&meta).context("Invalid clipboard manifest")?;let total=offer.validate()?;
            let mut stage=if matches!(&offer,Offer::Files{..}){let root=b.cache.clone();let token=t.clone();Some(tokio::task::spawn_blocking(move||create_stage(&root,total,&token)).await??)}else{None};
            ensure!(!t.is_cancelled(),"Sharing stopped");send(&mut s,&[READY]).await?;progress(&b,&t,false,0,total);
            let is_text=matches!(&offer,Offer::Text{..});
            let content=match offer {
                Offer::Text{size}|Offer::Image{size}=>{
                    let mut bytes=vec![0;size as usize];let mut hash=Sha256::new();let mut done=0u64;
                    for chunk in bytes.chunks_mut(wire::CHUNK){let start=Instant::now();read(&mut r,chunk).await?;hash.update(&*chunk);done+=chunk.len() as u64;progress(&b,&t,false,done,total);pace(start,chunk.len()).await;}
                    verify_hash(&mut r,hash).await?;
                    if is_text{wire::validate_text(&bytes)?;Content::Text(bytes)}else{ensure!(wire::dib_length(&bytes)?==bytes.len(),"Invalid image data");Content::Image(bytes)}
                },
                Offer::Files{entries}=>{
                    let root=stage.as_ref().unwrap().path();let mut roots=Vec::new();let mut buf=vec![0u8;wire::CHUNK];let mut done=0u64;
                    for e in entries{ensure!(!t.is_cancelled(),"Sharing stopped");let path=wire::relative_path(root,&e.path);if e.path.len()==1{roots.push(path.clone());}
                        if e.dir{tokio::fs::create_dir(&path).await?;continue;}
                        let mut f=tokio::fs::OpenOptions::new().write(true).create_new(true).open(&path).await?;let mut left=e.size;let mut hash=Sha256::new();
                        while left>0{let start=Instant::now();let n=left.min(buf.len() as u64) as usize;read(&mut r,&mut buf[..n]).await?;hash.update(&buf[..n]);tokio::time::timeout(TIMEOUT,f.write_all(&buf[..n])).await.context("File write timeout")??;left-=n as u64;done+=n as u64;progress(&b,&t,false,done,total);pace(start,n).await;}
                        verify_hash(&mut r,hash).await?;f.flush().await?;drop(f);
                    }Content::Files(roots)
                },
            };
            finish_read(&mut r).await?;
            // Commit clipboard + keep staged files together even if the async
            // session is cancelled while this blocking operation is in flight.
            let bridge=b.clone();let token=t.clone();let owned_stage=stage.take();
            tokio::task::spawn_blocking(move||{let mut n=bridge.native.lock().unwrap();ensure!(!token.is_cancelled(),"Sharing stopped");n.publish(content,expected,&token)?;if let Some(stage)=owned_stage{stage.keep();}Ok::<(),anyhow::Error>(())}).await??;
            b.status(&t,false,"接收完成，可 Ctrl+V 貼上");send(&mut s,&[COMPLETE]).await?;s.finish()?;Ok::<(),anyhow::Error>(())
        }=>result};
        if result.is_err(){let _=r.stop(3u32.into());if t.is_cancelled(){let _=s.reset(3u32.into());}else{let _=tokio::time::timeout(Duration::from_secs(1),s.write_all(&[FAILED])).await;let _=s.finish();}}result
    }
    #[cfg(test)] mod tests {
        use super::*;
        #[test] fn directory_and_file_manifest() -> Result<()> {
            let d=tempfile::tempdir()?; let root=d.path().join("folder"); fs::create_dir(&root)?; fs::create_dir(root.join("empty"))?;fs::write(root.join("中文.txt"),b"abc")?;
            let p=prepare(Content::Files(vec![root]),&CancellationToken::new())?;
            assert_eq!(p.offer.validate()?,3);assert_eq!(p.sources.len(),3);
            Ok(())
        }
        #[test] fn partial_stage_cleanup_and_completed_stage() -> Result<()> {
            let d=tempfile::tempdir()?;let root=d.path().join("cache");let t=CancellationToken::new();
            let stage=create_stage(&root,3,&t)?;let path=stage.path().to_owned();fs::write(path.join("part"),b"abc")?;drop(stage);assert!(!path.exists());
            let stage=create_stage(&root,3,&t)?;let path=stage.path().to_owned();fs::write(path.join("done"),b"abc")?;stage.keep();assert_eq!(fs::read(path.join("done"))?,b"abc");
            assert!(create_stage(&root,wire::MAX_CACHE,&t).is_err());Ok(())
        }
    }
    pub async fn outgoing(b:Arc<Bridge>,c:quinn::Connection){
        let mut ticks=tokio::time::interval(Duration::from_millis(80));ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop{ticks.tick().await;let Some(t)=b.ticket()else{continue;};
            let bridge=b.clone();let token=t.clone();let base=tokio::task::spawn_blocking(move||{ensure!(!token.is_cancelled(),"Sharing stopped");bridge.native.lock().unwrap().baseline()}).await;
            if !matches!(base,Ok(Ok(()))){b.status(&t,true,"無法取得本機剪貼簿");continue;}
            b.status(&t,true,"雙端已啟用，請重新 Ctrl+C 複製欲同步的內容");
            while !t.is_cancelled(){tokio::select!{_=t.cancelled()=>break,_=ticks.tick()=>{}}
                let bridge=b.clone();let token=t.clone();let local=tokio::task::spawn_blocking(move||{let data=bridge.native.lock().unwrap().poll(&token)?;data.map(|d|prepare(d,&token)).transpose()}).await;
                match local {
                    Ok(Ok(Some(p)))=>{b.status(&t,true,"準備傳送剪貼簿…");let result=transmit(&b,&t,&c,p).await;match result{Ok(())=>b.status(&t,true,"對方已接收完成，可貼上"),Err(_)=>b.status(&t,true,"傳送失敗、取消或對方剪貼簿已變更，請重新複製")}},
                    Ok(Ok(None))=>{},Ok(Err(_))=>b.status(&t,true,"不支援的剪貼簿格式、檔案或容量，請重新複製"),Err(_)=>b.status(&t,true,"剪貼簿讀取工作失敗"),
                }
            }
        }
    }
    pub async fn incoming(b:Arc<Bridge>,c:quinn::Connection){
        loop{let Ok((mut s,mut r))=c.accept_bi().await else{break;};let Some(t)=b.ticket()else{let _=r.stop(3u32.into());let _=s.reset(3u32.into());continue;};
            let result=receive(b.clone(),t.clone(),s,r).await;if result.is_err(){b.status(&t,false,"接收失敗、取消、快取不足或本機剪貼簿已變更；未完成資料不會貼上");}
        }
    }
}
#[cfg(test)]mod tests{use super::*;#[test]fn consent_lifecycle(){let b=Bridge::new(PathBuf::new());assert!(b.ticket().is_none());let g=b.attach();b.peer_enabled(true);assert!(b.ticket().is_none());#[cfg(windows)]{b.enable(true);let t=b.ticket().unwrap();b.peer_enabled(false);assert!(t.is_cancelled());assert!(b.ticket().is_none());}drop(g);assert!(!b.snapshot().live&&!b.snapshot().local&&!b.snapshot().remote);}}
