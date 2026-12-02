//! Advertises Remote on the home network as `_dockie._tcp` with TXT `v=1`, through Windows' own mDNS
//! responder (DnsServiceRegister, Windows 10 1809 and later), so the phone's "Pick a PC" list finds it.
use crate::logfile::log;
use std::ffi::c_void;
use std::net::Ipv4Addr;
use windows::Win32::Foundation::{DNS_REQUEST_PENDING, HANDLE};
use windows::Win32::NetworkManagement::Dns::*;
use windows::core::PCWSTR;

pub const SERVICE: &str = "_dockie._tcp";

/// A live advertisement; dropping it takes it off the network.
pub struct Ad(*mut DNS_SERVICE_REGISTER_REQUEST);
// SAFETY: the request is only read by Windows and freed by nobody (see Drop).
unsafe impl Send for Ad {}

fn wide(s: &str) -> Vec<u16> {
  s.encode_utf16().chain(Some(0)).collect()
}

/// A computer name as one DNS label: dots would split it, and a label is at most 63 bytes.
pub fn label(name: &str) -> String {
  let l: String = name.chars().map(|c| if c == '.' || c.is_control() { '-' } else { c }).collect();
  let mut out = String::new();
  for c in l.chars() {
    if out.len() + c.len_utf8() > 63 {
      break;
    }
    out.push(c);
  }
  if out.is_empty() { "Dockie".into() } else { out }
}

unsafe extern "system" fn done(status: u32, _ctx: *const c_void, inst: *const DNS_SERVICE_INSTANCE) {
  if status != 0 {
    log(format!("remote: Bonjour registration failed ({status})"));
  }
  if !inst.is_null() {
    // the copy Windows hands back is ours to free
    unsafe { DnsServiceFreeInstance(inst) };
  }
}

pub fn register(pc_name: &str, ip: Option<Ipv4Addr>, port: u16) -> Result<Ad, String> {
  let name = label(pc_name);
  let service = wide(&format!("{name}.{SERVICE}.local"));
  let host = wide(&format!("{name}.local"));
  let (k, v) = (wide("v"), wide("1"));
  let (keys, values) = ([PCWSTR(k.as_ptr())], [PCWSTR(v.as_ptr())]);
  // IP4_ADDRESS is the address in network byte order
  let ip4 = ip.map(|i| u32::from_ne_bytes(i.octets()));
  // SAFETY: every pointer is to a live, NUL-terminated buffer for the duration of the call; the
  // instance copies them.
  let inst = unsafe {
    DnsServiceConstructInstance(PCWSTR(service.as_ptr()), PCWSTR(host.as_ptr()), ip4.as_ref().map(|x| x as *const u32), None, port, 0, 0, 1, keys.as_ptr(), values.as_ptr())
  };
  if inst.is_null() {
    return Err("couldn't build the Bonjour record".into());
  }
  let req = Box::into_raw(Box::new(DNS_SERVICE_REGISTER_REQUEST {
    Version: DNS_QUERY_REQUEST_VERSION1.0,
    InterfaceIndex: 0,
    pServiceInstance: inst,
    pRegisterCompletionCallback: Some(done),
    pQueryContext: std::ptr::null_mut(),
    hCredentials: HANDLE::default(),
    unicastEnabled: false.into(),
  }));
  // SAFETY: req and inst stay alive for as long as Windows may use them (they are never freed).
  let r = unsafe { DnsServiceRegister(req, None) };
  if r != DNS_REQUEST_PENDING as u32 {
    log(format!("remote: Bonjour registration refused ({r})"));
    return Err(format!("Windows refused the Bonjour record ({r})"));
  }
  log(format!("remote: advertising {name}.{SERVICE}"));
  Ok(Ad(req))
}

impl Drop for Ad {
  fn drop(&mut self) {
    // SAFETY: the request registered above. It and its instance are left allocated, because
    // deregistering finishes asynchronously; a few hundred bytes per Remote off-switch.
    let r = unsafe { DnsServiceDeRegister(self.0, None) };
    log(format!("remote: Bonjour record removed ({r})"));
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn names_become_one_dns_label() {
    assert_eq!(label("DESKTOP-AB12"), "DESKTOP-AB12");
    assert_eq!(label("my.pc"), "my-pc");
    assert_eq!(label(""), "Dockie");
    assert_eq!(label(&"x".repeat(80)).len(), 63);
  }
}
