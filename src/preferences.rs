//! Desired settings are independent of authenticated session consent.
//! All choices except Windows login startup (HKCU Run) are in settings.json.
//! Keep native_fps key; only retired 10 FPS migrates to 60. Unknown values fail closed.
use serde::{Deserialize, Serialize};
use crate::input::Side;
use std::path::Path;
use anyhow::{ensure, Result};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub input: bool, pub clipboard: bool, pub video: bool, pub fullscreen: bool,
    pub side: Side, #[serde(rename="native_fps")] pub fps: u8,
    pub close_to_tray: bool, pub start_hidden: bool,
    pub auto_connect: bool, pub auto_target: Option<String>,
}
impl Default for Preferences {
    fn default() -> Self { Self { input:true, clipboard:true, video:true, fullscreen:true,
        side:Side::Right, fps:crate::video::DEFAULT_FPS, close_to_tray:true,
        start_hidden:false, auto_connect:false, auto_target:None } }
}
impl Preferences {
    pub fn safe() -> Self { Self { input:false, clipboard:false, video:false, fullscreen:false,
        close_to_tray:false, ..Self::default() } }
    pub fn load(dir:&Path) -> Result<Self> {
        let p=dir.join("settings.json"); if !p.try_exists()? { return Ok(Self::default()); }
        let b=std::fs::read(p)?; ensure!(b.len()<=16384,"Settings file too large");
        let mut s:Self=serde_json::from_slice(&b)?;
        if s.fps==10 { s.fps=crate::video::DEFAULT_FPS; }
        ensure!(crate::video::valid_fps(s.fps),"Invalid FPS");
        ensure!(s.auto_target.as_deref().is_none_or(crate::protocol::valid_id),"Invalid auto-connect identity");
        Ok(s)
    }
    pub fn save(&self,dir:&Path)->Result<()> { crate::store::write_atomic(&dir.join("settings.json"),self) }
}
#[cfg(test)] mod tests { use super::*;
    #[test] fn defaults_and_roundtrip()->Result<()> { let d=tempfile::tempdir()?; let mut p=Preferences::load(d.path())?;
        assert!(p.input&&p.clipboard&&p.video&&p.fullscreen&&p.close_to_tray); assert_eq!(p.fps,60);
        assert!(!p.start_hidden&&!p.auto_connect); p.input=false;p.video=false;p.side=Side::Left;p.fps=90;
        p.auto_connect=true;p.auto_target=Some("a".repeat(64));p.start_hidden=true;p.save(d.path())?;
        assert_eq!(Preferences::load(d.path())?,p); Ok(()) }
    #[test] fn migrate_only_retired_fps()->Result<()> { let d=tempfile::tempdir()?; let path=d.path().join("settings.json");
        for (old,new) in [(10,60),(15,15),(30,30),(60,60),(90,90)] {
            std::fs::write(&path,format!(r#"{{"native_fps":{old},"input":false,"side":"left"}}"#))?;
            let p=Preferences::load(d.path())?;assert_eq!(p.fps,new);assert!(!p.input);assert_eq!(p.side,Side::Left);assert!(p.clipboard);
        }
        std::fs::write(&path,br#"{"fps":30,"input":false}"#)?; assert_eq!(Preferences::load(d.path())?.fps,60);Ok(()) }
    #[test] fn invalid_settings_rejected()->Result<()> { let d=tempfile::tempdir()?;let p=d.path().join("settings.json");
        for raw in [br#"{"native_fps":120}"#.as_slice(),br#"{"auto_target":"not-a-fingerprint"}"#,b"bad"] {
            std::fs::write(&p,raw)?;assert!(Preferences::load(d.path()).is_err());assert_eq!(std::fs::read(&p)?,raw); }
        Ok(()) }
}
