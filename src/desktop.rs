//! Windows resident shell. Tray creation/ownership stays on the eframe thread;
//! the background worker consumes tray events and can wake the SAME native root
//! window even when eframe 0.31 stops delivering hidden-window redraws.
//! Never register Raw Input here. Never create a second desktop render window.
use anyhow::{Context,Result};
use eframe::egui;
use raw_window_handle::{HasWindowHandle,RawWindowHandle};
use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
use tray_icon::{TrayIcon,TrayIconBuilder,Icon,TrayIconEvent,MouseButton,menu::{Menu,MenuItem,MenuEvent}};
use windows_sys::Win32::{Foundation::HWND,UI::WindowsAndMessaging::{ShowWindow,ShowWindowAsync,IsIconic,IsWindowVisible,SetForegroundWindow,SW_HIDE,SW_RESTORE,SW_SHOWNOACTIVATE,SW_SHOW}};
use crate::{core::Core,resident::Runtime};

pub struct Desktop { _tray:TrayIcon, pub window:Arc<WindowControl> }
pub struct WindowControl {
    hwnd:usize, ctx:egui::Context,
    // parked means the user wants the root hidden. revealed temporarily wakes
    // it for auto KVM; after native fullscreen teardown it is parked again.
    parked:AtomicBool,revealed:AtomicBool,exit:AtomicBool,focus:AtomicBool,
}
impl Desktop {
    pub fn new(frame:&eframe::Frame,ctx:&egui::Context)->Result<Self> {
        let handle=frame.window_handle().context("Root window handle")?;
        let RawWindowHandle::Win32(h)=handle.as_raw() else {anyhow::bail!("Not a Win32 window");};
        let menu=Menu::new();
        for (id,title) in [("show","顯示 CrossDesk"),("disconnect","中斷連線／暫停自動重連"),("resume","恢復自動連線"),("stop","停止鍵鼠共享"),("exit","完全結束 CrossDesk")] {
            let item=MenuItem::with_id(id,title,true,None);menu.append(&item)?;
        }
        // Original generated monitor icon; no external assets or font required.
        let mut rgba=vec![0u8;32*32*4];
        for y in 0..32 {for x in 0..32 {
            let color=if (2..30).contains(&x)&&(3..24).contains(&y){if (5..27).contains(&x)&&(6..21).contains(&y){[39,122,162,255]}else{[226,239,245,255]}}
                else if ((13..19).contains(&x)&&(24..27).contains(&y))||((8..24).contains(&x)&&(27..29).contains(&y)){[226,239,245,255]}else{[0,0,0,0]};
            let i=(y*32+x)*4;rgba[i..i+4].copy_from_slice(&color);
        }}
        let icon=Icon::from_rgba(rgba,32,32)?;
        let tray=TrayIconBuilder::new().with_menu(Box::new(menu)).with_menu_on_left_click(false).with_tooltip("CrossDesk · 區網跨電腦控制").with_icon(icon).build()?;
        let window=Arc::new(WindowControl{hwnd:h.hwnd.get() as usize,ctx:ctx.clone(),parked:AtomicBool::new(false),revealed:AtomicBool::new(false),exit:AtomicBool::new(false),focus:AtomicBool::new(false)});
        Ok(Self{_tray:tray,window})
    }
}
impl WindowControl {
    fn hwnd(&self)->HWND{self.hwnd as HWND}
    pub fn request_exit(&self){self.exit.store(true,Ordering::Release);}
    pub fn exiting(&self)->bool{self.exit.load(Ordering::Acquire)}
    pub fn parked(&self)->bool{self.parked.load(Ordering::Acquire)}
    pub fn revealed(&self)->bool{self.revealed.load(Ordering::Acquire)}
    pub fn apply_focus(&self){if self.focus.swap(false,Ordering::AcqRel){unsafe{let _=SetForegroundWindow(self.hwnd());}self.ctx.send_viewport_cmd(egui::ViewportCommand::Focus);}}
    /// Called on the UI thread after close cancellation or fullscreen teardown.
    pub fn park(&self){self.parked.store(true,Ordering::Release);self.revealed.store(false,Ordering::Release);unsafe{ShowWindow(self.hwnd(),SW_HIDE);}}
    fn show_explicit(&self){self.parked.store(false,Ordering::Release);self.revealed.store(false,Ordering::Release);self.focus.store(true,Ordering::Release);unsafe{ShowWindowAsync(self.hwnd(),SW_RESTORE);ShowWindowAsync(self.hwnd(),SW_SHOW);}self.ctx.request_repaint();}
    fn show_for_kvm(&self){if !self.revealed.swap(true,Ordering::AcqRel){unsafe{ShowWindowAsync(self.hwnd(),SW_SHOWNOACTIVATE);}self.ctx.request_repaint();}}
    /// Background: does not depend on egui painting when the root is hidden.
    pub fn poll(&self,r:&mut Runtime,c:&Core){
        while let Ok(e)=TrayIconEvent::receiver().try_recv(){if matches!(e,TrayIconEvent::Click{button:MouseButton::Left,..}|TrayIconEvent::DoubleClick{button:MouseButton::Left,..}){self.show_explicit();}}
        while let Ok(e)=MenuEvent::receiver().try_recv(){match e.id.0.as_str(){
            "show"=>self.show_explicit(),
            "disconnect"=>{r.pause();c.disconnect();},
            "resume"=>{r.resume();},
            "stop"=>{r.prefs.input=false;c.input.enable(false);},
            "exit"=>{r.pause();c.disconnect();self.exit.store(true,Ordering::Release);self.show_explicit();},
            _=>{},
        }}
        if self.exiting(){return;}
        let prompt=c.state.lock().unwrap().prompt.is_some();
        let i=c.input.snapshot();let outbound=i.live&&i.enabled&&i.visual_required&&i.mode=="Outbound";
        let (visible,minimized)=unsafe{(IsWindowVisible(self.hwnd())!=0,IsIconic(self.hwnd())!=0)};
        if prompt&&(!visible||minimized){self.show_explicit();return;}
        // A normal minimize can be turned into tray parking. Do not park an
        // outbound control or manual preview; the root has to remain recoverable.
        if minimized&&!self.parked()&&!self.focus.load(Ordering::Acquire)&&r.prefs.close_to_tray&&i.mode=="Local"&&c.video.snapshot().local.request.is_none(){
            self.parked.store(true,Ordering::Release);self.revealed.store(false,Ordering::Release);
            unsafe{ShowWindowAsync(self.hwnd(),SW_HIDE);}return;
        }
        if outbound {
            if self.parked(){self.show_for_kvm();}
            else if minimized||!visible{unsafe{ShowWindowAsync(self.hwnd(),SW_RESTORE);}self.ctx.request_repaint();}
        }
    }
}

// Explicit opt-in only: current-user login entry, not a service or scheduled task.
// Windows registry is the source of truth; no duplicate boolean in settings.json.
const RUN_KEY:&str=r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_NAME:&str="CrossDesk";
#[derive(Clone,Debug,PartialEq,Eq)]pub enum Startup {Off,Current,Other}
fn command_line()->Result<String>{let exe=std::env::current_exe()?;let exe=exe.to_str().context("Executable path is not Unicode")?;Ok(format!("\"{exe}\""))}
pub fn startup_status()->Result<Startup>{
    use winreg::{RegKey,enums::{HKEY_CURRENT_USER,KEY_READ}};
    let hk=RegKey::predef(HKEY_CURRENT_USER);
    let key=match hk.open_subkey_with_flags(RUN_KEY,KEY_READ){Ok(k)=>k,Err(e)if e.kind()==std::io::ErrorKind::NotFound=>return Ok(Startup::Off),Err(e)=>return Err(e.into())};
    match key.get_value::<String,_>(RUN_NAME){Ok(v)=>Ok(if v==command_line()?{Startup::Current}else{Startup::Other}),Err(e)if e.kind()==std::io::ErrorKind::NotFound=>Ok(Startup::Off),Err(e)=>Err(e.into())}
}
pub fn set_startup(enabled:bool)->Result<Startup>{
    use winreg::{RegKey,enums::{HKEY_CURRENT_USER,KEY_SET_VALUE}};
    let hk=RegKey::predef(HKEY_CURRENT_USER);
    if enabled{let (key,_)=hk.create_subkey(RUN_KEY)?;key.set_value(RUN_NAME,&command_line()?)?;}
    else{match hk.open_subkey_with_flags(RUN_KEY,KEY_SET_VALUE){Ok(key)=>match key.delete_value(RUN_NAME){Ok(())=>{},Err(e)if e.kind()==std::io::ErrorKind::NotFound=>{},Err(e)=>return Err(e.into())},Err(e)if e.kind()==std::io::ErrorKind::NotFound=>{},Err(e)=>return Err(e.into())}}
    startup_status()
}
