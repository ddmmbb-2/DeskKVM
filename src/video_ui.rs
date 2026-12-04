//! AI maintenance: root viewport only. No new native window or Raw Input registration.
//! Automatic full screen is scoped to the authenticated OUTBOUND control attempt;
//! the native actor owns input. A fresh frame and confirmed fullscreen are required
//! before releasing the local-only input gate. Leaving control always stops auto view.
use crate::{input,video::{Bridge,Snapshot}};
use eframe::egui::{self,Color32,TextureHandle,TextureOptions,ViewportCommand,WindowLevel};
use std::time::{Duration,Instant};

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
struct Attempt{epoch:u64,generation:u64}
impl Attempt{fn from(s:&input::Snapshot)->Self{Self{epoch:s.epoch,generation:s.generation}}}
pub struct Preview{
    fps:u8,open:bool,request:Option<u64>,pixel_seq:u64,texture:Option<TextureHandle>,
    fullscreen:bool,auto:Option<Attempt>,painted_full:bool,entered:Option<Instant>,
    previous_foreground:Option<usize>,restore_foreground:Option<usize>,notice:String,
}
impl Default for Preview{fn default()->Self{Self{fps:crate::video::DEFAULT_FPS,open:false,request:None,pixel_seq:0,texture:None,fullscreen:false,auto:None,painted_full:false,entered:None,previous_foreground:None,restore_foreground:None,notice:String::new()}}}
#[cfg(windows)]fn foreground()->Option<usize>{let h=unsafe{windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow()};(!h.is_null()).then_some(h as usize)}
#[cfg(not(windows))]fn foreground()->Option<usize>{None}
#[cfg(windows)]fn restore_foreground(h:usize){use windows_sys::Win32::UI::WindowsAndMessaging::{IsWindow,SetForegroundWindow};unsafe{let h=h as windows_sys::Win32::Foundation::HWND;if IsWindow(h)!=0{let _=SetForegroundWindow(h);}}}
#[cfg(not(windows))]fn restore_foreground(_:usize){}
impl Preview{
    pub fn fps(&self)->u8{self.fps}
    pub fn set_fps(&mut self,fps:u8){self.fps=fps;}
    fn clear(&mut self){self.texture=None;self.pixel_seq=0;self.painted_full=false;}
    fn enter_full(&mut self,ctx:&egui::Context){
        if self.fullscreen{return;}
        self.previous_foreground=foreground();self.restore_foreground=None;
        self.fullscreen=true;self.entered=Some(Instant::now());self.painted_full=false;
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(ViewportCommand::WindowLevel(WindowLevel::AlwaysOnTop));
        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(true));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        ctx.request_repaint();
    }
    fn leave_full(&mut self,ctx:&egui::Context){
        if !self.fullscreen{return;}
        self.fullscreen=false;self.entered=None;self.painted_full=false;
        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false));
        ctx.send_viewport_cmd(ViewportCommand::WindowLevel(WindowLevel::Normal));
        ctx.send_viewport_cmd(ViewportCommand::CursorVisible(true));
        ctx.set_cursor_icon(egui::CursorIcon::Default);
        self.restore_foreground=self.previous_foreground.take();ctx.request_repaint();
    }
    fn stop(&mut self,ctx:&egui::Context,b:&Bridge){b.stop_view();self.open=false;self.auto=None;self.request=None;self.clear();self.leave_full(ctx);}
    fn fail_auto(&mut self,ctx:&egui::Context,b:&Bridge,input:&input::Bridge,reason:&str){
        // Stop forwarding first, then close the view. Actor releases all remote keys.
        input.enable(false);self.notice=reason.to_owned();self.stop(ctx,b);
    }
    pub fn settings(&mut self,ui:&mut egui::Ui,b:&Bridge,desired:&mut bool){
        ui.heading("遠端畫面 · DXGI / LZ4");let s=b.snapshot();let mut allow=*desired;
        if ui.add_enabled(cfg!(windows),egui::Checkbox::new(&mut allow,"允許對方觀看本機桌面")).changed(){*desired=allow;b.allow(allow);}
        ui.small("獨立授權：開啟後僅在對方要求觀看時擷取主螢幕。畫面可能包含機密資料，請隨時停止分享。");
        if !self.notice.is_empty(){ui.colored_label(Color32::LIGHT_RED,&self.notice);}
        if !s.send.is_empty(){ui.label(format!("分享：{}",s.send));}if !s.recv.is_empty(){ui.label(format!("接收：{}",s.recv));}
        ui.horizontal(|ui|{ui.label("更新率上限");ui.add_enabled_ui(s.local.request.is_none(),|ui|{for fps in crate::video::FPS_OPTIONS{ui.radio_value(&mut self.fps,fps,format!("{fps} FPS"));}});});
        ui.small("原始解析度（最高約 4K），LZ4 無損差分；預設 60 FPS。桌面靜止時 FPS 降至 0 屬正常。");
        let can=s.live&&s.peer.allow&&cfg!(windows);
        ui.horizontal(|ui|{
            if s.local.request.is_none(){
                if ui.add_enabled(can,egui::Button::new("觀看對方桌面")).clicked(){b.view(self.fps);self.open=true;self.notice.clear();}
                if ui.add_enabled(can,egui::Button::new("全螢幕觀看")).clicked(){b.view(self.fps);self.open=true;self.notice.clear();self.enter_full(ui.ctx());}
            }else if ui.button("停止觀看").clicked(){self.stop(ui.ctx(),b);}
        });
        ui.small("自動 KVM：先雙端啟用鍵鼠共享及畫面授權，再將滑鼠推出設定的邊緣。手動全螢幕觀看按 Esc 返回。");
        if !s.peer.allow{ui.small("對方尚未允許觀看。");}
    }
    pub fn show(&mut self,ctx:&egui::Context,b:&Bridge,input:&input::Bridge)->bool{
        let i=input.snapshot();let native_full=ctx.input(|x|x.viewport().fullscreen==Some(true));
        if !self.fullscreen&&!native_full{if let Some(h)=self.restore_foreground.take(){restore_foreground(h);}}
        if i.enabled&&i.visual_required{ctx.request_repaint_after(Duration::from_millis(32));}
        let want_auto=i.enabled&&i.live&&i.visual_required&&i.mode=="Outbound";
        // The same attempt may be redrawn many times; no repeated requests.
        if let Some(a)=self.auto{
            if !want_auto||a!=Attempt::from(&i){if !i.live||!i.enabled{self.notice=format!("已返回本機：{}",i.detail);}self.stop(ctx,b);return false;}
        }else if want_auto{
            let s=b.snapshot();
            if !s.live||!s.peer.allow{self.fail_auto(ctx,b,input,"對方尚未允許畫面分享，已返回本機；請先啟用分享或改用純鍵鼠模式。");return false;}
            self.auto=Some(Attempt::from(&i));self.notice.clear();self.open=true;self.painted_full=false;
            // Reuse a currently authorized manual view, otherwise request a baseline.
            if s.local.request.is_none(){b.view(self.fps);}
            self.enter_full(ctx);
        }
        let s=b.snapshot();let id=s.local.request.map(|r|r.id);
        if self.request!=id{
            // Once input is active, never continue blindly across a lost baseline.
            if self.auto.is_some()&&i.visual_ready{self.fail_auto(ctx,b,input,"遠端畫面已中斷或失步，已解除控制。");return false;}
            self.request=id;self.clear();
        }
        if !self.open{return false;}
        if !s.live||!s.peer.allow||id.is_none(){
            if self.auto.is_some(){self.fail_auto(ctx,b,input,&format!("遠端畫面停止：{}；已返回本機。",s.recv));}
            else{self.notice=s.recv.clone();self.stop(ctx,b);}return false;
        }
        if self.fullscreen&&self.auto.is_none()&&ctx.input(|x|x.key_pressed(egui::Key::Escape)){
            self.stop(ctx,b);return false;
        }
        if self.fullscreen&&!native_full&&(i.visual_ready||self.entered.is_some_and(|t|t.elapsed()>Duration::from_secs(3))){
            if self.auto.is_some(){self.fail_auto(ctx,b,input,"無法進入或已離開全螢幕，已解除控制。");}else{self.notice="無法進入或已離開全螢幕。".into();self.stop(ctx,b);}return false;
        }
        ctx.request_repaint_after(Duration::from_millis(11));
        // Only a previously painted full-screen baseline can unlock input.
        if let Some(a)=self.auto{if native_full&&self.painted_full&&self.texture.is_some()&&!i.visual_ready{let _=input.visual_ready(a.epoch,a.generation);}}
        if let Some((seq,image))=b.image_after(self.pixel_seq){self.pixel_seq=seq;if let Some(t)=&mut self.texture{t.set(image,TextureOptions::NEAREST);}else{self.texture=Some(ctx.load_texture("remote-desktop",image,TextureOptions::NEAREST));}}
        if !self.fullscreen{
            let mut stop=false;let mut full=false;
            egui::TopBottomPanel::top("preview_tools").show(ctx,|ui|{ui.horizontal_wrapped(|ui|{
                stop=ui.button("停止觀看／返回設定").clicked();full=ui.button("全螢幕").clicked();
                if s.local.allow&&ui.button("停止本機畫面分享").clicked(){b.allow(false);}
                ui.small("Scroll Lock：緊急解除鍵鼠共享");
                ui.label(format!("{} × {} · {:.1} 更新/s · {:.2} Mbps",s.size[0],s.size[1],s.fps,s.mbps));
                if let Some(age)=s.age{ui.small(format!("最近更新 {:.0} ms 前（非端到端延遲）",age.as_secs_f64()*1000.));}
            });});
            if stop{self.stop(ctx,b);return false;}if full{self.enter_full(ctx);}
        }
        if self.auto.is_some(){ctx.set_cursor_icon(egui::CursorIcon::None);ctx.send_viewport_cmd(ViewportCommand::CursorVisible(false));}
        let panel=egui::CentralPanel::default();
        let panel=if self.fullscreen{panel.frame(egui::Frame::NONE.fill(Color32::BLACK))}else{panel};
        panel.show(ctx,|ui|self.paint(ui,&s));
        self.painted_full=self.fullscreen&&native_full&&self.texture.is_some();true
    }
    fn paint(&self,ui:&mut egui::Ui,s:&Snapshot){
        if let Some(tex)=&self.texture{let available=ui.available_size();let [w,h]=tex.size();let native=egui::vec2(w as f32,h as f32);let scale=(available.x/native.x).min(available.y/native.y).max(0.01);let display=native*scale;
            let rect=egui::Rect::from_center_size(ui.available_rect_before_wrap().center(),display);
            ui.painter().image(tex.id(),rect,egui::Rect::from_min_max(egui::pos2(0.,0.),egui::pos2(1.,1.)),Color32::WHITE);
            if let Some([x,y])=s.cursor{if s.size[0]>0&&s.size[1]>0{let p=rect.min+egui::vec2(x as f32/s.size[0] as f32*rect.width(),y as f32/s.size[1] as f32*rect.height());ui.painter().circle_filled(p,4.,Color32::WHITE);ui.painter().circle_stroke(p,5.,egui::Stroke::new(1.5,Color32::BLACK));}}
        }else{ui.centered_and_justified(|ui|{ui.colored_label(Color32::WHITE,format!("{}\n{}",s.recv,if self.auto.is_some(){"Scroll Lock：立即返回本機"}else{"Esc：返回設定"}));});}
    }
}
