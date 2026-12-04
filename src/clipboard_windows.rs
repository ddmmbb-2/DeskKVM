//! Native clipboard boundary. No global keyboard hook changes. Serialize local
//! clipboard access and record the exact sequence number while clipboard is open.
//! Never expose source paths over the network; CF_HDROP is published only for staged files.
use crate::clipboard_wire::{self as wire, MAX_IMAGE, MAX_ITEMS, MAX_TEXT};
use anyhow::{ensure, Context, Result};
use std::{path::PathBuf, os::windows::ffi::OsStrExt, ptr::{null,null_mut}, slice};
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::{Foundation::{HWND,HGLOBAL,GlobalFree},System::{DataExchange::*,Memory::*},UI::WindowsAndMessaging::{CreateWindowExW,DestroyWindow,HWND_MESSAGE}};

const CF_UNICODETEXT:u32=13;
const CF_DIB:u32=8;
const CF_DIBV5:u32=17;
const CF_HDROP:u32=15;
const MAX_DROP:usize=2*1024*1024;

pub enum Content {Text(Vec<u8>),Image(Vec<u8>),Files(Vec<PathBuf>)}
#[derive(Default)]
pub struct Native {seen:u32}
struct Open;
impl Open {fn try_open(hwnd:HWND)->Option<Self>{(unsafe{OpenClipboard(hwnd)}!=0).then_some(Self)}}
impl Drop for Open {fn drop(&mut self){unsafe{CloseClipboard();}}}
struct Window(HWND);
impl Window {fn new()->Result<Self>{let class:Vec<u16>="STATIC\0".encode_utf16().collect();let hwnd=unsafe{CreateWindowExW(0,class.as_ptr(),null(),0,0,0,0,0,HWND_MESSAGE,null_mut(),null_mut(),null())};ensure!(!hwnd.is_null(),"Cannot create clipboard owner window");Ok(Self(hwnd))}}
impl Drop for Window {fn drop(&mut self){unsafe{DestroyWindow(self.0);}}}
struct Block(HGLOBAL);
impl Block {
    fn new(bytes:&[u8])->Result<Self>{let h=unsafe{GlobalAlloc(GMEM_MOVEABLE,bytes.len())};ensure!(!h.is_null(),"Clipboard allocation failed");let block=Self(h);let p=unsafe{GlobalLock(h)};ensure!(!p.is_null(),"Clipboard memory lock failed");unsafe{std::ptr::copy_nonoverlapping(bytes.as_ptr(),p.cast::<u8>(),bytes.len());GlobalUnlock(h);}Ok(block)}
    fn publish(mut self,fmt:u32)->Result<()> {let h=unsafe{SetClipboardData(fmt,self.0)};ensure!(!h.is_null(),"SetClipboardData failed");self.0=null_mut();Ok(())}
}
impl Drop for Block {fn drop(&mut self){if !self.0.is_null(){unsafe{GlobalFree(self.0);}}}}
fn has(fmt:u32)->bool{unsafe{IsClipboardFormatAvailable(fmt)!=0}}
fn raw(fmt:u32,max:usize)->Result<Vec<u8>>{let h=unsafe{GetClipboardData(fmt)};ensure!(!h.is_null(),"Clipboard format unavailable");let n=unsafe{GlobalSize(h)};ensure!(n>0&&n<=max,"Clipboard data exceeds limit");let p=unsafe{GlobalLock(h)};ensure!(!p.is_null(),"Clipboard memory unavailable");let data=unsafe{slice::from_raw_parts(p.cast::<u8>(),n).to_vec()};unsafe{GlobalUnlock(h);};Ok(data)}
fn drop_effect()->u32{let name:Vec<u16>="Preferred DropEffect\0".encode_utf16().collect();unsafe{RegisterClipboardFormatW(name.as_ptr())}}
fn parse_drop(b:&[u8])->Result<Vec<PathBuf>>{
    ensure!(b.len()>=24,"Invalid file clipboard");let offset=u32::from_le_bytes(b[0..4].try_into().unwrap()) as usize;let wide=u32::from_le_bytes(b[16..20].try_into().unwrap());
    ensure!(offset>=20&&offset<=b.len()-4&&offset%2==0&&wide!=0,"Only Unicode file lists supported");
    let mut out=Vec::new();let mut units=Vec::new();let mut terminated=false;
    for chunk in b[offset..].chunks_exact(2){let u=u16::from_le_bytes([chunk[0],chunk[1]]);if u==0{if units.is_empty(){terminated=true;break;}out.push(PathBuf::from(String::from_utf16(&units).context("Invalid file name encoding")?));units.clear();ensure!(out.len()<=MAX_ITEMS,"Too many clipboard files");}else{units.push(u);ensure!(units.len()<=32767,"File path exceeds limit");}}
    ensure!(terminated&&!out.is_empty(),"Invalid file list terminator");Ok(out)
}
fn encode_drop(paths:&[PathBuf])->Result<Vec<u8>>{
    ensure!(!paths.is_empty()&&paths.len()<=MAX_ITEMS,"No staged files");let mut b=vec![0u8;20];b[..4].copy_from_slice(&20u32.to_le_bytes());b[16..20].copy_from_slice(&1u32.to_le_bytes());
    for path in paths {ensure!(path.is_absolute(),"Staging path is not absolute");for u in path.as_os_str().encode_wide(){ensure!(u!=0,"Invalid staging path");b.extend_from_slice(&u.to_le_bytes());}b.extend_from_slice(&[0,0]);ensure!(b.len()+2<=MAX_DROP,"File list too large");}b.extend_from_slice(&[0,0]);Ok(b)
}
pub fn sequence()->Result<u32>{let n=unsafe{GetClipboardSequenceNumber()};ensure!(n!=0,"Clipboard sequence unavailable");Ok(n)}
impl Native {
    pub fn baseline(&mut self)->Result<()> {self.seen=sequence()?;Ok(())}
    pub fn poll(&mut self,token:&CancellationToken)->Result<Option<Content>>{
        if token.is_cancelled()||sequence()?==self.seen{return Ok(None);}
        let Some(_open)=Open::try_open(null_mut()) else{return Ok(None);};
        if token.is_cancelled()||sequence()?==self.seen{return Ok(None);}
        let result=(||{
            if has(CF_HDROP){let fmt=drop_effect();if fmt!=0&&has(fmt){let b=raw(fmt,64)?;ensure!(b.len()>=4,"Invalid drop effect");let effect=u32::from_le_bytes(b[..4].try_into().unwrap());ensure!(effect&2==0,"Cut/move is not supported; use Copy");}return Ok(Some(Content::Files(parse_drop(&raw(CF_HDROP,MAX_DROP)?)?)));}
            if has(CF_UNICODETEXT){let mut b=raw(CF_UNICODETEXT,MAX_TEXT as usize)?;let end=b.chunks_exact(2).position(|u|u==[0,0]).context("Missing Unicode text terminator")?;b.truncate((end+1)*2);wire::validate_text(&b)?;return Ok(Some(Content::Text(b)));}
            if has(CF_DIBV5)||has(CF_DIB){
                // Prefer V5 when supported; Windows can synthesize a simpler DIB.
                for fmt in [CF_DIBV5,CF_DIB] {if has(fmt){if let Ok(mut bytes)=raw(fmt,MAX_IMAGE as usize){if let Ok(n)=wire::dib_length(&bytes){bytes.truncate(n);return Ok(Some(Content::Image(bytes)));}}}}
                anyhow::bail!("Unsupported bitmap format");
            }
            Ok(None)
        })();
        // A failed or unsupported local clipboard is not retried indefinitely.
        self.seen=sequence()?;result
    }
    pub fn publish(&mut self,data:Content,expected:u32,token:&CancellationToken)->Result<()> {
        let (format,bytes,effect)=match data {
            Content::Text(b)=>{wire::validate_text(&b)?;(CF_UNICODETEXT,b,None)},
            Content::Image(b)=>{ensure!(wire::dib_length(&b)?==b.len(),"Unexpected image padding");let fmt=if u32::from_le_bytes(b[..4].try_into().unwrap())==124{CF_DIBV5}else{CF_DIB};(fmt,b,None)},
            Content::Files(paths)=>{let fmt=drop_effect();ensure!(fmt!=0,"Cannot register copy-only drop effect");(CF_HDROP,encode_drop(&paths)?,Some((fmt,Block::new(&1u32.to_le_bytes())?)))},
        };
        let block=Block::new(&bytes)?;
        let window=Window::new()?;
        // Never clear clipboard if another application changed it while receiving.
        let _open=Open::try_open(window.0).context("Clipboard busy; copy again")?;
        ensure!(!token.is_cancelled()&&sequence()?==expected,"Clipboard changed locally or sharing stopped; incoming copy discarded");
        ensure!(unsafe{EmptyClipboard()}!=0,"EmptyClipboard failed");
        if let Some((fmt,effect))=effect{effect.publish(fmt)?;}
        block.publish(format)?;
        // Capture while open so the sender cannot echo our write; no other app can
        // acquire the clipboard until this guard drops.
        self.seen=unsafe{GetClipboardSequenceNumber()};Ok(())
    }
}
#[cfg(test)]mod tests{use super::*;#[test]fn drop_roundtrip(){let p=vec![PathBuf::from(r"C:\測試\a.txt"),PathBuf::from(r"D:\folder")];assert_eq!(parse_drop(&encode_drop(&p).unwrap()).unwrap(),p);assert!(parse_drop(&[0;20]).is_err());}}
