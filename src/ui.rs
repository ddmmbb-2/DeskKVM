//! UI only. No network I/O, no credentials shown, input is delegated to the native actor.
use crate::{core::Core, network::Command, resident::{Runtime,Worker}};
use eframe::egui::{self, Color32, RichText};
use std::{path::PathBuf, sync::{Arc,Mutex}, time::Duration};
use tokio::sync::mpsc::UnboundedSender;

pub fn install_font(ctx: &egui::Context) {
    // Use installed fonts only; no redistribution of Windows fonts.
    let base=std::env::var_os("WINDIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows")).join("Fonts");
    for name in ["msjh.ttc","msjh.ttf","msyh.ttc","mingliu.ttc"] {
        if let Ok(bytes)=std::fs::read(base.join(name)) {
            let mut fonts=egui::FontDefinitions::default();
            fonts.font_data.insert("system-cjk".into(),Arc::new(egui::FontData::from_owned(bytes)));
            for family in [egui::FontFamily::Proportional,egui::FontFamily::Monospace] { fonts.families.entry(family).or_default().push("system-cjk".into()); }
            ctx.set_fonts(fonts); break;
        }
    }
}
fn short(id: &str) -> &str { id.get(..12).unwrap_or(id) }
fn tr_stage(s: &str) -> &str { match s { "Connecting"=>"建立連線中", "Verify pairing code"=>"等待配對確認", "Connected"=>"加密連線已建立", _=>s } }
pub struct App {
    core:Option<Arc<Core>>,tx:Option<UnboundedSender<Command>>,path:PathBuf,error:Option<String>,manual:String,remove:Option<(String,String)>,
    input_started:bool,preview:crate::video_ui::Preview,runtime:Arc<Mutex<Runtime>>,worker:Option<Worker>,resident_error:Option<String>,
    #[cfg(windows)] desktop:Option<crate::desktop::Desktop>,
    #[cfg(windows)] startup:Option<crate::desktop::Startup>,
    #[cfg(windows)] startup_error:Option<String>,
    #[cfg(windows)] initial_hide:bool,
}
impl App {
    pub fn new(core:Arc<Core>,tx:UnboundedSender<Command>,path:PathBuf)->Self {
        let rt=Runtime::new(path.clone());let mut preview=crate::video_ui::Preview::default();preview.set_fps(rt.prefs.fps);
        core.input.side(rt.prefs.side);core.input.visual_required(rt.prefs.fullscreen);
        let mut app=Self::failed(String::new());app.core=Some(core);app.tx=Some(tx);app.path=path;app.error=None;app.preview=preview;
        #[cfg(windows)] {app.initial_hide=rt.prefs.start_hidden;match crate::desktop::startup_status(){Ok(v)=>app.startup=Some(v),Err(e)=>app.startup_error=Some(format!("登入啟動讀取失敗：{e:#}"))};}
        app.runtime=Arc::new(Mutex::new(rt));app
    }
    pub fn failed(error:String)->Self {Self{core:None,tx:None,path:PathBuf::new(),error:Some(error),manual:String::new(),remove:None,
        input_started:false,preview:Default::default(),runtime:Arc::new(Mutex::new(Runtime::failed())),worker:None,resident_error:None,
        #[cfg(windows)] desktop:None,#[cfg(windows)] startup:None,#[cfg(windows)] startup_error:None,#[cfg(windows)] initial_hide:false}}
    fn send(&self, cmd:Command) { if self.tx.as_ref().is_some_and(|tx| tx.send(cmd).is_err()) { if let Some(c)=&self.core { c.status("Network worker is unavailable; restart CrossDesk"); } } }
}
impl eframe::App for App {
    fn update(&mut self,ctx:&egui::Context,frame:&mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(150));
        let Some(core)=self.core.clone() else {
            egui::CentralPanel::default().show(ctx,|ui| { ui.heading("CrossDesk v0.6.0"); ui.colored_label(Color32::LIGHT_RED,"啟動失敗 / Startup error"); ui.label(self.error.as_deref().unwrap_or("Unknown error")); ui.label("請確認可寫入的資料夾、UDP 連接埠及是否已有程式執行。"); }); return;
        };
        // Create the tray before registering Raw Input; no second render window.
        // Background worker remains live when eframe stops painting a hidden root.
        let runtime=self.runtime.clone();let mut rt=runtime.lock().unwrap();
        let first=!self.input_started;
        if first {
            self.input_started=true;
            #[cfg(windows)] match crate::desktop::Desktop::new(frame,ctx){Ok(d)=>self.desktop=Some(d),Err(e)=>self.resident_error=Some(format!("系統匣建立失敗：{e:#}"))};
            #[cfg(not(windows))] let _=frame;
            core.input.start();
            if let Some(tx)=self.tx.clone(){match Worker::start(runtime.clone(),core.clone(),tx,
                #[cfg(windows)] self.desktop.as_ref().map(|d|d.window.clone()),
            ){Ok(w)=>self.worker=Some(w),Err(e)=>{self.resident_error=Some(format!("背景工作啟動失敗：{e}"));self.desktop_fallback();}}}
        }
        rt.sync_session(&core);rt.save();
        #[cfg(windows)] if let Some(d)=&self.desktop {
            let w=&d.window;w.apply_focus();
            if w.exiting(){ctx.send_viewport_cmd(egui::ViewportCommand::Close);return;}
            let closing=ctx.input(|i|i.viewport().close_requested());
            let local=core.input.snapshot().mode=="Local";
            let no_view=core.video.snapshot().local.request.is_none();
            // Closing during an active view is not a tray operation: normal exit
            // invokes Drop and releases input. Only idle configuration is parked.
            if closing&&rt.prefs.close_to_tray&&local&&no_view&&core.state.lock().unwrap().prompt.is_none() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);w.park();return;
            }
            if self.initial_hide&&!first {self.initial_hide=false;if local&&no_view&&core.state.lock().unwrap().prompt.is_none(){w.park();return;}}
            if w.parked()&&!w.revealed(){return;}
        }
        if self.preview.show(ctx,&core.video,&core.input){rt.sync_session(&core);rt.save();return;}
        #[cfg(windows)] if let Some(d)=&self.desktop {
            // Wait until egui has processed Fullscreen(false) before hiding;
            // a hidden root may not process queued viewport commands otherwise.
            if d.window.parked()&&d.window.revealed()&&core.input.snapshot().mode=="Local" {
                if ctx.input(|i|i.viewport().fullscreen==Some(true)){ctx.request_repaint();return;}
                d.window.park();return;
            }
        }
        // Snapshot only display fields. Never hold UI locks while sending commands or showing windows.
        let (local_name,local_id,trusted)={ let s=core.store.lock().unwrap(); (s.identity.name.clone(),s.identity.id.clone(),s.trusted.values().map(|t|(t.id.clone(),t.name.clone())).collect::<Vec<_>>()) };
        let (ready,status,peers,session,prompt,scanned)={ let s=core.state.lock().unwrap(); (
            s.ready,s.status.clone(),s.peers.values().map(|p|(p.id.clone(),p.name.clone(),p.addr.to_string())).collect::<Vec<_>>(),
            s.session.as_ref().map(|x|(x.name.clone(),x.address.clone(),x.stage,x.last_ms,x.count,x.min_ms,x.max_ms,x.sum_ms)),
            s.prompt.as_ref().map(|p|(p.name.clone(),p.address.clone(),p.id.clone(),p.code.clone())),s.last_scan.is_some()) };
        let busy=session.is_some();
        egui::TopBottomPanel::top("header").show(ctx,|ui| { ui.add_space(6.); ui.horizontal(|ui| { ui.heading("CrossDesk"); ui.label(RichText::new("v0.6.0").weak()); }); ui.label("區網探索 · 鍵鼠共享 · 剪貼簿 · DXGI/LZ4"); ui.add_space(5.); });
        egui::TopBottomPanel::bottom("status").show(ctx,|ui| { ui.horizontal_wrapped(|ui| { ui.label(if ready {"● 網路已啟動"} else {"○ 網路未就緒"}); ui.separator(); ui.label(&status); }); ui.add_space(3.); });
        egui::CentralPanel::default().show(ctx,|ui| {
            egui::ScrollArea::vertical().show(ui,|ui| {
                ui.label(RichText::new(format!("本機：{local_name}")).strong()); ui.label(format!("裝置識別：{}",short(&local_id)));
                ui.separator();
                ui.horizontal(|ui| { ui.heading("附近電腦"); if ui.add_enabled(ready && !busy,egui::Button::new("重新搜尋")).clicked() {self.send(Command::Scan);} });
                if peers.is_empty() { ui.label(if scanned {"尚未找到其他 CrossDesk 電腦。"} else {"等待區網搜尋…"}); }
                for (id,name,addr) in &peers {
                    let known=trusted.iter().any(|(x,_)| x==id);
                    ui.group(|ui| { ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(name).strong()); ui.label(addr); ui.label(format!("ID {}",short(id)));
                        if known {ui.colored_label(Color32::from_rgb(86,174,130),"已信任");} else {ui.label("未驗證");}
                        if ui.add_enabled(ready && !busy,egui::Button::new(if known {"連線"} else {"配對"})).clicked() {rt.resume();self.send(Command::Connect(id.clone()));}
                    }); });
                }
                ui.horizontal(|ui| { ui.label("手動搜尋 IP"); ui.add(egui::TextEdit::singleline(&mut self.manual).hint_text("192.168.1.100").desired_width(145.)); if ui.add_enabled(ready && !busy,egui::Button::new("搜尋")).clicked() { match self.manual.trim().parse() {Ok(ip)=>self.send(Command::Manual(ip)),Err(_)=>core.status("Invalid IPv4 address")}} });
                ui.separator(); ui.heading("連線與延遲");
                if let Some((name,addr,stage,last,count,min,max,sum))=&session {
                    ui.label(format!("{name} · {addr}")); ui.label(tr_stage(stage));
                    if let (Some(last),Some(min),Some(max))=(last,min,max) { ui.label(RichText::new(format!("{last:.2} ms")).size(29.)); ui.label(format!("平均 {:.2} ms　最低 {min:.2}　最高 {max:.2}　樣本 {count}",sum/(*count as f64))); }
                    ui.small("發起端：應用層往返 RTT；接收端：QUIC 傳輸層 RTT。非鍵鼠延遲。");
                    if ui.button("中斷連線 / Disconnect").clicked(){rt.pause();core.disconnect();}
                } else {ui.label("目前沒有連線。");}
                ui.separator(); ui.heading("鍵鼠共享（單螢幕）");
                let input=core.input.snapshot();
                ui.label(match input.mode {"Pending"=>"等待接管確認","Outbound"=>"正在控制對方","Inbound"=>"對方正在控制本機",_=>"本機模式"});
                ui.small(&input.detail);
                if !input.live{ui.small("下列勾選為已保存偏好，連線認證後才啟用。");}
                if ui.add_enabled(cfg!(windows),egui::Checkbox::new(&mut rt.prefs.input,"啟用鍵鼠共享（雙端皆須勾選）")).changed(){core.input.enable(rt.prefs.input);}
                ui.add_enabled_ui(input.mode=="Local",|ui|{ui.horizontal(|ui|{ui.label("對方位於：");let mut side=rt.prefs.side;let left=ui.radio_value(&mut side,crate::input::Side::Left,"左側").changed();let right=ui.radio_value(&mut side,crate::input::Side::Right,"右側").changed();if left||right{rt.prefs.side=side;core.input.side(side);}});});
                let mut full=rt.prefs.fullscreen;
                if ui.add_enabled(input.mode=="Local",egui::Checkbox::new(&mut full,"穿越時自動全螢幕顯示對方桌面")).changed(){rt.prefs.fullscreen=full;core.input.visual_required(full);}
                if full{ui.small("對方需允許畫面分享；關閉此選項即可使用純鍵鼠共享。");}
                ui.small("往指定邊緣持續推動滑鼠；從對方入口邊緣滑回。Scroll Lock 強制返回並停用本機共享。");
                if input.mode!="Local" && ui.button("立即停止鍵鼠共享").clicked(){rt.prefs.input=false;core.input.enable(false);}
                ui.separator(); ui.heading("剪貼簿與檔案");
                let clip=core.clipboard.snapshot();
                if ui.add_enabled(cfg!(windows),egui::Checkbox::new(&mut rt.prefs.clipboard,"允許雙向剪貼簿同步（包含複製的檔案）")).changed(){core.clipboard.enable(rt.prefs.clipboard);}
                ui.small("兩端都需允許；開啟後，任何程式新寫入的支援格式剪貼簿皆可能傳給對方。請勿複製密碼或機密資料。");
                ui.label(if !clip.live {"未連線"}else if !clip.local {"本機未啟用"}else if !clip.remote {"等待對方啟用"}else{"雙端已啟用"});
                if !clip.send.is_empty(){ui.label(format!("傳送：{}",clip.send));}
                if !clip.recv.is_empty(){ui.label(format!("接收：{}",clip.recv));}
                if clip.local && ui.button("取消傳輸／停止同步").clicked(){rt.prefs.clipboard=false;core.clipboard.enable(false);}
                ui.small("檔案與資料夾 Ctrl+C 後自動傳送；接收完成再 Ctrl+V。尚未完成時不要貼上，以免貼到舊內容。");
                ui.small("每批 8 GiB；快取上限 16 GiB／128 批。成功的快取保留供 Windows 貼上，關閉程式且貼上完成後可手動清理。");
                ui.small(format!("接收快取：{}",core.clipboard.cache.display()));
                ui.separator(); self.preview.settings(ui,&core.video,&mut rt.prefs.video);
                ui.separator(); ui.heading("常駐與自動連線");
                #[cfg(windows)] {
                    ui.add_enabled(self.desktop.is_some(),egui::Checkbox::new(&mut rt.prefs.close_to_tray,"最小化或關閉視窗時縮至系統匣"));
                    ui.add_enabled(self.desktop.is_some(),egui::Checkbox::new(&mut rt.prefs.start_hidden,"啟動後自動縮至系統匣"));
                    let mut startup=self.startup.as_ref()==Some(&crate::desktop::Startup::Current);
                    if ui.checkbox(&mut startup,"登入 Windows 時自動啟動").changed(){self.change_startup(startup);}
                    if self.startup.as_ref()==Some(&crate::desktop::Startup::Other){ui.colored_label(Color32::YELLOW,"啟動項目指向其他路徑；勾選可更新為本 EXE。");if ui.button("移除舊啟動項目").clicked(){self.change_startup(false);}}
                    if let Some(e)=&self.startup_error{ui.colored_label(Color32::LIGHT_RED,e);}
                    ui.horizontal(|ui|{
                        let idle=core.input.snapshot().mode=="Local"&&core.video.snapshot().local.request.is_none()&&prompt.is_none();
                        if ui.add_enabled(self.desktop.is_some()&&idle,egui::Button::new("立即縮至系統匣")).clicked(){if let Some(d)=&self.desktop{d.window.park();}}
                        if ui.button("完全結束程式").clicked(){rt.pause();core.disconnect();if let Some(d)=&self.desktop{d.window.request_exit();}ctx.send_viewport_cmd(egui::ViewportCommand::Close);}
                    });
                }
                if ui.checkbox(&mut rt.prefs.auto_connect,"啟動後自動連線（斷線自動重連）").changed(){if rt.prefs.auto_connect{rt.resume();}else{rt.pause();}}
                let old=rt.prefs.auto_target.clone();
                let selected=old.as_ref().and_then(|id|trusted.iter().find(|(x,_)|x==id)).map(|(id,name)|format!("{name} · {}",short(id))).unwrap_or_else(||"未指定信任裝置".into());
                egui::ComboBox::from_id_salt("auto_target").selected_text(selected).show_ui(ui,|ui|{
                    ui.selectable_value(&mut rt.prefs.auto_target,None,"不指定");
                    for (id,name) in &trusted{ui.selectable_value(&mut rt.prefs.auto_target,Some(id.clone()),format!("{name} · {}",short(id)));}
                });
                if old!=rt.prefs.auto_target{rt.resume();}
                ui.small("僅連已信任裝置；建議主控端開啟自動連線，另一台只開自動啟動。手動中斷暫停本次重連，重開程式恢復。");
                if rt.prefs.auto_connect&&rt.paused{ui.horizontal(|ui|{ui.label("自動重連已暫停");if ui.button("恢復自動連線").clicked(){rt.resume();}});}
                if rt.prefs.auto_connect&&rt.prefs.auto_target.is_none(){ui.label("請指定已信任的裝置。");}
                if let Some(e)=&self.resident_error{ui.colored_label(Color32::LIGHT_RED,e);}
                ui.separator(); ui.heading("信任裝置");
                if trusted.is_empty(){ui.label("尚無已信任的裝置。");}
                for (id,name) in &trusted {ui.horizontal_wrapped(|ui|{ui.label(format!("{name} · {}",short(id))); if ui.add_enabled(!busy,egui::Button::new("移除信任")).clicked(){self.remove=Some((id.clone(),name.clone()));}});}
                ui.separator(); ui.small(format!("資料位置：{}",self.path.display()));
                ui.small("設定會自動保存；只在加密認證成功後套用授權。Scroll Lock 停用共享也會記住。建議兩端皆更新。");
                if let Some(e)=&rt.error{ui.colored_label(Color32::LIGHT_RED,e);}
            });
        });
        rt.prefs.fps=self.preview.fps();rt.save();
        if let Some((name,addr,id,code))=prompt {
            egui::Window::new("配對驗證 / Pairing").collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER,[0.,0.]).show(ctx,|ui| {
                ui.label(format!("{name} · {addr}")); ui.label(format!("ID {}",short(&id)));
                ui.label("請當面核對兩台電腦的六位數驗證碼。"); ui.label(RichText::new(code).size(36.).strong().monospace());
                ui.colored_label(Color32::from_rgb(220,155,65),"只有兩端驗證碼一致才可允許。90 秒後逾時。");
                ui.horizontal(|ui| { if ui.button("拒絕").clicked(){core.approve(false);} if ui.button("驗證碼一致，允許").clicked(){core.approve(true);} });
            });
        }
        if let Some((id,name))=self.remove.clone(){ egui::Window::new("移除信任？").collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER,[0.,0.]).show(ctx,|ui|{ui.label(format!("移除 {name} 的本機授權？另一端也應移除本機，再重新配對。"));ui.horizontal(|ui|{if ui.button("取消").clicked(){self.remove=None;} if ui.button("確認移除").clicked(){if let Err(e)=core.remove(&id){core.status(format!("Remove failed: {e:#}"));}else if rt.prefs.auto_target.as_ref()==Some(&id){rt.prefs.auto_target=None;rt.pause();rt.save();}self.remove=None;}});}); }
    }
}

impl App {
    fn desktop_fallback(&mut self){#[cfg(windows)]{self.desktop=None;self.initial_hide=false;}}
    #[cfg(windows)] fn change_startup(&mut self,on:bool){match crate::desktop::set_startup(on){Ok(v)=>{self.startup=Some(v);self.startup_error=None;},Err(e)=>self.startup_error=Some(format!("登入啟動設定失敗：{e:#}"))}}
}
impl Drop for App {fn drop(&mut self){self.worker.take();if let Some(c)=&self.core{c.disconnect();c.input.stop();}}}
