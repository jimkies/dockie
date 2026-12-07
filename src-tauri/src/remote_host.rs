//! Dockie's side of Dockie Remote around the server in remote.rs: the saved on/off switch and pairing
//! token, the PC's addresses, the pairing QR code, Bonjour, the share capture loop and the Remote tab.
use crate::app::{AppCtx, is_alive};
use crate::logfile::log;
use crate::remote::{self, Hub, Kind, Server, Share};
use crate::{bonjour, dpapi, preview, procs};
use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, UdpSocket};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

/// Width of the grid previews sent to the phone (two columns on a 3x iPhone screen).
const PHONE_PREVIEW_W: u32 = 480;
/// Width of share frames; 1280 keeps a 1080p window sharp on a phone without huge frames.
const SHARE_W: u32 = 1280;
const SHARE_FPS: u64 = 15;

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Saved {
  enabled: bool,
  /// The pairing token, encrypted to the Windows account like the sign-ins.
  token_dpapi: String,
}

pub struct Remote {
  pub hub: Arc<Hub>,
  server: Server,
  path: PathBuf,
  saved: Mutex<Saved>,
  ad: Mutex<Option<bonjour::Ad>>,
  error: Mutex<Option<String>>,
}

#[derive(Serialize)]
pub struct Status {
  pub enabled: bool,
  pub listening: bool,
  pub error: Option<String>,
  pub pc_name: String,
  pub host: Option<String>,
  /// false when the PC's address is outside the ranges the phone may connect to
  pub host_ok: bool,
  pub away: Option<String>,
  pub port: u16,
  pub token: String,
  /// The pairing QR code as an SVG data URL, while Remote is on and an address is known.
  pub qr: Option<String>,
  pub phones: usize,
}

pub fn pc_name() -> String {
  std::env::var("COMPUTERNAME").ok().filter(|n| !n.is_empty()).unwrap_or_else(|| "Dockie PC".into())
}

/// The address the PC uses to reach `probe`. A UDP connect sends nothing; it only picks a route.
fn route_to(probe: (Ipv4Addr, u16)) -> Option<Ipv4Addr> {
  let s = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
  s.connect(probe).ok()?;
  match s.local_addr().ok()?.ip() {
    std::net::IpAddr::V4(ip) if !ip.is_unspecified() && !ip.is_loopback() => Some(ip),
    _ => None,
  }
}

/// The home network address: the one on the default route.
pub fn lan_ip() -> Option<Ipv4Addr> {
  route_to((Ipv4Addr::new(192, 168, 0, 1), 9)).filter(|ip| !remote::is_tailscale(*ip)).or_else(|| route_to((Ipv4Addr::new(8, 8, 8, 8), 53)))
}

/// The Tailscale address, if Tailscale is running: its DNS address only routes through the tunnel.
pub fn tailscale_ip() -> Option<Ipv4Addr> {
  route_to((Ipv4Addr::new(100, 100, 100, 100), 53)).filter(|ip| remote::is_tailscale(*ip))
}

impl Remote {
  pub fn new(dir: &std::path::Path) -> Remote {
    let path = dir.join("remote.json");
    let mut saved: Saved = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let token = match dpapi::unprotect(&saved.token_dpapi) {
      Ok(t) if !t.is_empty() => t,
      _ => {
        let t = remote::new_token();
        saved.token_dpapi = dpapi::protect(&t).unwrap_or_default();
        t
      }
    };
    let r = Remote { hub: Hub::new(token, pc_name()), server: Server::default(), path, saved: Mutex::new(saved), ad: Mutex::new(None), error: Mutex::new(None) };
    let _ = r.save();
    r
  }

  fn save(&self) -> anyhow::Result<()> {
    let s = self.saved.lock().unwrap();
    Ok(crate::store::write_atomic(&self.path, &serde_json::to_vec_pretty(&*s)?)?)
  }

  pub fn enabled(&self) -> bool {
    self.saved.lock().unwrap().enabled
  }

  /// Starts or stops the server and its Bonjour record to match the saved switch.
  pub fn apply(&self) {
    if self.enabled() {
      match self.server.start(self.hub.clone(), remote::PORT) {
        Ok(()) => {
          *self.error.lock().unwrap() = None;
          let mut ad = self.ad.lock().unwrap();
          if ad.is_none() {
            *ad = bonjour::register(&self.hub.pc_name(), lan_ip(), remote::PORT).ok();
          }
        }
        Err(e) => *self.error.lock().unwrap() = Some(e),
      }
    } else {
      *self.ad.lock().unwrap() = None;
      self.server.stop(&self.hub);
      *self.error.lock().unwrap() = None;
    }
  }

  pub fn set_enabled(&self, on: bool) -> Result<(), String> {
    self.saved.lock().unwrap().enabled = on;
    self.save().map_err(|e| e.to_string())?;
    log(format!("remote: turned {}", if on { "on" } else { "off" }));
    self.apply();
    match self.error.lock().unwrap().clone() {
      Some(e) => Err(e),
      None => Ok(()),
    }
  }

  /// A new token; every paired phone is disconnected and has to scan the new code.
  pub fn reset_pairing(&self) -> Result<(), String> {
    let t = remote::new_token();
    self.saved.lock().unwrap().token_dpapi = dpapi::protect(&t).map_err(|e| e.to_string())?;
    self.save().map_err(|e| e.to_string())?;
    self.hub.reset_token(t);
    log("remote: pairing reset");
    Ok(())
  }

  pub fn status(&self) -> Status {
    let host = lan_ip();
    let token = self.hub.token();
    let listening = self.server.running();
    let qr = host.filter(|_| listening).and_then(|h| remote::pairing_qr(&remote::pairing_payload(&h.to_string(), remote::PORT, &token, &self.hub.pc_name())));
    Status {
      enabled: self.enabled(),
      listening,
      error: self.error.lock().unwrap().clone(),
      pc_name: self.hub.pc_name(),
      host_ok: host.is_some_and(remote::phone_can_reach),
      host: host.map(|h| h.to_string()),
      away: tailscale_ip().map(|h| h.to_string()),
      port: remote::PORT,
      token,
      qr,
      phones: self.hub.paired_count(),
    }
  }

  pub fn stop(&self) {
    *self.ad.lock().unwrap() = None;
    self.server.stop(&self.hub);
  }
}

/// Wires the hub to the app and starts Remote if it was left on.
pub fn start(app: &AppHandle) {
  let ctx = app.state::<AppCtx>();
  let h = app.clone();
  ctx.remote.hub.on_share(move |s| {
    let h = h.clone();
    std::thread::spawn(move || share_loop(&h, s));
  });
  let h = app.clone();
  ctx.remote.hub.on_clients(move |n| {
    let _ = h.emit("remote", serde_json::json!({ "phones": n }));
  });
  ctx.remote.apply();
}

fn window_of(app: &AppHandle, user_id: u64) -> Option<isize> {
  let ctx = app.state::<AppCtx>();
  let procs = procs::roblox_processes();
  let pids: Vec<u32> = ctx.state.lock().unwrap().launched.iter().filter(|l| l.user_id == user_id && is_alive(l, &procs)).map(|l| l.pid).collect();
  procs::main_window(&pids).map(|(_, h)| h)
}

fn show_no_activate(hwnd: isize, minimize: bool) {
  use windows::Win32::Foundation::HWND;
  use windows::Win32::UI::WindowsAndMessaging::{SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, ShowWindow};
  let _ = unsafe { ShowWindow(HWND(hwnd as *mut _), if minimize { SW_SHOWMINNOACTIVE } else { SW_SHOWNOACTIVATE }) };
}

fn is_foreground(hwnd: isize) -> bool {
  use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
  unsafe { GetForegroundWindow() }.0 as isize == hwnd
}

/// Streams one window to the phone that asked, up to 15 times a second, until the share ends. A
/// minimized window can't be captured, so it is restored without taking focus, and minimized again
/// afterwards unless someone at the PC has started using it.
fn share_loop(app: &AppHandle, s: Share) {
  let hub = app.state::<AppCtx>().remote.hub.clone();
  let mut hwnd: Option<isize> = None;
  let mut found_at = Instant::now() - Duration::from_secs(10);
  let mut restored: Option<isize> = None;
  let frame_every = Duration::from_millis(1000 / SHARE_FPS);
  while hub.share_live(s.seq) {
    let started = Instant::now();
    // the window can change on a rejoin; look again once a second
    if found_at.elapsed() >= Duration::from_secs(1) {
      hwnd = window_of(app, s.user_id);
      found_at = Instant::now();
    }
    let Some(h) = hwnd else {
      std::thread::sleep(Duration::from_millis(200));
      continue;
    };
    if procs::is_minimized(h) {
      show_no_activate(h, false);
      restored = Some(h);
      std::thread::sleep(Duration::from_millis(150)); // let it draw once
      continue;
    }
    match preview::capture(h).and_then(|img| preview::jpeg_b64(&img, SHARE_W, 70)) {
      Ok(b64) => hub.frame(s.user_id, Kind::Share, b64),
      Err(_) => std::thread::sleep(Duration::from_millis(100)),
    }
    if let Some(rest) = frame_every.checked_sub(started.elapsed()) {
      std::thread::sleep(rest);
    }
  }
  if let Some(h) = restored
    && hwnd == Some(h)
    && !procs::is_minimized(h)
    && !is_foreground(h)
  {
    show_no_activate(h, true);
  }
}

/// A phone-sized preview of a frame the ticker already captured.
pub fn phone_preview(hub: &Hub, user_id: u64, img: &image::RgbImage) {
  if let Ok(b64) = preview::jpeg_b64(img, PHONE_PREVIEW_W, 70) {
    hub.frame(user_id, Kind::Preview, b64);
  }
}

