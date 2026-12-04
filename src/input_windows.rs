//! Windows-only input actor. Hooks and SendInput run on one dedicated message thread.
//! Hooks do not perform network I/O, and injected events never re-enter the forwarding path.
//! Raw mouse deltas are coalesced; buttons/keys remain ordered and are never dropped.
use crate::input::{Bridge,Event,Key,Packet,Side,MAX_AGE};
use std::{cell::RefCell,collections::BTreeSet,mem::{size_of,zeroed},ptr::{null,null_mut},sync::{Arc,atomic::Ordering},time::{Duration,Instant}};
use windows_sys::Win32::{Foundation::*,System::LibraryLoader::GetModuleHandleW,UI::{HiDpi::*,Input::{*,KeyboardAndMouse::*},WindowsAndMessaging::*}};

const SCROLL: u16=0x91;
const EDGE_PUSH:i32=4;
const EDGE_INSET:i32=12;
const PENDING_LIMIT:Duration=Duration::from_millis(700);
const FLUSH:Duration=Duration::from_millis(8);
#[derive(Clone,Copy)]
enum Mode{Local,Pending{id:u64,side:Side,y:u16,since:Instant},Outbound{id:u64,side:Side,y:u16},Inbound{id:u64,edge:Side,x:i32,y:i32}}
impl Mode {
    fn id(self)->Option<u64>{match self{Self::Local=>None,Self::Pending{id,..}|Self::Outbound{id,..}|Self::Inbound{id,..}=>Some(id)}}
    fn captures(self)->bool{matches!(self,Self::Pending{..}|Self::Outbound{..})}
}
struct Actor{
    bridge:Arc<Bridge>,epoch:u64,mode:Mode,next_id:u64,
    push:i32,dx:i32,dy:i32,return_at:Option<(Side,u16)>,last_end:Instant,
    remote_keys:BTreeSet<Key>,remote_buttons:BTreeSet<u8>,release_keys:BTreeSet<Key>,release_buttons:BTreeSet<u8>,
    swallowed_keys:BTreeSet<Key>,swallowed_buttons:BTreeSet<u8>,
}
impl Actor{
    fn new(bridge:Arc<Bridge>)->Self{Self{bridge,epoch:0,mode:Mode::Local,next_id:0,push:0,dx:0,dy:0,return_at:None,last_end:Instant::now(),remote_keys:BTreeSet::new(),remote_buttons:BTreeSet::new(),release_keys:BTreeSet::new(),release_buttons:BTreeSet::new(),swallowed_keys:BTreeSet::new(),swallowed_buttons:BTreeSet::new()}}
    fn send(&self,p:Packet)->bool{self.bridge.send(self.epoch,p)}
    fn local(&mut self,notify:bool,detail:&str){
        if let Some(id)=self.mode.id(){
            if notify{let _=self.send(Packet::Stop{id});}
            if let Mode::Outbound{side,y,..}|Mode::Pending{side,y,..}=self.mode{self.return_at=Some((side,y));}
            self.release_keys.append(&mut self.remote_keys);self.release_buttons.append(&mut self.remote_buttons);
            self.last_end=Instant::now();
        }
        self.mode=Mode::Local;self.push=0;self.dx=0;self.dy=0;self.bridge.status("Local",detail);
    }
    fn emergency(&mut self){self.local(true,"Scroll Lock：已中止並停用共享");self.bridge.enable(false);}
    fn failure(&mut self,detail:&str){self.local(true,detail);self.bridge.fail();}
    fn flush(&mut self){if !self.bridge.can_forward(){self.dx=0;self.dy=0;return;}if let Mode::Outbound{id,..}=self.mode{if self.dx!=0||self.dy!=0{let input=Event::Move{dx:self.dx.clamp(-8192,8192),dy:self.dy.clamp(-8192,8192)};self.dx=0;self.dy=0;if !self.send(Packet::Event{id,input}){self.failure("鍵鼠佇列已中止");}}}}
    fn forward(&mut self,input:Event){self.flush();if !self.bridge.can_forward(){return;}if let Mode::Outbound{id,..}=self.mode{if !input.valid()||!self.send(Packet::Event{id,input}){self.failure("鍵鼠事件傳送失敗");}}}
    fn key(&mut self,key:Key,down:bool)->bool{
        if key.vk==SCROLL && self.mode.id().is_some(){if down{self.swallowed_keys.insert(key);self.emergency();}else{self.swallowed_keys.remove(&key);}return true;}
        if self.mode.captures(){if down{self.swallowed_keys.insert(key);}else{self.swallowed_keys.remove(&key);}if key.vk!=SCROLL{self.forward(Event::Key{key,down});}return true;}
        if self.swallowed_keys.contains(&key){if !down{self.swallowed_keys.remove(&key);}return true;}
        if matches!(self.mode,Mode::Inbound{..}){self.local(true,"本機鍵盤已取回控制權");}
        false
    }
    fn mouse(&mut self,msg:u32,data:u32)->bool{
        let button=match msg{WM_LBUTTONDOWN=>Some((1,true)),WM_LBUTTONUP=>Some((1,false)),WM_RBUTTONDOWN=>Some((2,true)),WM_RBUTTONUP=>Some((2,false)),WM_MBUTTONDOWN=>Some((3,true)),WM_MBUTTONUP=>Some((3,false)),WM_XBUTTONDOWN|WM_XBUTTONUP=>Some((if data>>16==1{4}else{5},msg==WM_XBUTTONDOWN)),_=>None};
        if self.mode.captures(){
            if let Some((button,down))=button{if down{self.swallowed_buttons.insert(button);}else{self.swallowed_buttons.remove(&button);}self.forward(Event::Button{button,down});}
            else if msg==WM_MOUSEWHEEL||msg==WM_MOUSEHWHEEL{self.forward(Event::Wheel{delta:(data>>16) as i16 as i32,horizontal:msg==WM_MOUSEHWHEEL});}
            return true;
        }
        if let Some((button,down))=button{if self.swallowed_buttons.contains(&button){if !down{self.swallowed_buttons.remove(&button);}return true;}}
        if matches!(self.mode,Mode::Inbound{..}){self.local(true,"本機滑鼠已取回控制權");}
        false
    }
    fn raw(&mut self,dx:i32,dy:i32){
        if matches!(self.mode,Mode::Outbound{..}){if !self.bridge.can_forward(){return;}self.dx=self.dx.saturating_add(dx);self.dy=self.dy.saturating_add(dy);return;}
        if !matches!(self.mode,Mode::Local)||self.last_end.elapsed()<Duration::from_millis(300){return;}
        let s=self.bridge.snapshot();if !s.ready||!s.enabled||!s.live||s.epoch!=self.epoch{self.push=0;return;}
        let Some((w,h))=screen()else{return;};let mut p:POINT=unsafe{zeroed()};if unsafe{GetCursorPos(&mut p)}==0{return;}
        let at=match s.side{Side::Left=>p.x<=0&&dx<0,Side::Right=>p.x>=w-1&&dx>0};
        if !at||p.y<EDGE_INSET||p.y>=h-EDGE_INSET{self.push=0;return;}
        self.push=self.push.saturating_add(dx.saturating_abs());if self.push<EDGE_PUSH{return;}
        // Do not transfer during a local drag, held modifier, or suppressed key release.
        if !self.swallowed_keys.is_empty()||!self.swallowed_buttons.is_empty()||any_key_down(){self.push=0;return;}
        self.next_id=self.next_id.wrapping_add(1).max(1);let id=self.next_id;let y=normalize(p.y,h);
        if self.send(Packet::Request{id,side:s.side,y}){self.mode=Mode::Pending{id,side:s.side,y,since:Instant::now()};self.bridge.status("Pending","等待對方授權控制");self.push=0;}
    }
    fn packet(&mut self,p:Packet){
        match p{
            Packet::Request{id,side,y}=>{
                let s=self.bridge.snapshot();
                if !matches!(self.mode,Mode::Local)||!s.enabled||!s.live||any_key_down(){let _=self.send(Packet::Stop{id});return;}
                let Some((w,h))=screen()else{let _=self.send(Packet::Stop{id});return;};
                let edge=side.opposite();let x=entry_x(edge,w);let y=denormalize(y,h);
                if !move_cursor(x,y,w,h){self.failure("無法移動被控端游標");return;}
                self.mode=Mode::Inbound{id,edge,x,y};self.push=0;self.bridge.status("Inbound","遠端正在操作本機；Scroll Lock 可中止");
                if !self.send(Packet::Grant{id}){self.failure("控制確認傳送失敗");}
            },
            Packet::Grant{id}=>{if let Mode::Pending{id:n,side,y,..}=self.mode{if id==n{self.mode=Mode::Outbound{id,side,y};self.bridge.status("Outbound","正在控制另一台電腦；Scroll Lock 可切回");}}},
            Packet::Stop{id}=>{if self.mode.id()==Some(id){self.local(false,"已回到本機");}},
            Packet::Event{id,input}=>{if let Mode::Inbound{id:n,edge,x,y}=self.mode{if n==id{self.apply(id,edge,x,y,input);}}}
        }
    }
    fn apply(&mut self,id:u64,edge:Side,x:i32,y:i32,input:Event){
        match input{
            Event::Move{dx,dy}=>{
                let Some((w,h))=screen()else{self.failure("螢幕配置已改變");return;};
                let nx=x.saturating_add(dx);let ny=y.saturating_add(dy).clamp(0,h-1);
                let excess=match edge{Side::Left=>nx.saturating_neg().max(0),Side::Right=>nx.saturating_sub(w-1).max(0)};
                if excess>0{self.push=self.push.saturating_add(excess);}else{self.push=0;}
                if self.push>=EDGE_PUSH&&self.remote_keys.is_empty()&&self.remote_buttons.is_empty(){
                    // The sender restores its own original vertical position on return.
                    self.local(true,"由對方邊緣返回");return;
                }
                let nx=nx.clamp(0,w-1);if !move_cursor(nx,ny,w,h){self.failure("遠端游標注入失敗");return;}
                self.mode=Mode::Inbound{id,edge,x:nx,y:ny};
            },
            Event::Key{key,down}=>{
                if !down&&!self.remote_keys.contains(&key){return;}
                if down{self.remote_keys.insert(key);}
                if !inject_key(key,down){self.failure("鍵盤注入失敗（可能為權限限制）");return;}
                if !down{self.remote_keys.remove(&key);}
            },
            Event::Button{button,down}=>{
                if !down&&!self.remote_buttons.contains(&button){return;}
                if down{self.remote_buttons.insert(button);}
                if !inject_button(button,down){self.failure("滑鼠注入失敗");return;}
                if !down{self.remote_buttons.remove(&button);}
            },
            Event::Wheel{delta,horizontal}=>{if !mouse_input(0,0,delta as u32,if horizontal{MOUSEEVENTF_HWHEEL}else{MOUSEEVENTF_WHEEL}){self.failure("滾輪注入失敗");}}
        }
    }
    fn cleanup(&mut self){
        let mut ok=true;
        for k in std::mem::take(&mut self.release_keys){ok &= inject_key(k,false);}
        for b in std::mem::take(&mut self.release_buttons){ok &= inject_button(b,false);}
        if let Some((side,y))=self.return_at.take(){if let Some((w,h))=screen(){let _=move_cursor(entry_x(side,w),denormalize(y,h),w,h);}}
        if !ok{self.bridge.enable(false);self.bridge.status("Local","部分按鍵釋放失敗，請檢查權限並手動放開相關鍵");}
    }
    fn tick(&mut self){
        let s=self.bridge.snapshot();
        if s.epoch!=self.epoch{self.local(false,"連線已變更，等待套用共享設定");self.epoch=s.epoch;}
        if !s.live&&(self.mode.id().is_some()||s.enabled){self.failure("心跳中斷，已解除控制");}
        else if !s.enabled&&self.mode.id().is_some(){self.local(true,"共享已停用");}
        if screen().is_none()&&s.enabled{self.local(true,"v0.2.0 僅支援單螢幕");self.bridge.enable(false);}
        if let Mode::Pending{since,..}=self.mode{if since.elapsed()>PENDING_LIMIT{self.local(true,"對方未接受控制");}}
        if matches!(self.mode,Mode::Outbound{..})&&self.bridge.visual_expired(){self.local(true,"等待全螢幕畫面逾時，已返回本機");self.bridge.enable(false);}
        self.cleanup();
        for (at,p) in self.bridge.drain(self.epoch){
            if at.elapsed()>=MAX_AGE{self.failure("收到過期的鍵鼠事件");break;}
            if !self.bridge.snapshot().live{break;}
            self.packet(p);self.cleanup();
        }
        self.flush();self.cleanup();
    }
}
fn screen()->Option<(i32,i32)>{unsafe{let w=GetSystemMetrics(SM_CXSCREEN);let h=GetSystemMetrics(SM_CYSCREEN);(GetSystemMetrics(SM_CMONITORS)==1&&w>64&&h>64).then_some((w,h))}}
fn normalize(v:i32,size:i32)->u16{((v.clamp(0,size-1) as i64*65535)/(size-1) as i64) as u16}
fn denormalize(v:u16,size:i32)->i32{((v as i64*(size-1) as i64+32767)/65535) as i32}
fn entry_x(side:Side,w:i32)->i32{match side{Side::Left=>EDGE_INSET,Side::Right=>w-1-EDGE_INSET}}
fn any_key_down()->bool{(1..=254).any(|vk|unsafe{GetAsyncKeyState(vk)}<0)}
fn mouse_input(dx:i32,dy:i32,data:u32,flags:u32)->bool{unsafe{let mut i:INPUT=zeroed();i.r#type=INPUT_MOUSE;i.Anonymous.mi=MOUSEINPUT{dx,dy,mouseData:data,dwFlags:flags,time:0,dwExtraInfo:0};SendInput(1,&i,size_of::<INPUT>() as i32)==1}}
fn move_cursor(x:i32,y:i32,w:i32,h:i32)->bool{
    // Absolute SendInput uses 0..65535; use pixel centers rather than edge rounding.
    let scale=|v:i32,n:i32|(((2*v as i64+1)*65536)/(2*n as i64)).clamp(0,65535) as i32;
    mouse_input(scale(x,w),scale(y,h),0,MOUSEEVENTF_ABSOLUTE|MOUSEEVENTF_MOVE)
}
fn inject_button(button:u8,down:bool)->bool{let (flags,data)=match (button,down){(1,true)=>(MOUSEEVENTF_LEFTDOWN,0),(1,false)=>(MOUSEEVENTF_LEFTUP,0),(2,true)=>(MOUSEEVENTF_RIGHTDOWN,0),(2,false)=>(MOUSEEVENTF_RIGHTUP,0),(3,true)=>(MOUSEEVENTF_MIDDLEDOWN,0),(3,false)=>(MOUSEEVENTF_MIDDLEUP,0),(4|5,true)=>(MOUSEEVENTF_XDOWN,(button-3) as u32),(4|5,false)=>(MOUSEEVENTF_XUP,(button-3) as u32),_=>return false};mouse_input(0,0,data,flags)}
fn inject_key(key:Key,down:bool)->bool{unsafe{let mut i:INPUT=zeroed();i.r#type=INPUT_KEYBOARD;let scan=key.scan!=0&&!matches!(key.vk,0x13|0x2c);let mut flags=if scan{KEYEVENTF_SCANCODE}else{0};if key.extended{flags|=KEYEVENTF_EXTENDEDKEY;}if !down{flags|=KEYEVENTF_KEYUP;}i.Anonymous.ki=KEYBDINPUT{wVk:if scan{0}else{key.vk},wScan:if scan{key.scan}else{0},dwFlags:flags,time:0,dwExtraInfo:0};SendInput(1,&i,size_of::<INPUT>() as i32)==1}}
thread_local!{static ACTOR:RefCell<Option<Actor>>=const{RefCell::new(None)};}
fn with_actor<T>(f:impl FnOnce(&mut Actor)->T)->Option<T>{ACTOR.with(|a|a.try_borrow_mut().ok().and_then(|mut a|a.as_mut().map(f)))}
unsafe extern "system" fn key_hook(code:i32,w:WPARAM,l:LPARAM)->LRESULT{
    if code>=0{let k=&*(l as *const KBDLLHOOKSTRUCT);if k.flags&LLKHF_INJECTED==0{
        let msg=w as u32;if matches!(msg,WM_KEYDOWN|WM_SYSKEYDOWN|WM_KEYUP|WM_SYSKEYUP){let key=Key{vk:k.vkCode as u16,scan:k.scanCode as u16,extended:k.flags&LLKHF_EXTENDED!=0};if with_actor(|a|a.key(key,matches!(msg,WM_KEYDOWN|WM_SYSKEYDOWN))).unwrap_or(false){return 1;}}
    }}CallNextHookEx(null_mut(),code,w,l)
}
unsafe extern "system" fn mouse_hook(code:i32,w:WPARAM,l:LPARAM)->LRESULT{
    if code>=0{let m=&*(l as *const MSLLHOOKSTRUCT);if m.flags&LLMHF_INJECTED==0&&with_actor(|a|a.mouse(w as u32,m.mouseData)).unwrap_or(false){return 1;}}
    CallNextHookEx(null_mut(),code,w,l)
}
unsafe fn raw_input(l:LPARAM){let mut raw:RAWINPUT=zeroed();let mut size=size_of::<RAWINPUT>() as u32;let got=GetRawInputData(l as HRAWINPUT,RID_INPUT,&mut raw as *mut _ as *mut _,&mut size,size_of::<RAWINPUTHEADER>() as u32);if got==u32::MAX||got<size_of::<RAWINPUTHEADER>() as u32||raw.header.dwType!=0{return;}let m=raw.data.mouse;if m.usFlags&1==0&&(m.lLastX!=0||m.lLastY!=0){with_actor(|a|a.raw(m.lLastX,m.lLastY));}}

unsafe fn owns_mouse(window:HWND)->bool{
    let mut count=0u32;
    let sz=size_of::<RAWINPUTDEVICE>() as u32;
    if GetRegisteredRawInputDevices(null_mut(),&mut count,sz)==u32::MAX||count==0||count>128{return false;}
    let mut devices:Vec<RAWINPUTDEVICE>=(0..count).map(|_|zeroed()).collect();
    let got=GetRegisteredRawInputDevices(devices.as_mut_ptr(),&mut count,sz);
    got!=u32::MAX&&devices.iter().take(got as usize).any(|d|d.usUsagePage==1&&d.usUsage==2&&d.hwndTarget==window)
}
pub fn run(bridge:Arc<Bridge>){unsafe{
    let _=SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    let class:Vec<u16>="STATIC\0".encode_utf16().collect();
    let window=CreateWindowExW(0,class.as_ptr(),null(),0,0,0,0,0,HWND_MESSAGE,null_mut(),null_mut(),null());
    if window.is_null(){bridge.available(false,"建立 Raw Input 視窗失敗");return;}
    let device=RAWINPUTDEVICE{usUsagePage:1,usUsage:2,dwFlags:RIDEV_INPUTSINK,hwndTarget:window};
    if RegisterRawInputDevices(&device,1,size_of::<RAWINPUTDEVICE>() as u32)==0{DestroyWindow(window);bridge.available(false,"Raw Input 註冊失敗");return;}
    ACTOR.with(|a|*a.borrow_mut()=Some(Actor::new(bridge.clone())));
    let module=GetModuleHandleW(null());
    let keyboard=SetWindowsHookExW(WH_KEYBOARD_LL,Some(key_hook),module,0);
    let mouse=SetWindowsHookExW(WH_MOUSE_LL,Some(mouse_hook),module,0);
    let timer=SetTimer(null_mut(),0,10,None);
    let mut reason="鍵鼠引擎已停止或初始化失敗";
    if !keyboard.is_null()&&!mouse.is_null()&&timer!=0{
        bridge.available(true,"鍵鼠引擎就緒（兩端需啟用共享）");let mut msg:MSG=zeroed();let mut last=Instant::now();let mut ownership_check=Instant::now();
        while !bridge.shutdown.load(Ordering::Acquire){
            let n=GetMessageW(&mut msg,null_mut(),0,0);if n<=0{break;}
            if msg.message==WM_INPUT{raw_input(msg.lParam);}
            TranslateMessage(&msg);DispatchMessageW(&msg);
            if msg.message==WM_TIMER||last.elapsed()>=FLUSH{with_actor(|a|a.tick());last=Instant::now();}
            // Another component in the same process must not silently steal our raw mouse target.
            if ownership_check.elapsed()>=Duration::from_secs(1){ownership_check=Instant::now();if !owns_mouse(window){reason="Raw Input 註冊被其他視窗取代，請重新啟動";with_actor(|a|a.failure(reason));break;}}
        }
    }
    with_actor(|a|{a.local(true,"鍵鼠引擎停止");a.cleanup();});
    if timer!=0{KillTimer(null_mut(),timer);}if !keyboard.is_null(){UnhookWindowsHookEx(keyboard);}if !mouse.is_null(){UnhookWindowsHookEx(mouse);}DestroyWindow(window);
    ACTOR.with(|a|*a.borrow_mut()=None);bridge.available(false,reason);
}}
#[cfg(test)]mod tests{use super::*;#[test]fn coordinates(){for n in [720,1080,1440,2160]{assert_eq!(denormalize(normalize(0,n),n),0);assert_eq!(denormalize(normalize(n-1,n),n),n-1);assert_eq!(denormalize(normalize(n/2,n),n),n/2);}}}
