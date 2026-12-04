#![cfg_attr(all(target_os="windows", not(debug_assertions)), windows_subsystem="windows")]
//! AI MAINTENANCE: read README.md and AGENTS.md before editing.
//! UI -> network commands -> transport -> authenticated session. Discovery is not trust.
mod protocol;
mod store;
mod preferences;
mod resident;
#[cfg(windows)] mod desktop;
mod core;
mod discovery;
mod transport;
mod network;
mod ui;
mod input;
mod clipboard;
mod clipboard_wire;
mod video;
mod video_ui;
mod video_wire;
#[cfg(windows)] mod video_windows;
#[cfg(windows)] mod clipboard_windows;
#[cfg(windows)] mod input_windows;

use anyhow::{Context, Result};
use std::{net::{Ipv4Addr, SocketAddrV4, UdpSocket}, sync::Arc};

fn setup() -> Result<(Arc<core::Core>,tokio::sync::mpsc::UnboundedSender<network::Command>,std::path::PathBuf)> {
    // Bind first: a second instance must not overwrite the portable identity.
    let socket=UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED,protocol::DISCOVERY_PORT)).context("Bind discovery UDP 55668 (another instance may be open)")?;
    socket.set_nonblocking(true)?; socket.set_broadcast(true)?;
    let path=std::env::current_exe()?.parent().context("Executable has no parent")?.join("CrossDesk-data");
    let core=core::Core::new(store::Store::open(path.clone()).context("Open portable data directory; use a writable folder")?);
    let tx=network::start(core.clone(),socket)?;
    Ok((core,tx,path))
}
fn main() -> eframe::Result<()> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let options=eframe::NativeOptions { viewport: eframe::egui::ViewportBuilder::default().with_inner_size([690.,570.]).with_min_inner_size([510.,420.]), ..Default::default() };
    let app=match setup() { Ok((core,tx,path))=>ui::App::new(core,tx,path), Err(e)=>ui::App::failed(format!("{e:#}")) };
    eframe::run_native("CrossDesk v0.6.0",options,Box::new(move |cc| { ui::install_font(&cc.egui_ctx); Ok(Box::new(app)) }))
}
