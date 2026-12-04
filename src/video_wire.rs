//! AI maintenance: only this module defines the lossless desktop packet layout.
//! Native BGRA8 rectangles; each is independently LZ4-compressed. No untrusted
//! allocation from LZ4's size prefix. A delta is valid only after its preceding
//! sequence; full frames re-establish the baseline. Exact rectangles are used
//! normally, with disjoint tiles when needed. Total decoded bytes <= one screen.
use anyhow::{ensure, Context, Result};
use std::io::{Cursor, Read};
pub const MAX_PIXELS: usize = 4096 * 2160;
pub const MAX_EDGE: usize = 4096;
pub const TILE: usize = 128;
pub const MAX_PATCHES: usize = 1024;
pub const MAX_PACKET: usize = MAX_PIXELS * 4 + 1024 * 1024;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect { pub x:usize,pub y:usize,pub w:usize,pub h:usize }
impl Rect {
    pub fn all(size:[usize;2])->Self {Self{x:0,y:0,w:size[0],h:size[1]}}
    pub fn valid(self,size:[usize;2])->bool {self.w>0&&self.h>0&&self.x<size[0]&&self.y<size[1]&&self.w<=size[0]-self.x&&self.h<=size[1]-self.y}
    fn bytes(self)->usize {self.w*self.h*4}
}
pub fn valid_size([w,h]:[usize;2])->bool{w>0&&h>0&&w<=MAX_EDGE&&h<=MAX_EDGE&&w*h<=MAX_PIXELS}
// Merge dirty and move destination rectangles into disjoint 128px tile runs.
// Coalescing avoids repeated GPU readbacks/encoding overlapping metadata.
pub fn tiles(size:[usize;2],dirty:&[Rect])->Result<Vec<Rect>>{
    ensure!(valid_size(size),"Unsupported display dimensions");let [w,h]=size;
    let nx=w.div_ceil(TILE);let ny=h.div_ceil(TILE);let mut marked=vec![false;nx*ny];
    for r in dirty {ensure!(r.valid(size),"Invalid DXGI rectangle");for y in r.y/TILE..=(r.y+r.h-1)/TILE {for x in r.x/TILE..=(r.x+r.w-1)/TILE {marked[y*nx+x]=true;}}}
    if marked.iter().all(|v|*v){return Ok(vec![Rect::all(size)]);}
    let mut out=Vec::new();for y in 0..ny {let mut x=0;while x<nx {if !marked[y*nx+x]{x+=1;continue;}let start=x;while x<nx&&marked[y*nx+x]{x+=1;}let left=start*TILE;let top=y*TILE;out.push(Rect{x:left,y:top,w:(x*TILE).min(w)-left,h:TILE.min(h-top)});}}
    Ok(out)
}
#[derive(Debug)] pub struct Patch {pub rect:Rect,pub bgra:Vec<u8>}
#[derive(Debug)] pub struct Packet {pub seq:u64,pub size:[usize;2],pub full:bool,pub cursor:Option<[usize;2]>,pub patches:Vec<Patch>}
fn put32(out:&mut Vec<u8>,n:usize){out.extend_from_slice(&(n as u32).to_be_bytes());}
fn u32read(r:&mut Cursor<&[u8]>)->Result<usize>{let mut b=[0;4];r.read_exact(&mut b)?;Ok(u32::from_be_bytes(b) as usize)}
fn u64read(r:&mut Cursor<&[u8]>)->Result<u64>{let mut b=[0;8];r.read_exact(&mut b)?;Ok(u64::from_be_bytes(b))}
impl Packet {
    fn validate(&self)->Result<()> {
        ensure!(self.seq>0&&valid_size(self.size)&&self.patches.len()<=MAX_PATCHES,"Invalid screen packet");
        if let Some([x,y])=self.cursor {ensure!(x<self.size[0]&&y<self.size[1],"Invalid cursor");}
        if self.full {ensure!(self.patches.len()==1&&self.patches[0].rect==Rect::all(self.size),"Incomplete full frame");}
        let mut total=0;for p in &self.patches {ensure!(p.rect.valid(self.size)&&p.bgra.len()==p.rect.bytes(),"Invalid patch");total+=p.bgra.len();ensure!(total<=self.size[0]*self.size[1]*4,"Patch budget exceeded");}Ok(())
    }
    pub fn encode(&self)->Result<Vec<u8>>{
        self.validate()?;let mut out=Vec::new();out.extend_from_slice(&self.seq.to_be_bytes());for n in self.size{put32(&mut out,n);}out.push(u8::from(self.full));
        for n in self.cursor.unwrap_or([u32::MAX as usize;2]){put32(&mut out,n);}put32(&mut out,self.patches.len());
        for p in &self.patches{for n in [p.rect.x,p.rect.y,p.rect.w,p.rect.h]{put32(&mut out,n);}let c=lz4_flex::block::compress(&p.bgra);put32(&mut out,c.len());out.extend(c);}
        ensure!(out.len()<=MAX_PACKET,"Compressed screen packet too large");Ok(out)
    }
    pub fn decode(bytes:&[u8])->Result<Self>{
        ensure!(bytes.len()<=MAX_PACKET,"Screen packet too large");let mut r=Cursor::new(bytes);let seq=u64read(&mut r)?;let size=[u32read(&mut r)?,u32read(&mut r)?];ensure!(valid_size(size)&&seq>0,"Invalid display dimensions or sequence");
        let mut b=[0];r.read_exact(&mut b)?;ensure!(b[0]<=1,"Invalid frame flags");let full=b[0]==1;
        let pos=[u32read(&mut r)?,u32read(&mut r)?];let cursor=if pos==[u32::MAX as usize;2]{None}else{ensure!(pos[0]<size[0]&&pos[1]<size[1],"Invalid cursor");Some(pos)};
        let count=u32read(&mut r)?;ensure!(count<=MAX_PATCHES,"Too many patches");let mut patches=Vec::with_capacity(count);let mut total=0;
        for _ in 0..count {let rect=Rect{x:u32read(&mut r)?,y:u32read(&mut r)?,w:u32read(&mut r)?,h:u32read(&mut r)?};ensure!(rect.valid(size),"Patch outside desktop");let raw=rect.bytes();total+=raw;ensure!(total<=size[0]*size[1]*4,"Patch budget exceeded");let n=u32read(&mut r)?;let start=r.position() as usize;let end=start.checked_add(n).context("Patch length overflow")?;ensure!(n>0&&end<=bytes.len(),"Truncated patch");let mut bgra=vec![0;raw];let decoded=lz4_flex::block::decompress_into(&bytes[start..end],&mut bgra).context("Invalid LZ4 block")?;ensure!(decoded==raw,"Wrong LZ4 output size");r.set_position(end as u64);patches.push(Patch{rect,bgra});}
        ensure!(r.position() as usize==bytes.len(),"Trailing frame bytes");let p=Self{seq,size,full,cursor,patches};p.validate()?;Ok(p)
    }
}
#[derive(Default)] pub struct Canvas {pub size:[usize;2],pub seq:u64,pub pixel_seq:u64,pub bgra:Vec<u8>,pub cursor:Option<[usize;2]>}
impl Canvas {
    pub fn apply(&mut self,p:Packet)->Result<()> {
        p.validate()?;
        if p.full {ensure!(p.seq>self.seq,"Old full frame");self.size=p.size;self.bgra=vec![0;p.size[0]*p.size[1]*4];}
        else {ensure!(self.seq!=0&&self.seq.checked_add(1)==Some(p.seq)&&self.size==p.size,"Desktop baseline out of sync");}
        if p.full||!p.patches.is_empty(){self.pixel_seq=p.seq;}
        let width=self.size[0];for patch in p.patches {let r=patch.rect;for row in 0..r.h {let from=row*r.w*4;let to=((r.y+row)*width+r.x)*4;self.bgra[to..to+r.w*4].copy_from_slice(&patch.bgra[from..from+r.w*4]);}}
        self.seq=p.seq;self.cursor=p.cursor;Ok(())
    }
}
#[cfg(test)] mod tests{use super::*;
fn full(seq:u64)->Packet{Packet{seq,size:[4,3],full:true,cursor:None,patches:vec![Patch{rect:Rect::all([4,3]),bgra:vec![7;48]}]}}
#[test] fn full_delta_cursor_and_resync(){let mut c=Canvas::default();let p=full(1);c.apply(Packet::decode(&p.encode().unwrap()).unwrap()).unwrap();let p=Packet{seq:2,size:[4,3],full:false,cursor:Some([1,2]),patches:vec![Patch{rect:Rect{x:1,y:1,w:2,h:1},bgra:vec![42;8]}]};c.apply(Packet::decode(&p.encode().unwrap()).unwrap()).unwrap();assert_eq!(&c.bgra[20..28],&[42;8]);assert_eq!(&c.bgra[0..20],&[7;20]);assert_eq!(c.cursor,Some([1,2]));assert!(c.apply(Packet{seq:4,size:[4,3],full:false,cursor:None,patches:vec![]}).is_err());c.apply(full(5)).unwrap();assert_eq!(c.bgra,vec![7;48]);}
#[test] fn rejects_bad_packets(){let p=full(1);let mut data=p.encode().unwrap();data.pop();assert!(Packet::decode(&data).is_err());let mut data=p.encode().unwrap();data[8..12].copy_from_slice(&u32::MAX.to_be_bytes());assert!(Packet::decode(&data).is_err());assert!(Canvas::default().apply(Packet{seq:1,size:[4,3],full:false,cursor:None,patches:vec![]}).is_err());}
#[test] fn dirty_tiles_are_disjoint_and_bounded(){let r=Rect{x:120,y:120,w:20,h:20};let a=tiles([300,300],&[r,r]).unwrap();assert_eq!(a,vec![Rect{x:0,y:0,w:256,h:128},Rect{x:0,y:128,w:256,h:128}]);assert!(tiles([300,300],&[Rect{x:299,y:0,w:2,h:1}]).is_err());assert!(tiles([300,300],&[]).unwrap().is_empty());}
}
