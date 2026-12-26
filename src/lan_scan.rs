use crate::adb::DeviceController;
use crate::config::AppConfig;
use crate::sys_dll::SystemDll;
use std::ffi::c_void;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

const WORKER_COUNT: usize = 32;
const CONNECT_TIMEOUT_MS: u64 = 220;
const BANNER_TIMEOUT_MS: u64 = 350;
const MAX_SUBNETS: usize = 3;
const MIB_IPADDR_DISCONNECTED: u16 = 0x0008;
const MIB_IPADDR_DELETED: u16 = 0x0040;

static LAN_SCAN_GATE: Mutex<()> = Mutex::new(());

struct RediscoverGuard {
    _lock: MutexGuard<'static, ()>,
}

impl RediscoverGuard {
    fn try_acquire() -> Option<Self> {
        LAN_SCAN_GATE.try_lock().ok().map(|_lock| Self { _lock })
    }

    fn acquire_blocking() -> Option<Self> {
        LAN_SCAN_GATE.lock().ok().map(|_lock| Self { _lock })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredDevice {
    pub addr: String,
    pub label: String,
    is_xiaomi: bool,
    is_tv_model: bool,
    adb_ready: bool,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MibIpAddrRow {
    dw_addr: u32,
    dw_index: u32,
    dw_mask: u32,
    dw_bcast_addr: u32,
    dw_reasm_size: u32,
    unused1: u16,
    w_type: u16,
}

type FnGetIpAddrTable = unsafe extern "system" fn(*mut u8, *mut u32, i32) -> u32;

static GET_IP_ADDR_TABLE: OnceLock<Option<FnGetIpAddrTable>> = OnceLock::new();

fn load_get_ip_addr_table() -> Option<FnGetIpAddrTable> {
    *GET_IP_ADDR_TABLE.get_or_init(|| unsafe {
        let dll = SystemDll::load("iphlpapi.dll")?;
        let proc = dll.symbol(b"GetIpAddrTable\0")?;
        dll.leak();
        Some(std::mem::transmute::<*const c_void, FnGetIpAddrTable>(proc))
    })
}

fn is_private_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 10
        || (o[0] == 172 && (16..=31).contains(&o[1]))
        || (o[0] == 192 && o[1] == 168)
}

fn extract_hint_ipv4_and_port(hint: &str) -> (Option<Ipv4Addr>, u16) {
    let trimmed = hint.trim();
    if let Some((h, p)) = trimmed.rsplit_once(':') {
        let ip = h.trim().parse::<Ipv4Addr>().ok();
        let port = p.trim().parse::<u16>().ok().filter(|&v| v > 0).unwrap_or(5555);
        (ip, port)
    } else {
        (trimmed.parse::<Ipv4Addr>().ok(), 5555)
    }
}

fn enumerate_local_private_ipv4s() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    if let Some(get_table) = load_get_ip_addr_table() {
        unsafe {
            let mut size: u32 = 0;
            let _ = get_table(std::ptr::null_mut(), &mut size, 0);
            if size >= 4 && size <= 1024 * 1024 {
                // Allocate as `Vec<u32>` so the buffer is guaranteed 4-byte aligned for PMIB_IPADDRTABLE.
                let mut words = vec![0u32; (size as usize).div_ceil(4)];
                let byte_len = words.len() * 4;
                if get_table(words.as_mut_ptr() as *mut u8, &mut size, 0) == 0 {
                    let count = words[0] as usize;
                    let row_sz = std::mem::size_of::<MibIpAddrRow>();
                    let max_rows = (byte_len.saturating_sub(4)) / row_sz;
                    let n = count.min(max_rows);
                    let base = (words.as_ptr() as *const u8).add(4) as *const MibIpAddrRow;
                    for i in 0..n {
                        let row = std::ptr::read_unaligned(base.add(i));
                        if (row.w_type & (MIB_IPADDR_DISCONNECTED | MIB_IPADDR_DELETED)) != 0 {
                            continue;
                        }
                        let ip = Ipv4Addr::from(row.dw_addr.to_ne_bytes());
                        if is_private_ipv4(ip) && !out.contains(&ip) {
                            out.push(ip);
                        }
                    }
                }
            }
        }
    }
    if out.is_empty() {
        // Fallback: ask OS routing table which local IP reaches LAN/WAN (fresh socket per target)
        for target in ["192.168.1.1:80", "10.0.0.1:80", "8.8.8.8:80"] {
            if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
                if sock.connect(target).is_ok() {
                    if let Ok(SocketAddr::V4(v4)) = sock.local_addr() {
                        let ip = *v4.ip();
                        if is_private_ipv4(ip) && !out.contains(&ip) {
                            out.push(ip);
                        }
                    }
                }
            }
        }
    }
    out
}

fn build_subnet_prefixes(
    local_ips: &[Ipv4Addr],
    hint_ip: Option<Ipv4Addr>,
) -> Vec<[u8; 3]> {
    let mut prefixes: Vec<[u8; 3]> = Vec::new();

    // Prioritize the subnet of existing TvAddress first if private
    if let Some(hip) = hint_ip {
        if is_private_ipv4(hip) {
            let o = hip.octets();
            prefixes.push([o[0], o[1], o[2]]);
        }
    }
    // Prefer 192.168.* home LAN subnets ahead of virtual adapters (172.x / 10.x)
    for &ip in local_ips {
        let o = ip.octets();
        if o[0] == 192 && o[1] == 168 {
            let p = [o[0], o[1], o[2]];
            if !prefixes.contains(&p) {
                prefixes.push(p);
            }
        }
    }
    for &ip in local_ips {
        let o = ip.octets();
        let p = [o[0], o[1], o[2]];
        if !prefixes.contains(&p) {
            prefixes.push(p);
        }
    }
    prefixes.truncate(MAX_SUBNETS);
    prefixes
}

fn classify_adb_props(raw: &str) -> (String, bool, bool) {
    let mut parts = raw.split('|').map(|s| s.trim());
    let model = parts.next().unwrap_or("");
    let mfg = parts.next().unwrap_or("");
    let device = parts.next().unwrap_or("");
    let combined = format!("{} {} {}", model, mfg, device).to_ascii_lowercase();
    let is_xiaomi = combined.contains("xiaomi")
        || combined.contains("redmi")
        || combined.contains("mitv")
        || combined.contains("beekeeper")
        || combined.contains("fengmi");
    let is_tv_model = is_xiaomi
        && (combined.contains("mitv")
            || combined.contains("beekeeper")
            || combined.contains("monitor")
            || combined.contains("fengmi")
            || combined.contains("tv"));

    let label = if !model.is_empty() {
        model.to_string()
    } else if !device.is_empty() {
        device.to_string()
    } else if !mfg.is_empty() {
        mfg.to_string()
    } else {
        "Android ADB".to_string()
    };
    (label, is_xiaomi, is_tv_model)
}

fn sort_discovered_devices(devs: &mut [DiscoveredDevice]) {
    devs.sort_by(|a, b| {
        b.is_tv_model
            .cmp(&a.is_tv_model)
            .then_with(|| b.is_xiaomi.cmp(&a.is_xiaomi))
            .then_with(|| b.adb_ready.cmp(&a.adb_ready))
            .then_with(|| a.addr.cmp(&b.addr))
    });
}

/// Strictly selects the best rediscovered Xiaomi/Redmi TV/monitor at a NEW address
/// (never auto-adopts non-Xiaomi Android devices or the stale failed address).
fn select_rediscovered_tv<'a>(
    candidates: &'a [DiscoveredDevice],
    old_addr: &str,
) -> Option<&'a DiscoveredDevice> {
    let old = old_addr.trim();
    candidates
        .iter()
        .filter(|d| d.is_tv_model && d.adb_ready && !d.addr.eq_ignore_ascii_case(old))
        .min_by(|a, b| a.addr.cmp(&b.addr))
}

/// Builds a minimal 31-byte ADB `CNXN` handshake packet (`host::\0`).
/// A genuine Android ADB daemon replies with a 24-byte `CNXN` or `AUTH` packet within milliseconds,
/// whereas transparent proxy / TUN adapters synthesizing TCP SYN-ACKs return EOF or time out.
fn build_adb_cnxn_probe() -> [u8; 31] {
    const PAYLOAD: &[u8; 7] = b"host::\0";
    let mut crc: u32 = 0;
    for &b in PAYLOAD {
        crc = crc.wrapping_add(b as u32);
    }
    let cmd = u32::from_le_bytes(*b"CNXN");
    let mut pkt = [0u8; 31];
    pkt[0..4].copy_from_slice(&cmd.to_le_bytes());
    pkt[4..8].copy_from_slice(&0x0100_0000u32.to_le_bytes()); // A_VERSION
    pkt[8..12].copy_from_slice(&4096u32.to_le_bytes()); // maxdata
    pkt[12..16].copy_from_slice(&(PAYLOAD.len() as u32).to_le_bytes());
    pkt[16..20].copy_from_slice(&crc.to_le_bytes());
    pkt[20..24].copy_from_slice(&(!cmd).to_le_bytes()); // magic = cmd ^ 0xffffffff
    pkt[24..31].copy_from_slice(PAYLOAD);
    pkt
}

fn is_adb_banner_header(hdr: &[u8; 24]) -> bool {
    let cmd_bytes = &hdr[0..4];
    if cmd_bytes != b"CNXN" && cmd_bytes != b"AUTH" {
        return false;
    }
    let cmd = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let magic = u32::from_le_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]);
    magic == !cmd
}

/// Returns `(tcp_connected, has_valid_adb_banner)`.
fn probe_adb_banner_at(sa: SocketAddr) -> (bool, bool) {
    let Ok(mut stream) = TcpStream::connect_timeout(&sa, Duration::from_millis(CONNECT_TIMEOUT_MS))
    else {
        return (false, false);
    };
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(Duration::from_millis(BANNER_TIMEOUT_MS)));
    let _ = stream.set_read_timeout(Some(Duration::from_millis(BANNER_TIMEOUT_MS)));
    let probe = build_adb_cnxn_probe();
    if stream.write_all(&probe).is_err() {
        return (true, false);
    }
    let mut hdr = [0u8; 24];
    let ok = stream.read_exact(&mut hdr).is_ok() && is_adb_banner_header(&hdr);
    (true, ok)
}

fn build_subnet_targets(
    prefix: [u8; 3],
    self_ips: &[Ipv4Addr],
    skip_ip: Option<Ipv4Addr>,
) -> Vec<Ipv4Addr> {
    let mut targets = Vec::with_capacity(254);
    for host in 1u8..=254u8 {
        let ip = Ipv4Addr::new(prefix[0], prefix[1], prefix[2], host);
        if skip_ip == Some(ip) || self_ips.contains(&ip) {
            continue;
        }
        targets.push(ip);
    }
    targets
}

/// Probes one `/24` subnet for genuine ADB daemons by verifying an ADB `CNXN`/`AUTH` banner
/// after TCP connect. Penetrates transparent proxy / TUN fake SYN-ACKs without polluting ADB server.
fn probe_subnet_adb_hosts(
    prefix: [u8; 3],
    self_ips: &[Ipv4Addr],
    skip_ip: Option<Ipv4Addr>,
    port: u16,
    is_cancelled: &Arc<dyn Fn() -> bool + Send + Sync>,
) -> Vec<Ipv4Addr> {
    let targets = build_subnet_targets(prefix, self_ips, skip_ip);
    if targets.is_empty() || is_cancelled() {
        return Vec::new();
    }
    let targets = Arc::new(targets);
    let next_idx = Arc::new(AtomicUsize::new(0));
    let tcp_fake_count = Arc::new(AtomicUsize::new(0));
    let adb_ips = Arc::new(Mutex::new(Vec::<Ipv4Addr>::new()));
    let workers = WORKER_COUNT.min(targets.len());

    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let t = Arc::clone(&targets);
        let idx = Arc::clone(&next_idx);
        let fake_cnt = Arc::clone(&tcp_fake_count);
        let found = Arc::clone(&adb_ips);
        let cancel = Arc::clone(is_cancelled);
        handles.push(std::thread::spawn(move || loop {
            if cancel() {
                break;
            }
            let i = idx.fetch_add(1, Ordering::Relaxed);
            if i >= t.len() {
                break;
            }
            let ip = t[i];
            let sa = SocketAddr::V4(SocketAddrV4::new(ip, port));
            let (tcp_ok, adb_ok) = probe_adb_banner_at(sa);
            if adb_ok {
                if let Ok(mut g) = found.lock() {
                    g.push(ip);
                }
            } else if tcp_ok {
                fake_cnt.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }
    for h in handles {
        let _ = h.join();
    }

    let result = adb_ips.lock().map(|g| g.clone()).unwrap_or_default();
    let fake_tcp = tcp_fake_count.load(Ordering::Relaxed);
    if fake_tcp >= 16 {
        diag_log!(
            "SCAN",
            "subnet {}.{}.{}.0/24 filtered {} non-ADB/TUN TCP replies, verified {} ADB host(s)",
            prefix[0],
            prefix[1],
            prefix[2],
            fake_tcp,
            result.len()
        );
    }
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AdbPropProbe {
    ConfirmedTv,
    ConfirmedNonTv,
    Unknown,
}

fn classify_prop_probe(rc: i32, raw: &str) -> (String, bool, bool, AdbPropProbe) {
    if rc != 0 {
        return (
            "ADB 已连接 (属性探测超时)".to_string(),
            false,
            false,
            AdbPropProbe::Unknown,
        );
    }
    let (label, is_xiaomi, is_tv_model) = classify_adb_props(raw);
    let probe = if is_tv_model {
        AdbPropProbe::ConfirmedTv
    } else if raw.trim().trim_matches('|').trim().is_empty() {
        AdbPropProbe::Unknown
    } else {
        AdbPropProbe::ConfirmedNonTv
    };
    (label, is_xiaomi, is_tv_model, probe)
}

fn identify_adb_host(
    dev: &Arc<DeviceController>,
    ip: Ipv4Addr,
    port: u16,
    keep_addr: &str,
) -> DiscoveredDevice {
    let addr = format!("{}:{}", ip, port);
    let adb_ready = dev.probe_adb_addr(&addr);
    let (label, is_xiaomi, is_tv_model, probe) = if adb_ready {
        const PROP_CMD: &str =
            "echo \"$(getprop ro.product.model)|$(getprop ro.product.manufacturer)|$(getprop ro.product.device)\"";
        let (rc, out, _) = dev.shell_at(&addr, PROP_CMD, 2000);
        let first = classify_prop_probe(rc, &out);
        if first.3 == AdbPropProbe::Unknown {
            // Busy/waking TV can miss a 2s shell window; retry once before treating as unknown.
            let (rc2, out2, _) = dev.shell_at(&addr, PROP_CMD, 3000);
            classify_prop_probe(rc2, &out2)
        } else {
            first
        }
    } else {
        (
            "端口开放 (待确认 ADB)".to_string(),
            false,
            false,
            AdbPropProbe::Unknown,
        )
    };
    // Only disconnect hosts POSITIVELY confirmed as non-TV devices; never disconnect an ADB-ready
    // host merely because `getprop` timed out (could be the waking TV on a new DHCP IP!).
    if adb_ready
        && probe == AdbPropProbe::ConfirmedNonTv
        && !addr.eq_ignore_ascii_case(keep_addr.trim())
    {
        dev.disconnect_addr(&addr);
    }
    diag_log!(
        "SCAN",
        "candidate addr={} ready={} xiaomi={} tv={} probe={:?} label={}",
        addr,
        adb_ready,
        is_xiaomi,
        is_tv_model,
        probe,
        label
    );
    DiscoveredDevice {
        addr,
        label,
        is_xiaomi,
        is_tv_model,
        adb_ready,
    }
}

/// Scans local private `/24` LAN subnets for hosts with wireless ADB port (default 5555) open,
/// verifies ADB connectivity, and ranks Xiaomi/Redmi TV/monitors first.
pub fn scan_lan_adb_devices(dev: &Arc<DeviceController>, hint_addr: &str) -> Vec<DiscoveredDevice> {
    let Some(_scan_guard) = RediscoverGuard::acquire_blocking() else {
        return Vec::new();
    };
    let (hint_ip, port) = extract_hint_ipv4_and_port(hint_addr);
    let locals = enumerate_local_private_ipv4s();
    let prefixes = build_subnet_prefixes(&locals, hint_ip);
    diag_log!(
        "SCAN",
        "start port={} local_ifaces={} subnets={}",
        port,
        locals.len(),
        prefixes.len()
    );
    let never_cancel: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(|| false);
    let mut results = Vec::new();
    let mut skip_hint: Option<Ipv4Addr> = None;

    // Fast-path: if the current hint IP is already online in ADB server, include it directly
    // without opening a second CNXN probe socket against an active session.
    if let Some(hip) = hint_ip {
        let hint_full = format!("{}:{}", hip, port);
        if dev.is_device_online(&hint_full) {
            results.push(identify_adb_host(dev, hip, port, hint_addr));
            skip_hint = Some(hip);
        }
    }

    for p in prefixes {
        let ips = probe_subnet_adb_hosts(p, &locals, skip_hint, port, &never_cancel);
        for ip in ips {
            results.push(identify_adb_host(dev, ip, port, hint_addr));
        }
    }

    sort_discovered_devices(&mut results);
    results
}

/// Fast subnet-by-subnet auto-rediscovery when router DHCP reassigns the TV's IP.
/// Probes the old address's `/24` subnet first and stops as soon as a verified
/// Xiaomi/Redmi TV/monitor is found at a new IP.
pub fn rediscover_xiaomi_tv<F>(
    dev: &Arc<DeviceController>,
    old_addr: &str,
    is_cancelled: F,
) -> Option<DiscoveredDevice>
where
    F: Fn() -> bool + Send + Sync + 'static,
{
    let Some(_single_flight) = RediscoverGuard::try_acquire() else {
        diag_log!("SCAN", "rediscover skipped (another LAN scan already in progress)");
        return None;
    };
    let (old_ip, port) = extract_hint_ipv4_and_port(old_addr);
    let locals = enumerate_local_private_ipv4s();
    let prefixes = build_subnet_prefixes(&locals, old_ip);
    if prefixes.is_empty() {
        return None;
    }

    let cancel: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(is_cancelled);
    diag_log!(
        "SCAN",
        "rediscover start old_addr={} subnets={}",
        old_addr,
        prefixes.len()
    );

    for p in prefixes {
        if cancel() {
            return None;
        }
        let open_ips = probe_subnet_adb_hosts(p, &locals, old_ip, port, &cancel);
        if cancel() {
            return None;
        }
        let mut found_in_subnet = Vec::with_capacity(open_ips.len());
        for ip in open_ips {
            if cancel() {
                return None;
            }
            found_in_subnet.push(identify_adb_host(dev, ip, port, old_addr));
        }
        if let Some(best) = select_rediscovered_tv(&found_in_subnet, old_addr) {
            diag_log!(
                "SCAN",
                "rediscovered {} ({}) replacing {}",
                best.addr,
                best.label,
                old_addr
            );
            return Some(best.clone());
        }
    }
    None
}

/// Persists a newly rediscovered TV address into `config.ini` and clears stale ADB/daemon caches,
/// guarded by CAS against `expected_old_addr` so a manual Settings save during the scan is never overwritten.
pub fn apply_rediscovered_address(
    cfg: &Arc<Mutex<AppConfig>>,
    dev: &Arc<DeviceController>,
    expected_old_addr: &str,
    found: &DiscoveredDevice,
) -> bool {
    let updated = if let Ok(mut c) = cfg.lock() {
        if c.tv_address.eq_ignore_ascii_case(expected_old_addr.trim())
            && !c.tv_address.eq_ignore_ascii_case(&found.addr)
        {
            c.tv_address = found.addr.clone();
            if let Err(e) = c.save() {
                diag_log!("CFG", "auto-save rediscovered TvAddress skipped/failed: {}", e);
            }
            true
        } else {
            false
        }
    } else {
        false
    };
    if updated {
        dev.on_address_changed();
        dev.reset_stale_connections();
        diag_log!(
            "SCAN",
            "auto-updated TvAddress={} ({})",
            found.addr,
            found.label
        );
    }
    updated
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prop_probe_distinguishes_timeout_from_confirmed_non_tv() {
        let (_, xi, tv, p_timeout) = classify_prop_probe(-1, "");
        assert!(!xi && !tv && p_timeout == AdbPropProbe::Unknown);

        let (_, _, _, p_empty) = classify_prop_probe(0, " || ");
        assert_eq!(p_empty, AdbPropProbe::Unknown);

        let (lbl_phone, xi_p, tv_p, p_phone) = classify_prop_probe(0, "Xiaomi 14|Xiaomi|houji");
        assert_eq!(lbl_phone, "Xiaomi 14");
        assert!(xi_p && !tv_p && p_phone == AdbPropProbe::ConfirmedNonTv);

        let (lbl_tv, xi_t, tv_t, p_tv) = classify_prop_probe(0, "MiTV-MFFU1|Xiaomi|beekeeper");
        assert_eq!(lbl_tv, "MiTV-MFFU1");
        assert!(xi_t && tv_t && p_tv == AdbPropProbe::ConfirmedTv);
    }

    #[test]
    fn private_ipv4_filtering() {
        assert!(is_private_ipv4(Ipv4Addr::new(192, 168, 1, 200)));
        assert!(is_private_ipv4(Ipv4Addr::new(10, 0, 0, 5)));
        assert!(is_private_ipv4(Ipv4Addr::new(172, 16, 0, 1)));
        assert!(is_private_ipv4(Ipv4Addr::new(172, 31, 255, 1)));
        assert!(!is_private_ipv4(Ipv4Addr::new(172, 32, 0, 1)));
        assert!(!is_private_ipv4(Ipv4Addr::new(127, 0, 0, 1)));
        assert!(!is_private_ipv4(Ipv4Addr::new(169, 254, 1, 1)));
        assert!(!is_private_ipv4(Ipv4Addr::new(8, 8, 8, 8)));
    }

    #[test]
    fn hint_ip_and_port_parsing() {
        assert_eq!(
            extract_hint_ipv4_and_port("192.168.1.200:5555"),
            (Some(Ipv4Addr::new(192, 168, 1, 200)), 5555)
        );
        assert_eq!(
            extract_hint_ipv4_and_port("192.168.1.50:5566"),
            (Some(Ipv4Addr::new(192, 168, 1, 50)), 5566)
        );
        assert_eq!(
            extract_hint_ipv4_and_port("10.0.0.12"),
            (Some(Ipv4Addr::new(10, 0, 0, 12)), 5555)
        );
        assert_eq!(extract_hint_ipv4_and_port("invalid"), (None, 5555));
    }

    #[test]
    fn scan_targets_skip_self_and_prioritize_hint_subnet() {
        let locals = [Ipv4Addr::new(172, 20, 10, 2), Ipv4Addr::new(192, 168, 1, 10)];
        let prefixes = build_subnet_prefixes(&locals, Some(Ipv4Addr::new(192, 168, 1, 200)));
        assert_eq!(prefixes, vec![[192, 168, 1], [172, 20, 10]]);

        let first = build_subnet_targets(prefixes[0], &locals, None);
        assert_eq!(first.len(), 253);
        assert_eq!(first[0], Ipv4Addr::new(192, 168, 1, 1));
        assert!(!first.contains(&Ipv4Addr::new(192, 168, 1, 10)));
        assert!(first.contains(&Ipv4Addr::new(192, 168, 1, 200)));

        let skipped = build_subnet_targets(prefixes[0], &locals, Some(Ipv4Addr::new(192, 168, 1, 200)));
        assert_eq!(skipped.len(), 252);
        assert!(!skipped.contains(&Ipv4Addr::new(192, 168, 1, 200)));
    }

    #[test]
    fn adb_cnxn_banner_probe_distinguishes_real_adb_from_tun_fake_tcp() {
        use std::net::TcpListener;

        let pkt = build_adb_cnxn_probe();
        assert_eq!(&pkt[0..4], b"CNXN");
        assert_eq!(&pkt[24..31], b"host::\0");

        let mut auth_hdr = [0u8; 24];
        let auth_cmd = u32::from_le_bytes(*b"AUTH");
        auth_hdr[0..4].copy_from_slice(&auth_cmd.to_le_bytes());
        auth_hdr[20..24].copy_from_slice(&(!auth_cmd).to_le_bytes());
        assert!(is_adb_banner_header(&auth_hdr));

        let mut bad_magic = auth_hdr;
        bad_magic[20] ^= 0xFF;
        assert!(!is_adb_banner_header(&bad_magic));

        // 1. Simulated real ADB daemon replying with valid 24-byte AUTH header
        let listener_adb = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr_adb = listener_adb.local_addr().unwrap();
        let t1 = std::thread::spawn(move || {
            let (mut s, _) = listener_adb.accept().unwrap();
            let mut req = [0u8; 31];
            s.read_exact(&mut req).unwrap();
            assert_eq!(&req[0..4], b"CNXN");
            s.write_all(&auth_hdr).unwrap();
        });
        assert_eq!(probe_adb_banner_at(addr_adb), (true, true));
        t1.join().unwrap();

        // 2. Simulated text service starting with "AUTH" but lacking valid ADB magic checksum
        let listener_fake = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr_fake = listener_fake.local_addr().unwrap();
        let t_fake = std::thread::spawn(move || {
            let (mut s, _) = listener_fake.accept().unwrap();
            let mut req = [0u8; 31];
            let _ = s.read_exact(&mut req);
            let _ = s.write_all(b"AUTH PLAIN NOT_AN_ADB_HEADER");
        });
        assert_eq!(probe_adb_banner_at(addr_fake), (true, false));
        t_fake.join().unwrap();

        // 3. Simulated TUN / proxy accepting TCP then closing without ADB banner
        let listener_tun = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr_tun = listener_tun.local_addr().unwrap();
        let t2 = std::thread::spawn(move || {
            let (_s, _) = listener_tun.accept().unwrap();
        });
        assert_eq!(probe_adb_banner_at(addr_tun), (true, false));
        t2.join().unwrap();
    }

    #[test]
    fn adb_prop_classification_and_ranking() {
        let (lbl, mi, tv) = classify_adb_props("MiTV-MFFU1|Xiaomi|beekeeper\n");
        assert_eq!(lbl, "MiTV-MFFU1");
        assert!(mi);
        assert!(tv);

        let (lbl_phone, mi_phone, tv_phone) = classify_adb_props("24031PN0DC|Xiaomi|aurora\n");
        assert_eq!(lbl_phone, "24031PN0DC");
        assert!(mi_phone);
        assert!(!tv_phone);

        let (lbl2, mi2, tv2) = classify_adb_props("Pixel 8|Google|shiba\n");
        assert_eq!(lbl2, "Pixel 8");
        assert!(!mi2);
        assert!(!tv2);

        let mut devs = vec![
            DiscoveredDevice {
                addr: "192.168.1.50:5555".into(),
                label: "Pixel 8".into(),
                is_xiaomi: false,
                is_tv_model: false,
                adb_ready: true,
            },
            DiscoveredDevice {
                addr: "192.168.1.120:5555".into(),
                label: "Xiaomi 14 Ultra".into(),
                is_xiaomi: true,
                is_tv_model: false,
                adb_ready: true,
            },
            DiscoveredDevice {
                addr: "192.168.1.205:5555".into(),
                label: "MiTV-MFFU1".into(),
                is_xiaomi: true,
                is_tv_model: true,
                adb_ready: true,
            },
        ];
        sort_discovered_devices(&mut devs);
        assert_eq!(devs[0].addr, "192.168.1.205:5555");
        assert_eq!(devs[1].addr, "192.168.1.120:5555");
    }

    #[test]
    fn rediscovery_selector_prefers_xiaomi_tv_and_rejects_foreign_or_stale() {
        let foreign_only = vec![DiscoveredDevice {
            addr: "192.168.1.50:5555".into(),
            label: "Pixel 8".into(),
            is_xiaomi: false,
            is_tv_model: false,
            adb_ready: true,
        }];
        assert_eq!(select_rediscovered_tv(&foreign_only, "192.168.1.200:5555"), None);

        let mixed = vec![
            DiscoveredDevice {
                addr: "192.168.1.200:5555".into(),
                label: "MiTV-MFFU1".into(),
                is_xiaomi: true,
                is_tv_model: true,
                adb_ready: true,
            },
            DiscoveredDevice {
                addr: "192.168.1.110:5555".into(),
                label: "Xiaomi 14".into(),
                is_xiaomi: true,
                is_tv_model: false,
                adb_ready: true,
            },
            DiscoveredDevice {
                addr: "192.168.1.208:5555".into(),
                label: "MiTV-MFFU1".into(),
                is_xiaomi: true,
                is_tv_model: true,
                adb_ready: true,
            },
        ];
        // Skips old .200 and chooses TV model .208 ahead of Xiaomi phone .110
        let picked = select_rediscovered_tv(&mixed, "192.168.1.200:5555").unwrap();
        assert_eq!(picked.addr, "192.168.1.208:5555");

        // Must never adopt a Xiaomi phone when no TV model is reachable
        let phone_only = vec![DiscoveredDevice {
            addr: "192.168.1.110:5555".into(),
            label: "Xiaomi 14".into(),
            is_xiaomi: true,
            is_tv_model: false,
            adb_ready: true,
        }];
        assert_eq!(select_rediscovered_tv(&phone_only, "192.168.1.200:5555"), None);
    }

    #[test]
    fn rediscover_guard_serializes_and_cas_preserves_manual_settings_save() {
        let g = RediscoverGuard::try_acquire().expect("first acquire succeeds");
        assert!(RediscoverGuard::try_acquire().is_none());
        drop(g);
        assert!(RediscoverGuard::try_acquire().is_some());

        let path = std::env::temp_dir().join(format!("mikvm_cas_{}.ini", std::process::id()));
        let mut cfg = AppConfig::load(path.clone());
        cfg.tv_address = "192.168.1.210:5555".to_string(); // user manually changed from .200 -> .210
        let cfg = Arc::new(Mutex::new(cfg));
        let dev = Arc::new(DeviceController::new(
            std::path::PathBuf::from("nonexistent_adb.exe"),
            std::path::PathBuf::from("nonexistent_assets"),
            Arc::clone(&cfg),
        ));
        let found = DiscoveredDevice {
            addr: "192.168.1.205:5555".into(),
            label: "MiTV-MFFU1".into(),
            is_xiaomi: true,
            is_tv_model: true,
            adb_ready: true,
        };
        // Stale scan for .200 must NOT overwrite user's manual .210
        assert!(!apply_rediscovered_address(&cfg, &dev, "192.168.1.200:5555", &found));
        assert_eq!(cfg.lock().unwrap().tv_address, "192.168.1.210:5555");

        // Matching expected_old_addr updates cleanly
        assert!(apply_rediscovered_address(&cfg, &dev, "192.168.1.210:5555", &found));
        assert_eq!(cfg.lock().unwrap().tv_address, "192.168.1.205:5555");
        let _ = std::fs::remove_file(&path);
    }
}
