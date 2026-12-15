//! Advertises the host on the local network as `_glass._tcp` (DNS-SD over
//! mDNS) through Windows' own responder (`DnsServiceRegister`, Windows 10
//! 1809+), so viewers can list it by name. Uses the system service, so no
//! extra firewall rule or port 5353 listener of our own.
//!
//! TXT: `v` protocol version, `fp` first 8 bytes of the certificate
//! fingerprint (hex, for "is this the PC I paired with?"), `ip` and `port`
//! where the viewer should connect, `os` (`windows` / `mac`).

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU32, Ordering};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::NetworkManagement::Dns::{
    DnsServiceConstructInstance, DnsServiceRegister, DNS_SERVICE_REGISTER_REQUEST,
};

const DNS_QUERY_REQUEST_VERSION1: u32 = 1;
const DNS_REQUEST_PENDING: u32 = 9506;

/// Last registration status (0 = registered, u32::MAX = pending).
static STATUS: AtomicU32 = AtomicU32::new(u32::MAX);
/// Which registration is current: each one's callback carries its number,
/// so a late answer for an earlier one (or for taking it down) is ignored
/// (m5-test174: such an answer could read as "failed" and start the loop
/// of re-making it every 5 s).
static GEN: AtomicU32 = AtomicU32::new(0);
/// For the results (m5-test174): times the record was made again, and why.
static REMADE: AtomicU32 = AtomicU32::new(0);
static LAST_WHY: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

unsafe extern "system" fn done(
    status: u32,
    ctx: *const core::ffi::c_void,
    _inst: *const windows::Win32::NetworkManagement::Dns::DNS_SERVICE_INSTANCE,
) {
    if ctx as usize as u32 == GEN.load(Ordering::Relaxed) {
        STATUS.store(status, Ordering::Relaxed);
    }
}

/// Instance labels can't contain dots.
fn label(name: &str) -> String {
    name.replace('.', "-")
}

/// Starts advertising; lasts until the process exits. Errors are returned
/// as text for the console (discovery is optional: typing the address works).
pub fn advertise(
    name: &str,
    port: u16,
    ip: Option<Ipv4Addr>,
    fp_short: &str,
) -> Result<(), String> {
    let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "glass-pc".into());
    let service = HSTRING::from(format!("{}._glass._tcp.local", label(name)));
    let hostname = HSTRING::from(format!("{}.local", label(&host)));
    let mut kv: Vec<(HSTRING, HSTRING)> = vec![
        (
            "v".into(),
            glass_core::protocol::PROTOCOL_VERSION.to_string().into(),
        ),
        ("fp".into(), fp_short.replace(' ', "").into()),
        ("port".into(), port.to_string().into()),
        ("os".into(), "windows".into()),
    ];
    if let Some(ip) = ip {
        kv.push(("ip".into(), ip.to_string().into()));
    }
    let keys: Vec<PCWSTR> = kv.iter().map(|(k, _)| PCWSTR(k.as_ptr())).collect();
    let values: Vec<PCWSTR> = kv.iter().map(|(_, v)| PCWSTR(v.as_ptr())).collect();
    let ip4 = ip.map(|a| u32::from_ne_bytes(a.octets()));
    unsafe {
        let inst = DnsServiceConstructInstance(
            &service,
            &hostname,
            ip4.as_ref().map(|v| v as *const u32),
            None,
            port,
            0,
            0,
            kv.len() as u32,
            keys.as_ptr(),
            values.as_ptr(),
        );
        if inst.is_null() {
            return Err("DnsServiceConstructInstance failed".into());
        }
        let gen = GEN.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        STATUS.store(u32::MAX, Ordering::Relaxed);
        // Must stay valid while registered (and for DnsServiceDeRegister).
        let req = Box::leak(Box::new(DNS_SERVICE_REGISTER_REQUEST {
            Version: DNS_QUERY_REQUEST_VERSION1,
            InterfaceIndex: 0,
            pServiceInstance: inst,
            pRegisterCompletionCallback: Some(done),
            pQueryContext: gen as usize as *mut core::ffi::c_void,
            ..Default::default()
        }));
        match DnsServiceRegister(req, None) {
            DNS_REQUEST_PENDING => {
                *REGISTERED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Req(req));
                Ok(())
            }
            e => Err(format!("DnsServiceRegister error {e}")),
        }
    }
}

struct Req(&'static mut DNS_SERVICE_REGISTER_REQUEST);
unsafe impl Send for Req {}
static REGISTERED: std::sync::Mutex<Option<Req>> = std::sync::Mutex::new(None);

/// What is advertised (name, port, fingerprint; the address goes with it).
static KEPT: std::sync::Mutex<Option<(String, u16, String)>> = std::sync::Mutex::new(None);
/// The address the current record carries.
static KEPT_IP: std::sync::Mutex<Option<Ipv4Addr>> = std::sync::Mutex::new(None);

/// `advertise`, then kept up: every 5 s, if this PC's LAN address changed
/// or Windows reported the registration failed, it's made again (QUIETPC22,
/// m5-test46: after its address went from .43 to .53 and the screens were
/// switched about, the Mac no longer saw it at all).
pub fn advertise_kept(name: &str, port: u16, fp_short: &str) -> Result<(), String> {
    let ip = super::netif::lan_ipv4();
    // For Wake-on-LAN: this PC's adapters go to each viewer (v20).
    glass_core::wake::set_own(&super::netif::wake_addrs());
    let first = KEPT.lock().unwrap_or_else(|e| e.into_inner()).is_none()
        && !WATCHING.swap(true, Ordering::Relaxed);
    *KEPT.lock().unwrap_or_else(|e| e.into_inner()) =
        Some((name.to_string(), port, fp_short.to_string()));
    *KEPT_IP.lock().unwrap_or_else(|e| e.into_inner()) = ip;
    let r = advertise(name, port, ip, fp_short);
    if first {
        let _ = std::thread::Builder::new()
            .name("glass-mdns-keep".into())
            .spawn(|| {
                // Tries since it last worked: the wait before the next one
                // doubles from 5 s to 5 min (m5-test174: QUIETPC's "Network
                // Service" stayed busy with nobody connected).
                let mut tries = 0u32;
                let mut waited = 0u64;
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(5));
                    waited += 5;
                    let kept = KEPT.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    let Some((name, port, fp)) = kept else {
                        tries = 0;
                        continue; // not sharing now
                    };
                    let ip = super::netif::lan_ipv4();
                    let was = *KEPT_IP.lock().unwrap_or_else(|e| e.into_inner());
                    let state = registered();
                    // Listed and steady for 5 min: back to quick retries (an
                    // address that flips between adapters keeps backing off).
                    if state == Some(true) && waited >= 300 {
                        tries = 0;
                    }
                    if was == ip && state != Some(false) {
                        continue;
                    }
                    if waited < 5u64 << tries.min(6) {
                        continue;
                    }
                    let why = if was != ip {
                        format!("this PC's address changed ({} -> {})", show(was), show(ip))
                    } else {
                        format!(
                            "Windows said it failed (error {})",
                            STATUS.load(Ordering::Relaxed)
                        )
                    };
                    REMADE.fetch_add(1, Ordering::Relaxed);
                    *LAST_WHY.lock().unwrap_or_else(|e| e.into_inner()) = why;
                    tries += 1;
                    waited = 0;
                    unadvertise_record();
                    glass_core::wake::set_own(&super::netif::wake_addrs());
                    *KEPT_IP.lock().unwrap_or_else(|e| e.into_inner()) = ip;
                    let _ = advertise(&name, port, ip, &fp);
                }
            });
    }
    r
}

fn show(ip: Option<Ipv4Addr>) -> String {
    ip.map_or("none".into(), |a| a.to_string())
}

/// For the results: whether this PC is listed, and how often it was made
/// again (m5-test174).
pub fn summary() -> String {
    let now = match registered() {
        Some(true) => "listed".to_string(),
        None => "not listed yet (Windows hasn't answered)".to_string(),
        Some(false) => format!(
            "not listed (Windows said error {})",
            STATUS.load(Ordering::Relaxed)
        ),
    };
    match REMADE.load(Ordering::Relaxed) {
        0 => format!("{now} | made once"),
        n => format!(
            "{now} | made again {n} times, last because {}",
            LAST_WHY.lock().unwrap_or_else(|e| e.into_inner())
        ),
    }
}

static WATCHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// For the window: `Some(address)` if this PC is listed on the network,
/// `None` if it isn't (failed, still pending, or not sharing).
pub fn listed_at() -> Option<Option<Ipv4Addr>> {
    KEPT.lock().unwrap_or_else(|e| e.into_inner()).as_ref()?;
    match registered() {
        Some(true) => Some(*KEPT_IP.lock().unwrap_or_else(|e| e.into_inner())),
        _ => None,
    }
}

/// Stops advertising (sharing stopped).
pub fn unadvertise() {
    *KEPT.lock().unwrap_or_else(|e| e.into_inner()) = None;
    unadvertise_record();
}

fn unadvertise_record() {
    GEN.fetch_add(1, Ordering::Relaxed);
    if let Some(Req(req)) = REGISTERED.lock().unwrap_or_else(|e| e.into_inner()).take() {
        unsafe {
            let _ = windows::Win32::NetworkManagement::Dns::DnsServiceDeRegister(req, None);
        }
    }
    STATUS.store(u32::MAX, Ordering::Relaxed);
}

/// `Some(true)` registered, `Some(false)` failed, `None` still pending.
pub fn registered() -> Option<bool> {
    match STATUS.load(Ordering::Relaxed) {
        u32::MAX => None,
        0 => Some(true),
        _ => Some(false),
    }
}
