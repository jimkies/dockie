//! Dockie Remote's phone server: protocol v1 over WebSocket on port 47821, path /v1.
//! The spec is docs/design.md in jimkies/Dockie-Remote. This file has no Windows or Tauri code, so its
//! tests run anywhere; capture, Bonjour and the UI glue live in remote_host.rs.
use crate::logfile::log;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::io::ErrorKind;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tungstenite::Message;

pub const PORT: u16 = 47821;
pub const PATH: &str = "/v1";
pub const VERSION: u64 = 1;
pub const BAD_TOKEN: u16 = 4001;
/// A share stops by itself after this long.
pub const SHARE_FOR: Duration = Duration::from_secs(5 * 60);
const HELLO_WITHIN: Duration = Duration::from_secs(10);
/// The phone pings every 15 s; three missed pings and the socket is dead.
const IDLE_LIMIT: Duration = Duration::from_secs(45);
const MAX_CLIENTS: usize = 8;
const MAX_IN: usize = 4096;
const MAX_CONTROL: usize = 256;
const POLL: Duration = Duration::from_millis(20);

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum State {
  Live,
  Minimized,
  Sharing,
  Offline,
}

/// What the ticker knows about one account each second.
#[derive(Clone, Debug, PartialEq)]
pub struct AccountIn {
  pub user_id: u64,
  pub username: String,
  pub display_name: String,
  /// Live, Minimized or Offline; Sharing comes from the hub.
  pub window: State,
}

/// One account's line for the phone, from what the ticker saw this second.
pub fn account_in(user_id: u64, username: &str, display_name: &str, window: Option<bool>) -> AccountIn {
  AccountIn {
    user_id,
    username: username.into(),
    display_name: display_name.into(),
    window: match window {
      None => State::Offline,
      Some(true) => State::Minimized,
      Some(false) => State::Live,
    },
  }
}

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AccountOut {
  pub id: String,
  pub username: String,
  pub display_name: String,
  pub state: State,
  pub snapshot_at: Option<u64>,
  pub share_ends_at: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
  Preview,
  Snapshot,
  Share,
}

impl Kind {
  fn name(self) -> &'static str {
    match self {
      Kind::Preview => "preview",
      Kind::Snapshot => "snapshot",
      Kind::Share => "share",
    }
  }
}

/// A message from the phone. Anything else is ignored.
#[derive(Debug, PartialEq)]
pub enum ClientMsg {
  Hello { token: String, v: u64 },
  Share(String),
  StopShare(String),
  Ping,
  Other,
}

/// None for text that isn't a JSON object with a string `type`, or a known type missing a field.
pub fn parse(text: &str) -> Option<ClientMsg> {
  let v: Value = serde_json::from_str(text).ok()?;
  let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
  Some(match v.get("type")?.as_str()? {
    "hello" => ClientMsg::Hello { token: s("token")?, v: v.get("v").and_then(Value::as_u64).unwrap_or(VERSION) },
    "share" => ClientMsg::Share(s("id")?),
    "stopShare" => ClientMsg::StopShare(s("id")?),
    "ping" => ClientMsg::Ping,
    _ => ClientMsg::Other,
  })
}

pub fn welcome(pc_name: &str) -> String {
  json!({ "type": "welcome", "pcName": pc_name }).to_string()
}
pub fn accounts_msg(list: &[AccountOut]) -> String {
  json!({ "type": "accounts", "accounts": list }).to_string()
}
pub fn frame_msg(user_id: u64, kind: Kind, at: u64, jpeg_b64: &str) -> String {
  json!({ "type": "frame", "id": user_id.to_string(), "kind": kind.name(), "at": at, "jpeg": jpeg_b64 }).to_string()
}
pub fn warning_msg(code: &str, message: &str) -> String {
  json!({ "type": "warning", "code": code, "message": message }).to_string()
}
pub fn error_msg(id: Option<&str>, message: &str) -> String {
  json!({ "type": "error", "id": id, "message": message }).to_string()
}
pub const PONG: &str = r#"{"type":"pong"}"#;
pub const DISPLAY_OFF: &str = "The PC's display is off or asleep, so Dockie can't capture windows. Wake the PC to see them again.";

/// The JSON in the pairing QR code.
pub fn pairing_payload(host: &str, port: u16, token: &str, name: &str) -> String {
  json!({ "v": VERSION, "host": host, "port": port, "token": token, "name": name }).to_string()
}

/// 24 random bytes as unpadded base64url: 32 characters, safe in JSON, a QR code and a paste field.
pub fn new_token() -> String {
  use base64::Engine;
  let mut b = [0u8; 24];
  getrandom::fill(&mut b).expect("the OS random source failed");
  base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

/// Compares every byte, so how long a check takes says nothing about how much of the token matched.
fn same(a: &str, b: &str) -> bool {
  a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// IPv4 ranges Dockie Remote may connect to (its ATS exceptions): 10/8, 172.16/12, 192.168/16, 100.64/10.
pub fn phone_can_reach(ip: std::net::Ipv4Addr) -> bool {
  let o = ip.octets();
  matches!(o, [10, ..] | [192, 168, ..]) || (o[0] == 172 && (16..=31).contains(&o[1])) || (o[0] == 100 && (64..=127).contains(&o[1]))
}
pub fn is_tailscale(ip: std::net::Ipv4Addr) -> bool {
  let o = ip.octets();
  o[0] == 100 && (64..=127).contains(&o[1])
}

/// Capture failures in a row, on windows that did draw before, before phones hear the display is off.
const DISPLAY_OFF_AFTER: u32 = 5;

/// The ticker's per-second phone work: tracks which windows have drawn, to guess when the display is off.
#[derive(Default)]
pub struct Watch {
  drew: std::collections::HashSet<u32>,
  misses: u32,
}

impl Watch {
  /// `captures`: (pid, captured ok) for every non-minimized window this tick.
  pub fn display_off(&mut self, captures: &[(u32, bool)]) -> bool {
    // a window that was minimized or closed has to draw again before it counts
    self.drew.retain(|p| captures.iter().any(|(q, _)| q == p));
    let known: Vec<bool> = captures.iter().filter(|(p, _)| self.drew.contains(p)).map(|(_, ok)| *ok).collect();
    for (p, ok) in captures {
      if *ok {
        self.drew.insert(*p);
      }
    }
    // any window drawing means the display is on; no window that drew before means nothing to judge
    if captures.iter().any(|(_, ok)| *ok) || known.is_empty() {
      self.misses = 0;
    } else {
      self.misses += 1;
    }
    self.misses >= DISPLAY_OFF_AFTER
  }
}

/// The pairing QR code as an SVG data URL.
pub fn pairing_qr(payload: &str) -> Option<String> {
  use base64::Engine;
  use qrcode::render::svg;
  let code = qrcode::QrCode::with_error_correction_level(payload, qrcode::EcLevel::M).ok()?;
  // black on white with the quiet zone: what phone cameras read best, whatever the app's theme
  let svg = code.render::<svg::Color>().min_dimensions(240, 240).dark_color(svg::Color("#000000")).light_color(svg::Color("#ffffff")).quiet_zone(true).build();
  Some(format!("data:image/svg+xml;base64,{}", base64::engine::general_purpose::STANDARD.encode(svg)))
}

// ---------------------------------------------------------------- outbox

/// What waits to go out on one socket. Control messages keep their order; frames keep only the newest
/// per account, so a slow phone skips frames instead of falling behind.
#[derive(Default)]
struct OutQ {
  control: VecDeque<String>,
  frames: HashMap<u64, String>,
  close: Option<(u16, &'static str)>,
  overflow: bool,
}

#[derive(Default)]
struct Outbox(Mutex<OutQ>);

impl Outbox {
  fn push(&self, m: String) {
    let mut q = self.0.lock().unwrap();
    if q.control.len() >= MAX_CONTROL {
      q.overflow = true; // the phone stopped reading; drop it rather than grow forever
    } else {
      q.control.push_back(m);
    }
  }
  fn frame(&self, user_id: u64, m: String) {
    self.0.lock().unwrap().frames.insert(user_id, m);
  }
  fn close(&self, code: u16, reason: &'static str) {
    self.0.lock().unwrap().close.get_or_insert((code, reason));
  }
  fn take(&self) -> (Vec<String>, Option<(u16, &'static str)>, bool) {
    let mut q = self.0.lock().unwrap();
    let mut out: Vec<String> = q.control.drain(..).collect();
    out.extend(q.frames.drain().map(|(_, m)| m));
    (out, q.close, q.overflow)
  }
}

// ---------------------------------------------------------------- hub

struct Client {
  out: Arc<Outbox>,
  authed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Share {
  pub client: u64,
  pub user_id: u64,
  pub ends_at: u64,
  /// Bumped for every share, so a capture loop can tell its share from a newer one.
  pub seq: u64,
}

#[derive(Default)]
struct HubState {
  clients: HashMap<u64, Client>,
  windows: Vec<AccountIn>,
  share: Option<Share>,
  /// Newest frame per account: (taken at, base64 JPEG). Sent to a phone right after welcome.
  last: HashMap<u64, (u64, String)>,
  /// The list the phones have now, so an unchanged one isn't sent again.
  sent: Option<Vec<AccountOut>>,
  display_off: bool,
  seq: u64,
}

type OnShare = Box<dyn Fn(Share) + Send + Sync>;
type OnClients = Box<dyn Fn(usize) + Send + Sync>;

/// Everything the phones share: who is connected, the account list, the one running share.
pub struct Hub {
  st: Mutex<HubState>,
  token: Mutex<String>,
  pc_name: Mutex<String>,
  on_share: Mutex<Option<OnShare>>,
  on_clients: Mutex<Option<OnClients>>,
  next_id: AtomicU64,
  now: fn() -> u64,
}

pub fn now_ms() -> u64 {
  std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

impl Hub {
  pub fn new(token: String, pc_name: String) -> Arc<Hub> {
    Hub::with_clock(token, pc_name, now_ms)
  }

  pub fn with_clock(token: String, pc_name: String, now: fn() -> u64) -> Arc<Hub> {
    Arc::new(Hub {
      st: Default::default(),
      token: Mutex::new(token),
      pc_name: Mutex::new(pc_name),
      on_share: Mutex::new(None),
      on_clients: Mutex::new(None),
      next_id: AtomicU64::new(1),
      now,
    })
  }

  /// Called with each new share, to start capturing its window.
  pub fn on_share(&self, f: impl Fn(Share) + Send + Sync + 'static) {
    *self.on_share.lock().unwrap() = Some(Box::new(f));
  }
  /// Called with the number of paired phones whenever it changes.
  pub fn on_clients(&self, f: impl Fn(usize) + Send + Sync + 'static) {
    *self.on_clients.lock().unwrap() = Some(Box::new(f));
  }

  pub fn token(&self) -> String {
    self.token.lock().unwrap().clone()
  }
  pub fn pc_name(&self) -> String {
    self.pc_name.lock().unwrap().clone()
  }

  /// New pairing: every phone using the old token is closed with 4001 and must pair again.
  pub fn reset_token(&self, token: String) {
    *self.token.lock().unwrap() = token;
    self.kick_all(BAD_TOKEN, "pairing reset");
  }

  /// Closes every phone, e.g. when Remote is turned off.
  pub fn kick_all(&self, code: u16, reason: &'static str) {
    let st = self.st.lock().unwrap();
    for c in st.clients.values() {
      c.out.close(code, reason);
    }
  }

  pub fn paired_count(&self) -> usize {
    self.st.lock().unwrap().clients.values().filter(|c| c.authed).count()
  }

  /// True when some phone would see a preview, so the ticker knows whether to encode one.
  pub fn wants_frames(&self) -> bool {
    self.st.lock().unwrap().clients.values().any(|c| c.authed)
  }

  pub fn share(&self) -> Option<Share> {
    self.st.lock().unwrap().share
  }
  pub fn share_live(&self, seq: u64) -> bool {
    self.st.lock().unwrap().share.is_some_and(|s| s.seq == seq)
  }

  fn list(st: &HubState) -> Vec<AccountOut> {
    st.windows
      .iter()
      .map(|a| {
        let share = st.share.filter(|s| s.user_id == a.user_id && a.window != State::Offline);
        AccountOut {
          id: a.user_id.to_string(),
          username: a.username.clone(),
          display_name: a.display_name.clone(),
          state: if share.is_some() { State::Sharing } else { a.window },
          snapshot_at: if a.window == State::Minimized { st.last.get(&a.user_id).map(|(at, _)| *at) } else { None },
          share_ends_at: share.map(|s| s.ends_at),
        }
      })
      .collect()
  }

  /// Sends the list to every paired phone if anything in it changed since the last one sent.
  fn push_accounts(st: &mut HubState) {
    let list = Hub::list(st);
    if st.sent.as_ref() == Some(&list) {
      return;
    }
    let m = accounts_msg(&list);
    for c in st.clients.values().filter(|c| c.authed) {
      c.out.push(m.clone());
    }
    st.sent = Some(list);
  }

  fn end_share(st: &mut HubState, why: &str) {
    if let Some(s) = st.share.take() {
      log(format!("remote: share of {} ended ({why})", s.user_id));
    }
  }

  /// The ticker's view of every account, once a second. Ends a share that timed out or lost its window.
  pub fn update(&self, windows: Vec<AccountIn>) {
    let now = (self.now)();
    let mut st = self.st.lock().unwrap();
    st.last.retain(|id, _| windows.iter().any(|a| a.user_id == *id && a.window != State::Offline));
    st.windows = windows;
    if let Some(s) = st.share {
      if now >= s.ends_at {
        Hub::end_share(&mut st, "time is up");
      } else if !st.windows.iter().any(|a| a.user_id == s.user_id && a.window != State::Offline) {
        Hub::end_share(&mut st, "window closed");
      }
    }
    Hub::push_accounts(&mut st);
  }

  /// A frame of an account's window. Previews go to every paired phone except the one sharing that
  /// account, whose share frames would otherwise flicker with smaller ones.
  pub fn frame(&self, user_id: u64, kind: Kind, jpeg_b64: String) {
    let at = (self.now)();
    let mut st = self.st.lock().unwrap();
    let m = frame_msg(user_id, kind, at, &jpeg_b64);
    match kind {
      Kind::Share => {
        let Some(s) = st.share.filter(|s| s.user_id == user_id) else { return };
        if let Some(c) = st.clients.get(&s.client) {
          c.out.frame(user_id, m);
        }
      }
      _ => {
        let owner = st.share.filter(|s| s.user_id == user_id).map(|s| s.client);
        for (id, c) in &st.clients {
          if c.authed && Some(*id) != owner {
            c.out.frame(user_id, m.clone());
          }
        }
        st.last.insert(user_id, (at, jpeg_b64));
      }
    }
  }

  /// The ticker's guess that the display is off; phones hear about it once per change to "off".
  pub fn set_display_off(&self, off: bool) {
    let mut st = self.st.lock().unwrap();
    if off && !st.display_off {
      log("remote: display looks off");
      let m = warning_msg("displayOff", DISPLAY_OFF);
      for c in st.clients.values().filter(|c| c.authed) {
        c.out.push(m.clone());
      }
    }
    st.display_off = off;
  }

  fn add(&self) -> Option<(u64, Arc<Outbox>)> {
    let mut st = self.st.lock().unwrap();
    if st.clients.len() >= MAX_CLIENTS {
      return None;
    }
    let id = self.next_id.fetch_add(1, Ordering::SeqCst);
    let out = Arc::new(Outbox::default());
    st.clients.insert(id, Client { out: out.clone(), authed: false });
    Some((id, out))
  }

  fn changed_clients(&self) {
    let n = self.paired_count();
    if let Some(f) = self.on_clients.lock().unwrap().as_ref() {
      f(n);
    }
  }

  /// A socket closed. A share it started ends with it: the phone can't send stopShare from the background.
  fn remove(&self, id: u64) {
    let was_authed = {
      let mut st = self.st.lock().unwrap();
      let c = st.clients.remove(&id);
      if st.share.is_some_and(|s| s.client == id) {
        Hub::end_share(&mut st, "phone disconnected");
        Hub::push_accounts(&mut st);
      }
      c.is_some_and(|c| c.authed)
    };
    if was_authed {
      self.changed_clients();
    }
  }

  /// Handles one message from client `id`. Returns false when the socket must close.
  fn handle(&self, id: u64, msg: ClientMsg) -> bool {
    let authed = self.st.lock().unwrap().clients.get(&id).is_some_and(|c| c.authed);
    let out = |m: String| {
      if let Some(c) = self.st.lock().unwrap().clients.get(&id) {
        c.out.push(m);
      }
    };
    match msg {
      ClientMsg::Hello { token, v } if !authed => {
        let Some(out_box) = self.st.lock().unwrap().clients.get(&id).map(|c| c.out.clone()) else { return false };
        if v != VERSION {
          out_box.push(error_msg(None, "This version of Dockie Remote doesn't match Dockie. Update both."));
          out_box.close(1002, "protocol version");
          return true;
        }
        if !same(&token, &self.token()) {
          log("remote: a phone sent a wrong pairing token");
          out_box.close(BAD_TOKEN, "bad token");
          return true;
        }
        {
          let mut st = self.st.lock().unwrap();
          let list = Hub::list(&st);
          out_box.push(welcome(&self.pc_name()));
          out_box.push(accounts_msg(&list));
          if st.display_off {
            out_box.push(warning_msg("displayOff", DISPLAY_OFF));
          }
          for a in &list {
            if let Some((at, jpeg)) = st.last.get(&a.id.parse().unwrap_or(0)) {
              let kind = if a.state == State::Minimized { Kind::Snapshot } else { Kind::Preview };
              out_box.push(frame_msg(a.id.parse().unwrap_or(0), kind, *at, jpeg));
            }
          }
          if let Some(c) = st.clients.get_mut(&id) {
            c.authed = true;
          }
        }
        log("remote: a phone connected");
        self.changed_clients();
        true
      }
      _ if !authed => false, // anything before a good hello: hang up
      ClientMsg::Hello { .. } | ClientMsg::Other => true,
      ClientMsg::Ping => {
        out(PONG.into());
        true
      }
      ClientMsg::Share(sid) => {
        let started = {
          let mut st = self.st.lock().unwrap();
          let window = sid.parse::<u64>().ok().and_then(|u| st.windows.iter().find(|a| a.user_id == u)).map(|a| (a.user_id, a.window));
          match window {
            None => Err("Dockie doesn't have that account"),
            Some((_, State::Offline)) => Err("That account's Roblox window isn't open"),
            Some((user_id, _)) => {
              Hub::end_share(&mut st, "a new share started");
              st.seq += 1;
              let s = Share { client: id, user_id, ends_at: (self.now)() + SHARE_FOR.as_millis() as u64, seq: st.seq };
              st.share = Some(s);
              log(format!("remote: sharing {user_id}"));
              Hub::push_accounts(&mut st);
              Ok(s)
            }
          }
        };
        match started {
          Ok(s) => {
            if let Some(f) = self.on_share.lock().unwrap().as_ref() {
              f(s);
            }
          }
          Err(e) => out(error_msg(Some(&sid), e)),
        }
        true
      }
      ClientMsg::StopShare(sid) => {
        let mut st = self.st.lock().unwrap();
        if st.share.is_some_and(|s| s.client == id && s.user_id.to_string() == sid) {
          Hub::end_share(&mut st, "stopped from the phone");
          Hub::push_accounts(&mut st);
        }
        true
      }
    }
  }
}

// ---------------------------------------------------------------- server

/// Listens on every IPv4 interface while on. Turning it off closes every phone.
#[derive(Default)]
pub struct Server {
  stop: Mutex<Option<Arc<AtomicBool>>>,
}

impl Server {
  pub fn running(&self) -> bool {
    self.stop.lock().unwrap().is_some()
  }

  pub fn start(&self, hub: Arc<Hub>, port: u16) -> Result<(), String> {
    let mut cur = self.stop.lock().unwrap();
    if cur.is_some() {
      return Ok(());
    }
    let l = TcpListener::bind(("0.0.0.0", port)).map_err(|e| {
      log(format!("remote: can't listen on port {port}: {e}"));
      format!("Port {port} is in use by another app, so Remote can't start. Close that app and turn Remote on again.")
    })?;
    l.set_nonblocking(true).map_err(|e| e.to_string())?;
    let stop = Arc::new(AtomicBool::new(false));
    *cur = Some(stop.clone());
    log(format!("remote: listening on port {port}"));
    std::thread::spawn(move || {
      while !stop.load(Ordering::SeqCst) {
        match l.accept() {
          Ok((s, _)) => match hub.add() {
            Some((id, out)) => {
              let (hub, stop) = (hub.clone(), stop.clone());
              std::thread::spawn(move || {
                let _ = client(s, &hub, id, out, &stop);
                hub.remove(id);
              });
            }
            None => drop(s), // full
          },
          Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
      }
      log("remote: stopped listening");
    });
    Ok(())
  }

  pub fn stop(&self, hub: &Hub) {
    if let Some(s) = self.stop.lock().unwrap().take() {
      s.store(true, Ordering::SeqCst);
      hub.kick_all(1001, "Remote turned off");
    }
  }
}

fn only_v1(req: &Request, resp: Response) -> Result<Response, ErrorResponse> {
  if req.uri().path() != PATH {
    let mut r = ErrorResponse::new(Some("not found".into()));
    *r.status_mut() = tungstenite::http::StatusCode::NOT_FOUND;
    return Err(r);
  }
  Ok(resp)
}

fn waiting(e: &tungstenite::Error) -> bool {
  matches!(e, tungstenite::Error::Io(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut))
}

fn client(stream: TcpStream, hub: &Hub, id: u64, out: Arc<Outbox>, stop: &AtomicBool) -> Result<(), ()> {
  stream.set_nonblocking(false).map_err(drop)?;
  stream.set_read_timeout(Some(Duration::from_secs(5))).map_err(drop)?;
  stream.set_write_timeout(Some(Duration::from_secs(10))).map_err(drop)?;
  let _ = stream.set_nodelay(true);
  // incoming messages are tiny; outgoing frames can be a few hundred KB
  let cfg = WebSocketConfig::default().max_message_size(Some(MAX_IN)).max_frame_size(Some(MAX_IN));
  let mut ws = tungstenite::accept_hdr_with_config(stream, only_v1, Some(cfg)).map_err(drop)?;
  // short reads so this one thread can also write what other threads queue
  ws.get_ref().set_read_timeout(Some(POLL)).map_err(drop)?;
  let opened = Instant::now();
  let mut heard = Instant::now();
  loop {
    match ws.read() {
      Ok(Message::Text(t)) => {
        heard = Instant::now();
        // malformed: dropped, never fatal
        if let Some(m) = parse(t.as_str())
          && !hub.handle(id, m)
        {
          return Err(());
        }
      }
      Ok(_) => heard = Instant::now(),
      Err(e) if waiting(&e) => {}
      Err(_) => return Ok(()), // closed, reset, or a message over 4 KB
    }
    let (msgs, close, overflow) = out.take();
    for m in msgs {
      match ws.write(Message::text(m)) {
        Ok(()) => {}
        Err(_) => return Err(()),
      }
    }
    if ws.flush().is_err() || overflow {
      return Err(());
    }
    if let Some((code, reason)) = close {
      let _ = ws.close(Some(CloseFrame { code: CloseCode::from(code), reason: reason.into() }));
      // let the close frame reach the phone and wait briefly for its reply
      let until = Instant::now() + Duration::from_secs(2);
      while Instant::now() < until {
        match ws.read() {
          Err(e) if waiting(&e) => {}
          Err(_) => break,
          Ok(_) => {}
        }
      }
      return Ok(());
    }
    let authed = hub.st.lock().unwrap().clients.get(&id).is_some_and(|c| c.authed);
    if stop.load(Ordering::SeqCst) || heard.elapsed() > IDLE_LIMIT || (!authed && opened.elapsed() > HELLO_WITHIN) {
      return Ok(());
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::cell::Cell;
  use tungstenite::WebSocket;

  // per test thread, so one test moving time doesn't move it for another
  thread_local! { static T: Cell<u64> = const { Cell::new(1_000_000) }; }
  fn clock() -> u64 {
    T.with(Cell::get)
  }

  fn acc(id: u64, window: State) -> AccountIn {
    AccountIn { user_id: id, username: format!("user{id}"), display_name: format!("User {id}"), window }
  }

  #[test]
  fn parses_the_four_client_messages_exactly_as_the_phone_sends_them() {
    assert_eq!(parse(r#"{"client":"ios","token":"abc/123","type":"hello","v":1}"#), Some(ClientMsg::Hello { token: "abc/123".into(), v: 1 }));
    assert_eq!(parse(r#"{"id":"42","type":"share"}"#), Some(ClientMsg::Share("42".into())));
    assert_eq!(parse(r#"{"id":"42","type":"stopShare"}"#), Some(ClientMsg::StopShare("42".into())));
    assert_eq!(parse(r#"{"type":"ping"}"#), Some(ClientMsg::Ping));
    assert_eq!(parse(r#"{"type":"somethingNew","x":1}"#), Some(ClientMsg::Other));
    for bad in ["", "nope", "[]", "{}", r#"{"type":1}"#, r#"{"type":"hello"}"#, r#"{"type":"share","id":42}"#] {
      assert_eq!(parse(bad), None, "{bad}");
    }
  }

  #[test]
  fn server_messages_match_protocol_v1() {
    let v: Value = serde_json::from_str(&welcome("Desk PC")).unwrap();
    assert_eq!(v, json!({"type":"welcome","pcName":"Desk PC"}));
    let list = vec![AccountOut { id: "7".into(), username: "a".into(), display_name: "A".into(), state: State::Sharing, snapshot_at: None, share_ends_at: Some(5) }];
    let v: Value = serde_json::from_str(&accounts_msg(&list)).unwrap();
    assert_eq!(v, json!({"type":"accounts","accounts":[{"id":"7","username":"a","displayName":"A","state":"sharing","snapshotAt":null,"shareEndsAt":5}]}));
    let v: Value = serde_json::from_str(&frame_msg(7, Kind::Snapshot, 9, "/9j/")).unwrap();
    assert_eq!(v, json!({"type":"frame","id":"7","kind":"snapshot","at":9,"jpeg":"/9j/"}));
    let v: Value = serde_json::from_str(&error_msg(None, "x")).unwrap();
    assert_eq!(v, json!({"type":"error","id":null,"message":"x"}));
    let v: Value = serde_json::from_str(&warning_msg("displayOff", "m")).unwrap();
    assert_eq!(v, json!({"type":"warning","code":"displayOff","message":"m"}));
    let v: Value = serde_json::from_str(&pairing_payload("192.168.1.20", PORT, "t", "PC")).unwrap();
    assert_eq!(v, json!({"v":1,"host":"192.168.1.20","port":47821,"token":"t","name":"PC"}));
  }

  #[test]
  fn tokens_are_long_random_and_url_safe() {
    let (a, b) = (new_token(), new_token());
    assert_eq!(a.len(), 32);
    assert_ne!(a, b);
    assert!(a.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'));
    assert!(same("abc", "abc") && !same("abc", "abd") && !same("abc", "ab"));
  }

  #[test]
  fn display_off_needs_windows_that_drew_before_to_all_fail() {
    let mut w = Watch::default();
    // a window that never drew (still loading) never counts
    for _ in 0..10 {
      assert!(!w.display_off(&[(1, false)]));
    }
    assert!(!w.display_off(&[(2, true)]));
    for _ in 0..DISPLAY_OFF_AFTER - 1 {
      assert!(!w.display_off(&[(2, false)]));
    }
    assert!(w.display_off(&[(2, false)]));
    assert!(!w.display_off(&[(2, true)]));
  }

  #[test]
  fn account_states_from_the_ticker() {
    assert_eq!(account_in(1, "a", "A", None).window, State::Offline);
    assert_eq!(account_in(1, "a", "A", Some(true)).window, State::Minimized);
    assert_eq!(account_in(1, "a", "A", Some(false)).window, State::Live);
  }

  #[test]
  fn qr_is_an_svg_data_url() {
    let q = pairing_qr(&pairing_payload("192.168.1.20", PORT, "t", "PC")).unwrap();
    assert!(q.starts_with("data:image/svg+xml;base64,"));
  }

  #[test]
  fn reachable_ranges_match_the_phones_ats_exceptions() {
    for ok in ["10.0.0.1", "172.16.0.1", "172.31.255.1", "192.168.1.20", "100.64.0.1", "100.127.1.1"] {
      assert!(phone_can_reach(ok.parse().unwrap()), "{ok}");
    }
    for no in ["8.8.8.8", "172.32.0.1", "169.254.1.1", "100.128.0.1", "127.0.0.1"] {
      assert!(!phone_can_reach(no.parse().unwrap()), "{no}");
    }
    assert!(is_tailscale("100.101.102.103".parse().unwrap()) && !is_tailscale("192.168.1.2".parse().unwrap()));
  }

  fn hub() -> Arc<Hub> {
    Hub::with_clock("tok".into(), "PC".into(), clock)
  }

  fn paired(h: &Hub) -> (u64, Arc<Outbox>) {
    let (id, out) = h.add().unwrap();
    assert!(h.handle(id, ClientMsg::Hello { token: "tok".into(), v: 1 }));
    (id, out)
  }

  fn drain(out: &Outbox) -> Vec<Value> {
    out.take().0.iter().map(|m| serde_json::from_str(m).unwrap()).collect()
  }

  fn states(msgs: &[Value]) -> Vec<Vec<(String, String)>> {
    msgs
      .iter()
      .filter(|m| m["type"] == "accounts")
      .map(|m| m["accounts"].as_array().unwrap().iter().map(|a| (a["id"].as_str().unwrap().to_owned(), a["state"].as_str().unwrap().to_owned())).collect())
      .collect()
  }

  #[test]
  fn bad_token_closes_with_4001_and_nothing_else_is_allowed_before_hello() {
    let h = hub();
    let (id, out) = h.add().unwrap();
    assert!(h.handle(id, ClientMsg::Hello { token: "wrong".into(), v: 1 }));
    let (msgs, close, _) = out.take();
    assert!(msgs.is_empty());
    assert_eq!(close, Some((4001, "bad token")));

    let (id, _) = h.add().unwrap();
    assert!(!h.handle(id, ClientMsg::Ping));
    assert_eq!(h.paired_count(), 0);
  }

  #[test]
  fn hello_gets_welcome_accounts_and_the_newest_frames() {
    let h = hub();
    h.update(vec![acc(1, State::Live), acc(2, State::Minimized), acc(3, State::Offline)]);
    h.frame(2, Kind::Preview, "old".into()); // nobody connected yet: kept for later
    let (_, out) = paired(&h);
    let m = drain(&out);
    assert_eq!(m[0], json!({"type":"welcome","pcName":"PC"}));
    assert_eq!(states(&m), vec![vec![("1".into(), "live".into()), ("2".into(), "minimized".into()), ("3".into(), "offline".into())]]);
    assert_eq!(m[1]["accounts"][1]["snapshotAt"], json!(1_000_000));
    assert_eq!(m[1]["accounts"][0]["snapshotAt"], Value::Null);
    assert_eq!((m[2]["type"].as_str(), m[2]["kind"].as_str(), m[2]["jpeg"].as_str()), (Some("frame"), Some("snapshot"), Some("old")));
    assert_eq!(m.len(), 3);
    assert_eq!(h.paired_count(), 1);
  }

  #[test]
  fn accounts_go_out_on_every_change_and_only_then() {
    let h = hub();
    let (_, out) = paired(&h);
    drain(&out);
    h.update(vec![acc(1, State::Live)]);
    h.update(vec![acc(1, State::Live)]);
    assert_eq!(states(&drain(&out)), vec![vec![("1".into(), "live".into())]]);
    h.update(vec![acc(1, State::Minimized)]);
    assert_eq!(states(&drain(&out)), vec![vec![("1".into(), "minimized".into())]]);
  }

  #[test]
  fn ping_pongs_and_unknown_types_are_ignored() {
    let h = hub();
    let (id, out) = paired(&h);
    drain(&out);
    assert!(h.handle(id, ClientMsg::Other));
    assert!(h.handle(id, ClientMsg::Ping));
    assert_eq!(drain(&out), vec![json!({"type":"pong"})]);
  }

  #[test]
  fn share_lifecycle_start_stop_and_errors() {
    let h = hub();
    let started = Arc::new(Mutex::new(vec![]));
    let s2 = started.clone();
    h.on_share(move |s| s2.lock().unwrap().push(s));
    h.update(vec![acc(1, State::Minimized), acc(2, State::Offline)]);
    let (id, out) = paired(&h);
    drain(&out);

    h.handle(id, ClientMsg::Share("2".into()));
    assert_eq!(drain(&out), vec![json!({"type":"error","id":"2","message":"That account's Roblox window isn't open"})]);
    h.handle(id, ClientMsg::Share("99".into()));
    assert_eq!(drain(&out)[0]["id"], "99");

    h.handle(id, ClientMsg::Share("1".into()));
    let m = drain(&out);
    assert_eq!(m[0]["accounts"][0]["state"], "sharing");
    assert_eq!(m[0]["accounts"][0]["shareEndsAt"], json!(1_000_000 + 300_000));
    let s = started.lock().unwrap()[0];
    assert_eq!((s.client, s.user_id), (id, 1));
    assert!(h.share_live(s.seq));

    // share frames go only to the sharer; previews of that account skip it
    let (oid, other) = paired(&h);
    drain(&other);
    h.frame(1, Kind::Share, "big".into());
    h.frame(1, Kind::Preview, "small".into());
    assert_eq!(drain(&out).iter().map(|f| f["jpeg"].clone()).collect::<Vec<_>>(), vec![json!("big")]);
    assert_eq!(drain(&other).iter().map(|f| f["kind"].clone()).collect::<Vec<_>>(), vec![json!("preview")]);

    // only the sharing phone can stop it
    h.handle(oid, ClientMsg::StopShare("1".into()));
    assert!(h.share_live(s.seq));
    h.handle(id, ClientMsg::StopShare("1".into()));
    assert!(!h.share_live(s.seq));
    assert_eq!(states(&drain(&out)), vec![vec![("1".into(), "minimized".into()), ("2".into(), "offline".into())]]);
    assert_eq!(states(&drain(&other)).len(), 1);
  }

  #[test]
  fn share_ends_when_its_socket_closes_its_time_is_up_or_its_window_closes() {
    let h = hub();
    h.update(vec![acc(1, State::Live)]);
    let (a, _) = paired(&h);
    let (_, watcher) = paired(&h);

    h.handle(a, ClientMsg::Share("1".into()));
    drain(&watcher);
    h.remove(a);
    assert_eq!(h.share(), None);
    assert_eq!(states(&drain(&watcher)), vec![vec![("1".into(), "live".into())]]);

    let (b, _) = paired(&h);
    h.handle(b, ClientMsg::Share("1".into()));
    assert!(h.share().is_some());
    T.with(|t| t.set(t.get() + SHARE_FOR.as_millis() as u64));
    h.update(vec![acc(1, State::Live)]);
    assert_eq!(h.share(), None);

    h.handle(b, ClientMsg::Share("1".into()));
    h.update(vec![acc(1, State::Offline)]);
    assert_eq!(h.share(), None);
  }

  #[test]
  fn a_new_share_replaces_the_old_one() {
    let h = hub();
    h.update(vec![acc(1, State::Live), acc(2, State::Live)]);
    let (a, _) = paired(&h);
    h.handle(a, ClientMsg::Share("1".into()));
    let first = h.share().unwrap();
    h.handle(a, ClientMsg::Share("2".into()));
    let second = h.share().unwrap();
    assert_eq!(second.user_id, 2);
    assert!(!h.share_live(first.seq) && h.share_live(second.seq));
  }

  #[test]
  fn display_off_warns_once_and_again_after_it_came_back() {
    let h = hub();
    let (_, out) = paired(&h);
    drain(&out);
    h.set_display_off(true);
    h.set_display_off(true);
    assert_eq!(drain(&out).len(), 1);
    h.set_display_off(false);
    h.set_display_off(true);
    assert_eq!(drain(&out)[0]["code"], "displayOff");
  }

  #[test]
  fn reset_kicks_every_phone_with_4001() {
    let h = hub();
    let (_, out) = paired(&h);
    h.reset_token("new".into());
    assert_eq!(out.take().1, Some((4001, "pairing reset")));
    let (id, out) = h.add().unwrap();
    h.handle(id, ClientMsg::Hello { token: "tok".into(), v: 1 });
    assert_eq!(out.take().1.map(|c| c.0), Some(4001));
  }

  #[test]
  fn slow_phones_keep_only_the_newest_frame_per_account() {
    let h = hub();
    let (_, out) = paired(&h);
    drain(&out);
    for i in 0..5 {
      h.frame(1, Kind::Preview, format!("f{i}"));
    }
    assert_eq!(drain(&out).iter().map(|f| f["jpeg"].clone()).collect::<Vec<_>>(), vec![json!("f4")]);
  }

  // ---- over a real socket

  fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
  }

  fn connect(port: u16, path: &str) -> Result<WebSocket<TcpStream>, tungstenite::Error> {
    let s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    tungstenite::client(format!("ws://127.0.0.1:{port}{path}"), s).map(|r| r.0).map_err(|e| match e {
      tungstenite::HandshakeError::Failure(e) => e,
      _ => panic!("handshake interrupted"),
    })
  }

  fn next_json(ws: &mut WebSocket<TcpStream>) -> Value {
    loop {
      if let Message::Text(t) = ws.read().unwrap() {
        return serde_json::from_str(t.as_str()).unwrap();
      }
    }
  }

  fn close_code(ws: &mut WebSocket<TcpStream>) -> Option<u16> {
    loop {
      match ws.read() {
        Ok(Message::Close(f)) => return f.map(|f| u16::from(f.code)),
        Ok(_) => {}
        Err(_) => return None,
      }
    }
  }

  #[test]
  fn end_to_end_over_a_socket() {
    let port = free_port();
    let h = Hub::new("tok".into(), "PC".into());
    h.update(vec![acc(5, State::Live)]);
    let srv = Server::default();
    srv.start(h.clone(), port).unwrap();
    assert!(Server::default().start(h.clone(), port).unwrap_err().contains("in use"));

    // wrong path
    assert!(connect(port, "/").is_err());

    // wrong token: close 4001
    let mut ws = connect(port, PATH).unwrap();
    ws.send(Message::text(r#"{"client":"ios","token":"nope","type":"hello","v":1}"#)).unwrap();
    assert_eq!(close_code(&mut ws), Some(4001));

    // right token: welcome, accounts, pong; garbage doesn't hang up
    let mut ws = connect(port, PATH).unwrap();
    ws.send(Message::text("not json")).unwrap();
    ws.send(Message::text(r#"{"client":"ios","token":"tok","type":"hello","v":1}"#)).unwrap();
    assert_eq!(next_json(&mut ws)["type"], "welcome");
    assert_eq!(next_json(&mut ws)["accounts"][0]["id"], "5");
    ws.send(Message::text(r#"{"type":"ping"}"#)).unwrap();
    assert_eq!(next_json(&mut ws), json!({"type":"pong"}));

    // share, then the socket drops without stopShare: the share ends
    ws.send(Message::text(r#"{"id":"5","type":"share"}"#)).unwrap();
    assert_eq!(next_json(&mut ws)["accounts"][0]["state"], "sharing");
    h.frame(5, Kind::Share, "AAAA".into());
    assert_eq!(next_json(&mut ws)["kind"], "share");
    drop(ws);
    for _ in 0..100 {
      if h.share().is_none() {
        break;
      }
      std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(h.share(), None);

    // reset pairing kicks the paired phone with 4001
    let mut ws = connect(port, PATH).unwrap();
    ws.send(Message::text(r#"{"client":"ios","token":"tok","type":"hello","v":1}"#)).unwrap();
    assert_eq!(next_json(&mut ws)["type"], "welcome");
    h.reset_token("fresh".into());
    assert_eq!(close_code(&mut ws), Some(4001));

    srv.stop(&h);
    assert!(!srv.running());
  }
}
