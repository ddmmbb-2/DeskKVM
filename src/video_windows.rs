//! Windows DXGI Desktop Duplication only. The device, acquired frame and staging
//! map are owned by a single blocking worker, never the UI or input thread.
//! Move destinations are read from the CURRENT DXGI texture, so no overlapping
//! move-copy ordering ambiguity is propagated to the receiver.
use anyhow::{bail, ensure, Context, Result};
use windows::{core::Interface, Win32::{Foundation::{HMODULE,RECT}, Graphics::{Direct3D::*,Direct3D11::*,Dxgi::{*,Common::*}}}};
use crate::video_wire::{self,Packet,Patch,Rect};
use std::{mem::size_of,slice};

pub struct Capture {dup:IDXGIOutputDuplication,device:ID3D11Device,ctx:ID3D11DeviceContext,staging:Option<ID3D11Texture2D>,size:[usize;2],cursor:Option<[usize;2]>}
struct Acquired<'a>(&'a IDXGIOutputDuplication);
impl Drop for Acquired<'_>{fn drop(&mut self){unsafe{let _=self.0.ReleaseFrame();}}}
struct Mapped<'a>{ctx:&'a ID3D11DeviceContext,texture:&'a ID3D11Texture2D}
impl Drop for Mapped<'_>{fn drop(&mut self){unsafe{self.ctx.Unmap(self.texture,0);}}}
fn rect(r:RECT,size:[usize;2])->Result<Rect>{
    ensure!(r.left>=0&&r.top>=0&&r.right>r.left&&r.bottom>r.top,"Invalid DXGI bounds");
    let r=Rect{x:r.left as usize,y:r.top as usize,w:(r.right-r.left) as usize,h:(r.bottom-r.top) as usize};ensure!(r.valid(size),"DXGI rectangle outside display");Ok(r)
}
impl Capture {
    pub fn new()->Result<Self>{unsafe{
        // Select the primary desktop output on its actual adapter (including iGPU
        // on hybrid laptops). Do not assume default GPU owns the primary monitor.
        let factory:IDXGIFactory1=CreateDXGIFactory1()?;
        let mut selected=None;
        for ai in 0..32 {let adapter=match factory.EnumAdapters1(ai){Ok(a)=>a,Err(e) if e.code()==DXGI_ERROR_NOT_FOUND=>break,Err(e)=>return Err(e.into())};
            for oi in 0..32 {let output=match adapter.EnumOutputs(oi){Ok(o)=>o,Err(e) if e.code()==DXGI_ERROR_NOT_FOUND=>break,Err(e)=>return Err(e.into())};
                let d=output.GetDesc()?;if d.AttachedToDesktop.as_bool()&&d.DesktopCoordinates.left==0&&d.DesktopCoordinates.top==0{selected=Some((adapter.clone(),output));break;}}
            if selected.is_some(){break;}}
        let (adapter,output)=selected.context("No primary DXGI desktop output")?;
        let desc=output.GetDesc()?;ensure!(desc.Rotation==DXGI_MODE_ROTATION_IDENTITY,"Rotated desktop not supported in this version");
        let adapter:IDXGIAdapter=adapter.cast()?;let mut device=None;let mut ctx=None;
        D3D11CreateDevice(&adapter,D3D_DRIVER_TYPE_UNKNOWN,HMODULE::default(),D3D11_CREATE_DEVICE_FLAG(0),None,D3D11_SDK_VERSION,Some(&mut device),None,Some(&mut ctx)).context("D3D11CreateDevice")?;
        let device=device.context("Missing D3D11 device")?;let ctx=ctx.context("Missing D3D11 context")?;
        let output:IDXGIOutput1=output.cast()?;let dup=output.DuplicateOutput(&device).context("DXGI DuplicateOutput (requires unlocked local desktop)")?;
        Ok(Self{dup,device,ctx,staging:None,size:[0,0],cursor:None})
    }}
    pub fn next(&mut self,seq:u64)->Result<Option<Packet>>{unsafe{
        let mut info=DXGI_OUTDUPL_FRAME_INFO::default();let mut resource=None;
        match self.dup.AcquireNextFrame(50,&mut info,&mut resource){Ok(())=>{},Err(e) if e.code()==DXGI_ERROR_WAIT_TIMEOUT=>return Ok(None),Err(e)=>return Err(e).context("DXGI AcquireNextFrame")};
        let _frame=Acquired(&self.dup);
        let texture:ID3D11Texture2D=resource.context("DXGI returned no texture")?.cast()?;
        let mut desc=D3D11_TEXTURE2D_DESC::default();texture.GetDesc(&mut desc);
        let size=[desc.Width as usize,desc.Height as usize];ensure!(video_wire::valid_size(size),"Unsupported desktop size: {}x{}",size[0],size[1]);
        ensure!(desc.Format==DXGI_FORMAT_B8G8R8A8_UNORM&&desc.ArraySize==1&&desc.MipLevels==1&&desc.SampleDesc.Count==1,"Unsupported DXGI pixel format");
        let full=self.staging.is_none()||self.size!=size||seq==1;
        if full {let mut staging=None;desc.Usage=D3D11_USAGE_STAGING;desc.BindFlags=0;desc.CPUAccessFlags=D3D11_CPU_ACCESS_READ.0 as u32;desc.MiscFlags=0;self.device.CreateTexture2D(&desc,None,Some(&mut staging))?;self.staging=Some(staging.context("Missing staging texture")?);self.size=size;self.cursor=None;}
        let cursor_before=self.cursor;
        if full||info.LastMouseUpdateTime!=0 {let p=info.PointerPosition.Position;self.cursor=if info.PointerPosition.Visible.as_bool()&&p.x>=0&&p.y>=0&&(p.x as usize)<size[0]&&(p.y as usize)<size[1]{Some([p.x as usize,p.y as usize])}else{None};}
        let regions=if full {vec![Rect::all(size)]}else if info.TotalMetadataBufferSize==0 {
            // Pointer-only updates usually have no desktop pixels. If Windows
            // reports a new desktop present without metadata, refresh safely.
            if info.LastPresentTime!=0{vec![Rect::all(size)]}else{vec![]}
        }else{
            let capacity=info.TotalMetadataBufferSize as usize;
            // Metadata originates from Windows but bound allocations nonetheless.
            if capacity>4*1024*1024{bail!("DXGI metadata too large");}
            let mut dirty=vec![RECT::default();capacity.div_ceil(size_of::<RECT>())];let mut moves=vec![DXGI_OUTDUPL_MOVE_RECT::default();capacity.div_ceil(size_of::<DXGI_OUTDUPL_MOVE_RECT>())];let mut dirty_bytes=0;let mut move_bytes=0;
            self.dup.GetFrameMoveRects((moves.len()*size_of::<DXGI_OUTDUPL_MOVE_RECT>()) as u32,moves.as_mut_ptr(),&mut move_bytes)?;
            self.dup.GetFrameDirtyRects((dirty.len()*size_of::<RECT>()) as u32,dirty.as_mut_ptr(),&mut dirty_bytes)?;
            ensure!(dirty_bytes as usize%size_of::<RECT>()==0&&move_bytes as usize%size_of::<DXGI_OUTDUPL_MOVE_RECT>()==0,"Invalid metadata length");
            let dn=dirty_bytes as usize/size_of::<RECT>();let mn=move_bytes as usize/size_of::<DXGI_OUTDUPL_MOVE_RECT>();ensure!(dn<=dirty.len()&&mn<=moves.len(),"Invalid metadata count");
            let mut changed=Vec::with_capacity(dn+mn);for m in &moves[..mn]{changed.push(rect(m.DestinationRect,size)?);}for r in &dirty[..dn]{changed.push(rect(*r,size)?);}
            // Preserve exact DXGI rectangles in normal use. If coalesced metadata
            // overlaps excessively, bounded disjoint tiles avoid redundant bytes.
            let area:usize=changed.iter().map(|r|r.w*r.h).sum();
            if changed.len()>video_wire::MAX_PATCHES||area>size[0]*size[1]{video_wire::tiles(size,&changed)?}else{changed}
        };
        if regions.is_empty()&&cursor_before==self.cursor&&!full{return Ok(None);}
        let mut patches=Vec::with_capacity(regions.len());
        if !regions.is_empty(){let staging=self.staging.as_ref().context("Missing staging texture")?;
            for r in &regions {let src=D3D11_BOX{left:r.x as u32,top:r.y as u32,front:0,right:(r.x+r.w) as u32,bottom:(r.y+r.h) as u32,back:1};self.ctx.CopySubresourceRegion(staging,0,r.x as u32,r.y as u32,0,&texture,0,Some(&src));}
            let mut mapped=D3D11_MAPPED_SUBRESOURCE::default();self.ctx.Map(staging,0,D3D11_MAP_READ,0,Some(&mut mapped))?;let _map=Mapped{ctx:&self.ctx,texture:staging};
            let pitch=mapped.RowPitch as usize;ensure!(!mapped.pData.is_null()&&pitch>=size[0]*4,"Invalid staging map");let base=mapped.pData.cast::<u8>();
            for r in regions {let mut bgra=Vec::with_capacity(r.w*r.h*4);for y in r.y..r.y+r.h{let row=slice::from_raw_parts(base.add(y*pitch+r.x*4),r.w*4);bgra.extend_from_slice(row);}patches.push(Patch{rect:r,bgra});}
        }
        Ok(Some(Packet{seq,size,full,cursor:self.cursor,patches}))
    }}
}
