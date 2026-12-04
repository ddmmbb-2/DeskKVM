//! Clipboard protocol: bounded metadata + exact payload lengths + SHA-256 per item.
//! Remote paths are only relative components, never source paths or destination commands.
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::{Path, PathBuf}, fs};

pub const MAX_META: usize = 2 * 1024 * 1024;
pub const MAX_ITEMS: usize = 4096;
pub const MAX_TEXT: u64 = 2 * 1024 * 1024;
pub const MAX_IMAGE: u64 = 64 * 1024 * 1024;
pub const MAX_FILES: u64 = 8 * 1024 * 1024 * 1024;
pub const MAX_CACHE: u64 = 16 * 1024 * 1024 * 1024;
pub const MAX_BATCHES: usize = 128;
pub const CHUNK: usize = 64 * 1024;
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry { pub path: Vec<String>, pub dir: bool, pub size: u64 }
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag="kind",rename_all="snake_case")]
pub enum Offer { Text { size: u64 }, Image { size: u64 }, Files { entries: Vec<Entry> } }

pub fn valid_component(s: &str) -> bool {
    if s.is_empty() || s.encode_utf16().count()>240 || s=="." || s==".." || s.starts_with(' ') || s.ends_with([' ','.']) || s.chars().any(|c| c.is_control() || "<>:\"/\\|?*".contains(c)) {return false;}
    let stem=s.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    if matches!(stem.as_str(),"CON"|"PRN"|"AUX"|"NUL"|"CONIN$"|"CONOUT$"|"CLOCK$") {return false;}
    for prefix in ["COM","LPT"] {if let Some(n)=stem.strip_prefix(prefix) {if n.chars().count()==1 && "0123456789¹²³".contains(n) {return false;}}}
    true
}
impl Offer {
    pub fn validate(&self)->Result<u64>{
        match self {
            Self::Text{size}=>{ensure!(*size>=2 && *size<=MAX_TEXT && *size%2==0,"Invalid text size");Ok(*size)},
            Self::Image{size}=>{ensure!(*size>=40 && *size<=MAX_IMAGE,"Invalid image size");Ok(*size)},
            Self::Files{entries}=>{
                ensure!(!entries.is_empty() && entries.len()<=MAX_ITEMS,"File count limit");
                let mut names=BTreeMap::<Vec<String>,bool>::new();let mut total=0u64;
                for e in entries {
                    ensure!(!e.path.is_empty() && e.path.len()<=32 && e.path.iter().all(|s|valid_component(s)),"Unsafe file name");
                    ensure!(e.path.iter().map(|s|s.encode_utf16().count()+1).sum::<usize>()<=1000,"File path too long");
                    // Parent must already be declared. Case-folded duplicates are rejected;
                    // create_new/create_dir also catch OS-specific name equivalences.
                    let key=e.path.iter().map(|s|s.to_lowercase()).collect::<Vec<_>>();
                    if key.len()>1 {ensure!(names.get(&key[..key.len()-1])==Some(&true),"Missing directory parent");}
                    ensure!(names.insert(key,e.dir).is_none(),"Duplicate file name");
                    ensure!(!e.dir || e.size==0,"Directory has payload");
                    total=total.checked_add(e.size).context("File size overflow")?;
                    ensure!(total<=MAX_FILES,"Transfer exceeds 8 GiB");
                }
                Ok(total)
            }
        }
    }
    pub fn encode(&self)->Result<Vec<u8>>{self.validate()?;let b=serde_json::to_vec(self)?;ensure!(b.len()<=MAX_META,"Manifest exceeds limit");Ok(b)}
}
pub fn relative_path(root:&Path, parts:&[String])->PathBuf {let mut p=root.to_path_buf();for part in parts{p.push(part);}p}

pub fn is_reparse(meta:&fs::Metadata)->bool {
    if meta.file_type().is_symlink(){return true;}
    #[cfg(windows)] {use std::os::windows::fs::MetadataExt; if meta.file_attributes()&0x400!=0{return true;}}
    false
}
pub fn plain_meta(path:&Path)->Result<fs::Metadata>{let m=fs::symlink_metadata(path)?;ensure!(!is_reparse(&m) && (m.is_dir()||m.is_file()),"Special file/reparse point not supported");Ok(m)}
// Reject junctions and symlinks in the entire source path, not just the leaf.
pub fn check_source(path:&Path)->Result<fs::Metadata>{
    ensure!(path.is_absolute(),"Source is not absolute");
    #[cfg(windows)] {use std::path::{Component,Prefix};ensure!(matches!(path.components().next(),Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_)|Prefix::VerbatimDisk(_))),"Only local drive paths are supported");}
    ensure!(!path.components().any(|c|matches!(c,std::path::Component::ParentDir|std::path::Component::CurDir)),"Invalid source path");
    // On Windows a bare drive prefix (C:) is not the root; stop at the rooted path.
    for a in path.ancestors().skip(1){if a.has_root(){let m=plain_meta(a)?;ensure!(m.is_dir(),"Source ancestor is not a directory");}}
    plain_meta(path)
}
pub fn validate_text(bytes:&[u8])->Result<()> {
    ensure!(bytes.len()>=2 && bytes.len() as u64<=MAX_TEXT && bytes.len()%2==0,"Invalid Unicode text size");
    let units=bytes.chunks_exact(2).map(|a|u16::from_le_bytes([a[0],a[1]])).collect::<Vec<_>>();
    ensure!(units.last()==Some(&0) && !units[..units.len()-1].contains(&0),"Invalid Unicode text terminator");
    String::from_utf16(&units[..units.len()-1]).context("Invalid UTF-16")?;Ok(())
}
// Only safe, ordinary 24/32-bit uncompressed RGB DIBs. Do not accept embedded
// JPEG/PNG/profile payloads or unbounded image dimensions from a peer.
pub fn dib_length(b:&[u8])->Result<usize>{
    ensure!(b.len()>=40 && b.len() as u64<=MAX_IMAGE,"Invalid DIB length");
    let u32at=|i:usize|u32::from_le_bytes(b[i..i+4].try_into().unwrap());
    let u16at=|i:usize|u16::from_le_bytes(b[i..i+2].try_into().unwrap());
    let head=u32at(0) as usize;ensure!(matches!(head,40|108|124)&&head<=b.len(),"Unsupported DIB header");
    let w=u32at(4) as i32;let h=u32at(8) as i32;let bits=u16at(14) as u64;let compression=u32at(16);
    ensure!(w>0 && w<=16384 && h!=0 && h.unsigned_abs()<=16384 && u16at(12)==1 && matches!(bits,24|32),"Unsupported DIB geometry");
    ensure!(compression==0 || (compression==3 && bits==32),"Unsupported DIB compression");
    ensure!(u32at(32)==0,"DIB palettes are unsupported");
    if head==124 {ensure!(u32at(112)==0 && u32at(116)==0,"Embedded DIB profiles are unsupported");}
    let offset=head+if head==40 && compression==3 {12}else{0};
    ensure!(offset<=b.len(),"Missing DIB masks");
    if compression==3 {let masks=[u32at(40),u32at(44),u32at(48)];ensure!(masks.iter().all(|m|*m!=0) && masks[0]&masks[1]==0 && masks[0]&masks[2]==0 && masks[1]&masks[2]==0,"Invalid DIB masks");}
    let pixels=((w as u64*bits+31)/32)*4*h.unsigned_abs() as u64;
    let size=offset as u64+pixels;ensure!(size<=MAX_IMAGE && size<=b.len() as u64,"Truncated DIB");
    ensure!(u32at(20)==0 || u32at(20) as u64==pixels,"Invalid DIB image size");Ok(size as usize)
}
#[cfg(test)] mod tests{
    use super::*;
    #[test]fn windows_names(){for s in ["..","C:foo","\\\\server","a/b","CON.txt","COM¹.txt","LPT9","NUL ","file.","a:b","CONIN$","x\0"]{assert!(!valid_component(s),"{s:?}");}assert!(valid_component("測試 1.txt"));}
    #[test]fn manifest_limits(){let f=|p:&[&str],dir,size|Entry{path:p.iter().map(|s|s.to_string()).collect(),dir,size};assert!(Offer::Files{entries:vec![f(&["資料"],true,0),f(&["資料","a.txt"],false,3)]}.validate().is_ok());assert!(Offer::Files{entries:vec![f(&["a","b"],false,3)]}.validate().is_err());assert!(Offer::Files{entries:vec![f(&["A"],false,0),f(&["a"],false,0)]}.validate().is_err());assert!(Offer::Files{entries:vec![f(&["a"],false,MAX_FILES+1)]}.validate().is_err());}
    #[test]fn utf16(){assert!(validate_text(&[65,0,0,0]).is_ok());assert!(validate_text(&[0,0,65,0,0,0]).is_err());assert!(validate_text(&[0,216,0,0]).is_err());}
    #[test]fn dib(){let mut b=vec![0;44];b[0]=40;b[4]=1;b[8]=1;b[12]=1;b[14]=24;assert_eq!(dib_length(&b).unwrap(),44);b[8]=2;assert!(dib_length(&b).is_err());}
}
