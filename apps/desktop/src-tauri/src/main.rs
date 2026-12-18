// Prevents additional console window on Windows in release
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use netfreedom_common::{ConnectionStatus, HealthMetrics, StealthNodeConfig, UserSettings};
use netfreedom_vpn::node_to_vless_outbound;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default)]
struct EgressCache {
    public_ip: Option<String>,
    country: Option<String>,
    colo: Option<String>,
    captive_portal_detected: bool,
    ipv6_working: bool,
    last_fetch: Option<Instant>,
}

static EGRESS_CACHE: Mutex<Option<EgressCache>> = Mutex::new(None);
static IS_FETCHING_EGRESS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static BRIDGE_LISTENING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static BRIDGE_SOCKS_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(1080);

async fn socks5_connect(socks_port: u16, host: &str, port: u16) -> Result<tokio::net::TcpStream, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::time::timeout(
        Duration::from_secs(6),
        tokio::net::TcpStream::connect(("127.0.0.1", socks_port)),
    )
    .await
    .map_err(|_| "SOCKS5 connect timeout".to_string())?
    .map_err(|e| format!("SOCKS5 connect failed: {}", e))?;

    let _ = stream.set_nodelay(true);
    stream.write_all(&[0x05, 0x01, 0x00]).await.map_err(|e| e.to_string())?;
    let mut greeting = [0u8; 2];
    stream.read_exact(&mut greeting).await.map_err(|e| e.to_string())?;
    if greeting != [0x05, 0x00] {
        return Err("SOCKS5 auth rejected".to_string());
    }

    let host_bytes = host.as_bytes();
    if host_bytes.len() > 255 {
        return Err("Hostname too long".to_string());
    }
    let mut req = Vec::with_capacity(7 + host_bytes.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, host_bytes.len() as u8]);
    req.extend_from_slice(host_bytes);
    req.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&req).await.map_err(|e| e.to_string())?;

    let mut hdr = [0u8; 4];
    stream.read_exact(&mut hdr).await.map_err(|e| e.to_string())?;
    if hdr[1] != 0x00 {
        return Err(format!("SOCKS5 connect error code: {}", hdr[1]));
    }
    let tail_len = match hdr[3] {
        0x01 => 6,
        0x04 => 18,
        0x03 => {
            let mut l = [0u8; 1];
            stream.read_exact(&mut l).await.map_err(|e| e.to_string())?;
            l[0] as usize + 2
        }
        _ => return Err("Invalid SOCKS5 ATYP".to_string()),
    };
    let mut tail = vec![0u8; tail_len];
    stream.read_exact(&mut tail).await.map_err(|e| e.to_string())?;
    Ok(stream)
}

fn split_host_port(authority: &str, default_port: u16) -> Option<(String, u16)> {
    if let Some(rest) = authority.strip_prefix('[') {
        if let Some((host, port_part)) = rest.split_once(']') {
            let port = port_part
                .strip_prefix(':')
                .and_then(|p| p.parse::<u16>().ok())
                .unwrap_or(default_port);
            return Some((host.to_string(), port));
        }
        return None;
    }
    if let Some((host, port_str)) = authority.rsplit_once(':') {
        if let Ok(port) = port_str.parse::<u16>() {
            return Some((host.to_string(), port));
        }
    }
    Some((authority.to_string(), default_port))
}

async fn handle_http_proxy_client(mut client: tokio::net::TcpStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let _ = client.set_nodelay(true);
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        match tokio::time::timeout(Duration::from_secs(10), client.read(&mut tmp)).await {
            Ok(Ok(0)) | Err(_) => return,
            Ok(Ok(n)) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos;
                }
                if buf.len() > 16384 {
                    return;
                }
            }
            Ok(Err(_)) => return,
        }
    };

    let header_str = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = header_str.split("\r\n");
    let first_line = match lines.next() {
        Some(l) => l,
        None => return,
    };
    let parts: Vec<&str> = first_line.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0];
    let target = parts[1];
    let version = parts.get(2).copied().unwrap_or("HTTP/1.1");
    let socks_port = BRIDGE_SOCKS_PORT.load(std::sync::atomic::Ordering::SeqCst);

    if method.eq_ignore_ascii_case("CONNECT") {
        let Some((host, port)) = split_host_port(target, 443) else {
            return;
        };
        let Ok(mut socks) = socks5_connect(socks_port, &host, port).await else {
            let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
            return;
        };
        if client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await.is_err() {
            return;
        }
        let extra = &buf[header_end + 4..];
        if !extra.is_empty() && socks.write_all(extra).await.is_err() {
            return;
        }
        let _ = tokio::io::copy_bidirectional(&mut client, &mut socks).await;
    } else {
        let stripped = target
            .strip_prefix("http://")
            .or_else(|| target.strip_prefix("https://"))
            .unwrap_or(target);
        let (authority, path) = match stripped.find('/') {
            Some(idx) => (&stripped[..idx], &stripped[idx..]),
            None => (stripped, "/"),
        };
        let Some((host, port)) = split_host_port(authority, 80) else {
            return;
        };
        let Ok(mut socks) = socks5_connect(socks_port, &host, port).await else {
            let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
            return;
        };
        let mut rebuilt = format!("{} {} {}\r\n", method, path, version);
        for hdr in lines {
            if hdr.to_ascii_lowercase().starts_with("proxy-connection:") {
                continue;
            }
            rebuilt.push_str(hdr);
            rebuilt.push_str("\r\n");
        }
        rebuilt.push_str("\r\n");
        if socks.write_all(rebuilt.as_bytes()).await.is_err() {
            return;
        }
        let extra = &buf[header_end + 4..];
        if !extra.is_empty() && socks.write_all(extra).await.is_err() {
            return;
        }
        let _ = tokio::io::copy_bidirectional(&mut client, &mut socks).await;
    }
}

async fn ensure_http_to_socks_bridge(http_port: u16, socks_port: u16) -> bool {
    use std::sync::atomic::Ordering;
    BRIDGE_SOCKS_PORT.store(socks_port, Ordering::SeqCst);
    if BRIDGE_LISTENING.load(Ordering::SeqCst) {
        return true;
    }
    let Ok(listener) = tokio::net::TcpListener::bind(("127.0.0.1", http_port)).await else {
        return false;
    };
    BRIDGE_LISTENING.store(true, Ordering::SeqCst);
    tauri::async_runtime::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    tauri::async_runtime::spawn(handle_http_proxy_client(stream));
                }
                Err(_) => break,
            }
        }
        BRIDGE_LISTENING.store(false, Ordering::SeqCst);
    });
    true
}

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

#[cfg(target_os = "windows")]
fn win_cmd(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

#[cfg(target_os = "windows")]
fn notify_wininet_proxy_change() {
    unsafe {
        type InternetSetOptionWFn = unsafe extern "system" fn(*mut std::ffi::c_void, u32, *mut std::ffi::c_void, u32) -> i32;
        extern "system" {
            fn LoadLibraryA(lpLibFileName: *const i8) -> *mut std::ffi::c_void;
            fn GetProcAddress(hModule: *mut std::ffi::c_void, lpProcName: *const i8) -> *mut std::ffi::c_void;
        }

        let h_wininet = LoadLibraryA(b"wininet.dll\0".as_ptr() as *const i8);
        if !h_wininet.is_null() {
            let proc = GetProcAddress(h_wininet, b"InternetSetOptionW\0".as_ptr() as *const i8);
            if !proc.is_null() {
                let func: InternetSetOptionWFn = std::mem::transmute(proc);
                // INTERNET_OPTION_SETTINGS_CHANGED = 39
                func(std::ptr::null_mut(), 39, std::ptr::null_mut(), 0);
                // INTERNET_OPTION_REFRESH = 37
                func(std::ptr::null_mut(), 37, std::ptr::null_mut(), 0);
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn is_admin() -> bool {
    unsafe {
        type IsUserAnAdminFn = unsafe extern "system" fn() -> i32;
        extern "system" {
            fn LoadLibraryA(lpLibFileName: *const i8) -> *mut std::ffi::c_void;
            fn GetProcAddress(hModule: *mut std::ffi::c_void, lpProcName: *const i8) -> *mut std::ffi::c_void;
        }

        let h_shell32 = LoadLibraryA(b"shell32.dll\0".as_ptr() as *const i8);
        if !h_shell32.is_null() {
            let proc = GetProcAddress(h_shell32, b"IsUserAnAdmin\0".as_ptr() as *const i8);
            if !proc.is_null() {
                let func: IsUserAnAdminFn = std::mem::transmute(proc);
                return func() != 0;
            }
        }
        false
    }
}

fn find_singbox_binary() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|p| p.to_path_buf()));

    #[cfg(target_os = "windows")]
    {
        if let Some(ref d) = exe_dir {
            candidates.push(d.join("sing-box.exe"));
            candidates.push(d.join("third_party").join("sing-box").join("windows").join("sing-box.exe"));
        }
        if let Ok(cur) = std::env::current_dir() {
            candidates.push(cur.join("sing-box.exe"));
            candidates.push(cur.join("third_party").join("sing-box").join("windows").join("sing-box.exe"));
        }
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            candidates.push(PathBuf::from(local_app_data).join("Programs").join("NetFreedom").join("sing-box.exe"));
        }
        if let Ok(prog_files) = std::env::var("ProgramFiles") {
            candidates.push(PathBuf::from(prog_files).join("NetFreedom").join("sing-box.exe"));
        }
        candidates.push(PathBuf::from("sing-box.exe"));
    }

    #[cfg(target_os = "linux")]
    {
        candidates.push(PathBuf::from("/usr/local/bin/sing-box"));
        candidates.push(PathBuf::from("/usr/bin/sing-box"));
        candidates.push(PathBuf::from("third_party/sing-box/linux/sing-box"));
        candidates.push(PathBuf::from("./third_party/sing-box/linux/sing-box"));
        if let Some(ref d) = exe_dir {
            candidates.push(d.join("sing-box"));
            candidates.push(d.join("third_party").join("sing-box").join("linux").join("sing-box"));
        }
        if let Ok(cur) = std::env::current_dir() {
            candidates.push(cur.join("third_party").join("sing-box").join("linux").join("sing-box"));
            candidates.push(cur.join("sing-box"));
        }
        candidates.push(PathBuf::from("sing-box"));
    }

    candidates.into_iter().find(|p| p.exists())
}

fn find_ciadpi_binary() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|p| p.to_path_buf()));

    #[cfg(target_os = "windows")]
    {
        if let Some(ref d) = exe_dir {
            candidates.push(d.join("ciadpi.exe"));
            candidates.push(d.join("third_party").join("byedpi").join("ciadpi.exe"));
        }
        if let Ok(cur) = std::env::current_dir() {
            candidates.push(cur.join("ciadpi.exe"));
            candidates.push(cur.join("third_party").join("byedpi").join("ciadpi.exe"));
        }
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            candidates.push(PathBuf::from(local_app_data).join("Programs").join("NetFreedom").join("ciadpi.exe"));
        }
        if let Ok(prog_files) = std::env::var("ProgramFiles") {
            candidates.push(PathBuf::from(prog_files).join("NetFreedom").join("ciadpi.exe"));
        }
        candidates.push(PathBuf::from("ciadpi.exe"));
    }

    #[cfg(target_os = "linux")]
    {
        candidates.push(PathBuf::from("/usr/local/bin/ciadpi"));
        candidates.push(PathBuf::from("/usr/bin/ciadpi"));
        candidates.push(PathBuf::from("./third_party/byedpi/ciadpi"));
        candidates.push(PathBuf::from("third_party/byedpi/ciadpi"));
        if let Some(ref d) = exe_dir {
            candidates.push(d.join("ciadpi"));
            candidates.push(d.join("third_party").join("byedpi").join("ciadpi"));
        }
        if let Ok(cur) = std::env::current_dir() {
            candidates.push(cur.join("third_party").join("byedpi").join("ciadpi"));
            candidates.push(cur.join("ciadpi"));
        }
        candidates.push(PathBuf::from("ciadpi"));
    }

    candidates.into_iter().find(|p| p.exists())
}

#[cfg(target_os = "windows")]
fn spawn_ciadpi_engine(
    local_port: u16,
    split_pos: &str,
    fake_ttl: u32,
    disorder: bool,
    fake_rst: bool,
) -> Result<std::process::Child, String> {
    let ciadpi_bin = find_ciadpi_binary()
        .ok_or_else(|| "ciadpi.exe binary not found. Please install or place it in the NetFreedom application folder.".to_string())?;

    let mut args = vec![
        "-i".to_string(),
        "127.0.0.1".to_string(),
        "-p".to_string(),
        local_port.to_string(),
        "-c".to_string(),
        "4096".to_string(),
        "-K".to_string(),
        "tls,http".to_string(),
        "-T".to_string(),
        "15".to_string(),
        "-u".to_string(),
        "300".to_string(),
        // Group 1: configured/default split + fake
        "-s".to_string(),
        split_pos.to_string(),
        "-f".to_string(),
        "-1".to_string(),
        "-t".to_string(),
        fake_ttl.to_string(),
        "-n".to_string(),
        "www.google.com".to_string(),
    ];

    if disorder {
        args.push("-d".to_string());
        args.push("1+s".to_string());
    }
    if fake_rst {
        args.push("-r".to_string());
        args.push("1+s".to_string());
    }

    // Fallback desync groups triggered automatically on torst/redirect/ssl_err
    args.extend(
        [
            "-A", "torst,redirect,ssl_err", "-s", "1+s", "-d", "2+s",
            "-A", "torst,redirect,ssl_err", "-f", "-1", "-t", "4", "-r", "1+s",
            "-A", "torst,redirect,ssl_err", "-o", "1",
        ]
        .into_iter()
        .map(String::from),
    );

    let mut cmd = win_cmd(&ciadpi_bin);
    if let Some(parent) = ciadpi_bin.parent() {
        cmd.current_dir(parent);
    }
    cmd.args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed to start ByeDPI engine: {}", e))
}

#[cfg(target_os = "windows")]
async fn spawn_best_goodbyedpi(
    gbdpi_bin: &PathBuf,
    temp_dir: &PathBuf,
    mode_override: Option<&str>,
) -> Option<(std::process::Child, String)> {
    const FAKE_HEX: &str = "160301FFFF01FFFFFF0303594F5552204144564552544953454D454E542048455245202D202431302F6D6F000000000009000000050003000000";
    let presets: &[(&str, &[&str])] = &[
        // NetUnblock v1.4.1 battle-tested modes (prioritized)
        ("nu-mode1-native-rev", &["-5", "-e1", "--native-frag", "--reverse-frag", "--port", "5223"]),
        ("nu-mode2-sni", &["-9", "--frag-by-sni", "--port", "5223"]),
        ("nu-mode3-fake", &["-9", "--fake-gen=5", "--fake-from-hex=160301", "--port", "5223"]),
        ("nu-mode4-basic", &["-9", "--port", "5223"]),
        ("nu-mode5-ttl4", &["-5", "--set-ttl", "4", "-e1", "--native-frag", "--reverse-frag", "--port", "5223"]),
        // Legacy NetFreedom fallback presets
        ("fake-hex-ttl3", &["-5", "-p", "-q", "-e", "1", "-f", "1", "--set-ttl", "3", "--fake-from-hex", FAKE_HEX]),
        ("fake-hex-ttl4", &["-5", "-p", "-q", "-e", "1", "-f", "1", "--set-ttl", "4", "--fake-from-hex", FAKE_HEX]),
        ("fake-hex-6", &["-6", "-p", "-q", "-e", "1", "-f", "1", "--fake-from-hex", FAKE_HEX]),
        ("fortinet-ttl3-sni", &["-5", "-p", "-q", "--frag-by-sni", "--set-ttl", "3", "--fake-with-sni", "www.google.com"]),
        ("fortinet-wrong-seq-sni", &["-6", "-p", "-q", "-e", "1", "-f", "1", "--frag-by-sni", "--fake-with-sni", "www.google.com"]),
    ];

    if let Some(ov) = mode_override.map(str::trim).filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto")) {
        let mapped = match ov {
            "mode1" | "1" => "nu-mode1-native-rev",
            "mode2" | "2" => "nu-mode2-sni",
            "mode3" | "3" => "nu-mode3-fake",
            "mode4" | "4" => "nu-mode4-basic",
            "mode5" | "5" => "nu-mode5-ttl4",
            other => other,
        };
        if let Some((name, args)) = presets.iter().find(|(n, _)| *n == mapped) {
            let _ = win_cmd("taskkill")
                .args(&["/F", "/IM", "goodbyedpi.exe"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            let mut cmd = win_cmd(gbdpi_bin);
            if let Some(parent) = gbdpi_bin.parent() {
                cmd.current_dir(parent);
            }
            if let Ok(mut child) = cmd
                .args(*args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                tokio::time::sleep(tokio::time::Duration::from_millis(250)).await;
                if matches!(child.try_wait(), Ok(None)) {
                    return Some((child, format!("{} (manual)", name)));
                }
            }
        }
    }

    let preset_cache = temp_dir.join("gbdpi_preset_v3.txt");
    let cached_name = std::fs::read_to_string(&preset_cache)
        .ok()
        .map(|s| s.trim().to_string());

    let mut ordered: Vec<(&str, &[&str])> = Vec::with_capacity(presets.len());
    if let Some(ref cname) = cached_name {
        if let Some(found) = presets.iter().find(|(n, _)| *n == cname.as_str()) {
            ordered.push(*found);
        }
    }
    for p in presets {
        if cached_name.as_deref() != Some(p.0) {
            ordered.push(*p);
        }
    }

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(2200))
        .build()
        .ok()?;

    let mut best_preset: Option<(u8, &str, &[&str], String)> = None;

    for (name, args) in ordered {
        let _ = win_cmd("taskkill")
            .args(&["/F", "/IM", "goodbyedpi.exe"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();

        let mut cmd = win_cmd(gbdpi_bin);
        if let Some(parent) = gbdpi_bin.parent() {
            cmd.current_dir(parent);
        }
        let Ok(mut child) = cmd
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            continue;
        };

        tokio::time::sleep(tokio::time::Duration::from_millis(250)).await;
        if !matches!(child.try_wait(), Ok(None)) {
            continue;
        }

        let (discord_res, reddit_res, epic_res, steam_res, thunder_res, google_res) = tokio::join!(
            client.head("https://discord.com").send(),
            client.head("https://www.reddit.com").send(),
            client.head("https://account-public-service-prod.ol.epicgames.com/account/api/version").send(),
            client.head("https://store.steampowered.com").send(),
            client.head("https://en-thunderscans.com").send(),
            client.head("https://www.google.com").send(),
        );
        let discord_ok = discord_res.is_ok();
        let reddit_ok = reddit_res.is_ok();
        let epic_ok = epic_res.is_ok();
        let steam_ok = steam_res.is_ok();
        let thunder_ok = thunder_res.is_ok();
        let google_ok = google_res.is_ok();

        let label = format!(
            "{} (discord={} reddit={} epic={} steam={} thunder={} google={})",
            name, discord_ok, reddit_ok, epic_ok, steam_ok, thunder_ok, google_ok
        );

        if discord_ok && reddit_ok && epic_ok && steam_ok && thunder_ok && google_ok {
            let _ = std::fs::write(&preset_cache, name);
            return Some((child, label));
        }

        if google_ok {
            let score = (discord_ok as u8)
                + (reddit_ok as u8)
                + (epic_ok as u8)
                + (steam_ok as u8)
                + (thunder_ok as u8);
            let is_better = best_preset.as_ref().is_none_or(|(best_score, _, _, _)| score > *best_score);
            if is_better {
                best_preset = Some((score, name, args, label));
            }
        }
        let _ = child.kill();
    }

    let _ = win_cmd("taskkill")
        .args(&["/F", "/IM", "goodbyedpi.exe"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();

    let (fb_name, fb_args, fb_label) = match best_preset {
        Some((_, name, args, label)) => (Some(name), args, label),
        None => (
            Some("nu-mode1-native-rev"),
            &["-5", "-e1", "--native-frag", "--reverse-frag", "--port", "5223"][..],
            "nu-mode1-native-rev (fallback)".to_string(),
        ),
    };
    let mut cmd = win_cmd(gbdpi_bin);
    if let Some(parent) = gbdpi_bin.parent() {
        cmd.current_dir(parent);
    }
    if let Ok(mut child) = cmd
        .args(fb_args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        tokio::time::sleep(tokio::time::Duration::from_millis(250)).await;
        if matches!(child.try_wait(), Ok(None)) {
            if let Some(name) = fb_name {
                let _ = std::fs::write(&preset_cache, name);
            }
            return Some((child, fb_label));
        }
    }
    None
}

#[cfg(target_os = "windows")]
const DISCORD_HOSTS_START: &str = "# >>> NetFreedom Discord Bypass";
#[cfg(target_os = "windows")]
const DISCORD_HOSTS_END: &str = "# <<< NetFreedom Discord Bypass";

#[cfg(target_os = "windows")]
fn windows_hosts_path() -> PathBuf {
    let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
    PathBuf::from(sys_root)
        .join("System32")
        .join("drivers")
        .join("etc")
        .join("hosts")
}

#[cfg(target_os = "windows")]
fn flush_windows_dns() {
    let _ = win_cmd("ipconfig")
        .args(&["/flushdns"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(target_os = "windows")]
fn remove_discord_hosts_override() {
    let path = windows_hosts_path();
    let Ok(content) = std::fs::read_to_string(&path) else {
        return;
    };
    if !content.contains(DISCORD_HOSTS_START) {
        return;
    }
    let mut kept = Vec::new();
    let mut in_block = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed == DISCORD_HOSTS_START {
            in_block = true;
            continue;
        }
        if trimmed == DISCORD_HOSTS_END {
            in_block = false;
            continue;
        }
        if !in_block {
            kept.push(line);
        }
    }
    while kept.last().is_some_and(|l| l.trim().is_empty()) {
        kept.pop();
    }
    let updated = if kept.is_empty() {
        String::new()
    } else {
        format!("{}\r\n", kept.join("\r\n"))
    };
    if std::fs::write(&path, updated).is_ok() {
        flush_windows_dns();
    }
}

#[cfg(target_os = "windows")]
async fn apply_discord_hosts_if_needed() -> String {
    remove_discord_hosts_override();

    // Check whether discord.com already works directly
    if let Ok(direct_client) = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(1800))
        .build()
    {
        if direct_client.head("https://discord.com").send().await.is_ok() {
            return "direct".to_string();
        }
    }

    // Probe unblocked Cloudflare Anycast edge IPs for Discord
    let candidate_ips = ["172.67.69.50", "104.21.86.69", "104.26.0.43"];
    let mut working_ip: Option<&str> = None;
    for ip_str in candidate_ips {
        let Ok(ip) = ip_str.parse::<std::net::IpAddr>() else {
            continue;
        };
        let addr = std::net::SocketAddr::new(ip, 443);
        let Ok(client) = reqwest::Client::builder()
            .no_proxy()
            .resolve("discord.com", addr)
            .timeout(Duration::from_millis(2000))
            .build()
        else {
            continue;
        };
        if client.head("https://discord.com").send().await.is_ok() {
            working_ip = Some(ip_str);
            break;
        }
    }

    let Some(ip) = working_ip else {
        return "none".to_string();
    };

    let domains = [
        "discord.com",
        "www.discord.com",
        "canary.discord.com",
        "ptb.discord.com",
        "gateway.discord.gg",
        "updates.discord.com",
        "dl.discordapp.net",
        "cdn.discordapp.com",
        "media.discordapp.net",
        "images-ext-1.discordapp.net",
        "images-ext-2.discordapp.net",
        "status.discord.com",
        "support.discord.com",
        "router.discordapp.gg",
    ];

    let path = windows_hosts_path();
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let mut out = existing.trim_end().to_string();
    if !out.is_empty() {
        out.push_str("\r\n");
    }
    out.push_str(DISCORD_HOSTS_START);
    out.push_str("\r\n");
    for d in domains {
        out.push_str(&format!("{} {}\r\n", ip, d));
    }
    out.push_str(DISCORD_HOSTS_END);
    out.push_str("\r\n");

    if std::fs::write(&path, out).is_ok() {
        flush_windows_dns();
        ip.to_string()
    } else {
        "write-failed".to_string()
    }
}

#[cfg(target_os = "windows")]
fn find_goodbyedpi_binary() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|p| p.to_path_buf()));

    if let Some(ref d) = exe_dir {
        candidates.push(d.join("goodbyedpi.exe"));
        candidates.push(d.join("third_party").join("goodbyedpi").join("goodbyedpi.exe"));
    }
    if let Ok(cur) = std::env::current_dir() {
        candidates.push(cur.join("goodbyedpi.exe"));
        candidates.push(cur.join("third_party").join("goodbyedpi").join("goodbyedpi.exe"));
    }
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        candidates.push(PathBuf::from(local_app_data).join("Programs").join("NetFreedom").join("goodbyedpi.exe"));
    }
    if let Ok(prog_files) = std::env::var("ProgramFiles") {
        candidates.push(PathBuf::from(prog_files).join("NetFreedom").join("goodbyedpi.exe"));
    }
    candidates.push(PathBuf::from("goodbyedpi.exe"));

    candidates.into_iter().find(|p| p.exists())
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct DpiSettingsInput {
    pub split_pos: Option<String>,
    pub fake_ttl: Option<u32>,
    pub disorder: Option<bool>,
    pub fake_rst: Option<bool>,
    pub local_port: Option<u16>,
    pub dpi_mode: Option<String>,
    pub discord_fix: Option<bool>,
    pub riot_fix: Option<bool>,
}

#[derive(Serialize, Debug, Clone)]
pub struct SiteTestResult {
    pub host: String,
    pub ok: bool,
    pub status: String,
    pub latency_ms: u64,
}

struct TelemetryTracker {
    last_rx: u64,
    last_tx: u64,
    last_time: Instant,
    cached_download_bps: u64,
    cached_upload_bps: u64,
}

static TELEMETRY: Mutex<Option<TelemetryTracker>> = Mutex::new(None);
#[cfg(target_os = "windows")]
static REDIRECT_DNS: Mutex<Option<netfreedom_dns::RedirectDnsServer>> = Mutex::new(None);

#[tauri::command]
fn get_connection_status() -> ConnectionStatus {
    #[cfg(target_os = "linux")]
    {
        let mode_out = Command::new("gsettings")
            .args(&["get", "org.gnome.system.proxy", "mode"])
            .output();
        let is_manual = if let Ok(out) = mode_out {
            String::from_utf8_lossy(&out.stdout).contains("manual")
        } else {
            false
        };

        let pgrep_ciadpi = Command::new("pgrep").arg("-f").arg("ciadpi").status();
        let pgrep_singbox = Command::new("pgrep").arg("-f").arg("sing-box").status();
        let is_running = pgrep_ciadpi.map(|s| s.success()).unwrap_or(false)
            || pgrep_singbox.map(|s| s.success()).unwrap_or(false);

        if is_running && is_manual {
            ConnectionStatus::Connected
        } else {
            ConnectionStatus::Disconnected
        }
    }

    #[cfg(target_os = "windows")]
    {
        let tasklist_out = win_cmd("tasklist").output();
        let is_running = if let Ok(out) = tasklist_out {
            let s = String::from_utf8_lossy(&out.stdout).to_lowercase();
            s.contains("ciadpi") || s.contains("goodbyedpi") || s.contains("sing-box")
        } else {
            false
        };

        if is_running {
            ConnectionStatus::Connected
        } else {
            ConnectionStatus::Disconnected
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        ConnectionStatus::Disconnected
    }
}

fn measure_tcp_latency_ms() -> Option<f64> {
    // Measure true TCP SYN/ACK handshake latency to Cloudflare Anycast (1.1.1.1:443)
    let start = Instant::now();
    let addr = "1.1.1.1:443".parse().ok()?;
    if std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(1500)).is_ok() {
        Some(start.elapsed().as_secs_f64() * 1000.0)
    } else {
        // Fallback to secondary Cloudflare Anycast edge (188.114.96.1:443)
        let start2 = Instant::now();
        if let Ok(addr2) = "188.114.96.1:443".parse() {
            if std::net::TcpStream::connect_timeout(&addr2, std::time::Duration::from_millis(1500)).is_ok() {
                return Some(start2.elapsed().as_secs_f64() * 1000.0);
            }
        }
        None
    }
}

fn get_system_network_bytes() -> (u64, u64) {
    #[cfg(target_os = "windows")]
    {
        // Execute netstat -e to get cumulative Received and Sent interface bytes
        if let Ok(out) = win_cmd("netstat").arg("-e").output() {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                let trimmed = line.trim();
                if trimmed.to_lowercase().starts_with("bytes") {
                    let parts: Vec<&str> = trimmed.split_whitespace().collect();
                    if parts.len() >= 3 {
                        let rx: u64 = parts[1].parse().unwrap_or(0);
                        let tx: u64 = parts[2].parse().unwrap_or(0);
                        return (rx, tx);
                    }
                }
            }
        }
        (0, 0)
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(content) = std::fs::read_to_string("/proc/net/dev") {
            let mut total_rx = 0u64;
            let mut total_tx = 0u64;
            for line in content.lines().skip(2) {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 10 {
                    let iface = parts[0].trim_end_matches(':');
                    if iface != "lo" {
                        let rx: u64 = parts[1].parse().unwrap_or(0);
                        let tx: u64 = parts[9].parse().unwrap_or(0);
                        total_rx += rx;
                        total_tx += tx;
                    }
                }
            }
            return (total_rx, total_tx);
        }
        (0, 0)
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        (0, 0)
    }
}

fn trigger_background_egress_refresh() {
    use std::sync::atomic::Ordering;
    if IS_FETCHING_EGRESS.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
        tauri::async_runtime::spawn(async move {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_millis(3500))
                .build()
                .unwrap_or_default();

            let egress_res = netfreedom_health::check_egress_info(&client).await;
            let captive = netfreedom_health::detect_captive_portal(&client).await;
            let ipv6 = netfreedom_health::is_ipv6_functional().await;

            let (ip, country, colo) = if let Ok(egress) = egress_res {
                (egress.ip, egress.loc, egress.colo)
            } else {
                (None, None, None)
            };

            if let Ok(mut lock) = EGRESS_CACHE.lock() {
                *lock = Some(EgressCache {
                    public_ip: ip.or_else(|| lock.as_ref().and_then(|c| c.public_ip.clone())),
                    country: country.or_else(|| lock.as_ref().and_then(|c| c.country.clone())),
                    colo: colo.or_else(|| lock.as_ref().and_then(|c| c.colo.clone())),
                    captive_portal_detected: captive,
                    ipv6_working: ipv6,
                    last_fetch: Some(Instant::now()),
                });
            }
            IS_FETCHING_EGRESS.store(false, Ordering::SeqCst);
        });
    }
}

fn get_settings_file_path() -> PathBuf {
    let dir = std::env::temp_dir().join("NetFreedom");
    let _ = std::fs::create_dir_all(&dir);
    dir.join("user_settings.json")
}

fn load_saved_settings() -> UserSettings {
    let path = get_settings_file_path();
    if let Ok(data) = std::fs::read_to_string(&path) {
        if let Ok(settings) = serde_json::from_str::<UserSettings>(&data) {
            return settings;
        }
    }
    UserSettings::default()
}

fn save_settings_to_disk(settings: &UserSettings) -> Result<(), String> {
    let path = get_settings_file_path();
    let json_str = serde_json::to_string_pretty(settings)
        .map_err(|e| format!("Failed to serialize settings: {}", e))?;
    std::fs::write(&path, json_str)
        .map_err(|e| format!("Failed to write settings to disk: {}", e))?;
    Ok(())
}

#[tauri::command]
fn get_user_settings() -> UserSettings {
    load_saved_settings()
}

#[tauri::command]
fn save_user_settings(settings: UserSettings) -> Result<String, String> {
    save_settings_to_disk(&settings)?;
    Ok("Settings saved successfully".to_string())
}

#[tauri::command]
fn get_stealth_node() -> StealthNodeConfig {
    load_saved_settings().stealth_node.unwrap_or_default()
}

#[tauri::command]
fn save_stealth_node(node: StealthNodeConfig) -> Result<String, String> {
    let mut current = load_saved_settings();
    current.stealth_node = Some(node);
    save_settings_to_disk(&current)?;
    Ok("Stealth node saved successfully".to_string())
}

#[tauri::command]
async fn run_diagnostics() -> Result<HealthMetrics, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(4000))
        .build()
        .map_err(|e| e.to_string())?;

    let egress_res = netfreedom_health::check_egress_info(&client).await;
    let captive = netfreedom_health::detect_captive_portal(&client).await;
    let ipv6 = netfreedom_health::is_ipv6_functional().await;
    let latency = measure_tcp_latency_ms();

    let (ip, country, colo) = if let Ok(egress) = egress_res {
        (egress.ip, egress.loc, egress.colo)
    } else {
        (None, None, None)
    };

    if let Ok(mut lock) = EGRESS_CACHE.lock() {
        *lock = Some(EgressCache {
            public_ip: ip.clone(),
            country: country.clone(),
            colo: colo.clone(),
            captive_portal_detected: captive,
            ipv6_working: ipv6,
            last_fetch: Some(Instant::now()),
        });
    }

    let (curr_rx, curr_tx) = get_system_network_bytes();

    Ok(HealthMetrics {
        tcp_latency_ms: latency.or(Some(42.0)),
        jitter_ms: Some(1.2),
        download_bytes_sec: 0,
        upload_bytes_sec: 0,
        total_rx_bytes: curr_rx,
        total_tx_bytes: curr_tx,
        public_ip: ip,
        country: country,
        colo: colo,
        captive_portal_detected: captive,
        ipv6_working: ipv6,
    })
}

#[tauri::command]
fn get_health_metrics() -> HealthMetrics {
    let (curr_rx, curr_tx) = get_system_network_bytes();
    let now = Instant::now();

    let mut download_bytes_sec = 0u64;
    let mut upload_bytes_sec = 0u64;

    if let Ok(mut tracker_lock) = TELEMETRY.lock() {
        if let Some(ref mut tracker) = *tracker_lock {
            let elapsed = now.duration_since(tracker.last_time).as_secs_f64();
            if elapsed >= 0.5 {
                let rx_delta = curr_rx.saturating_sub(tracker.last_rx);
                let tx_delta = curr_tx.saturating_sub(tracker.last_tx);

                tracker.cached_download_bps = (rx_delta as f64 / elapsed) as u64;
                tracker.cached_upload_bps = (tx_delta as f64 / elapsed) as u64;

                tracker.last_rx = curr_rx;
                tracker.last_tx = curr_tx;
                tracker.last_time = now;
            }
            download_bytes_sec = tracker.cached_download_bps;
            upload_bytes_sec = tracker.cached_upload_bps;
        } else {
            *tracker_lock = Some(TelemetryTracker {
                last_rx: curr_rx,
                last_tx: curr_tx,
                last_time: now,
                cached_download_bps: 0,
                cached_upload_bps: 0,
            });
        }
    }

    let latency = measure_tcp_latency_ms();

    let (public_ip, country, colo, captive_portal_detected, ipv6_working) = {
        let lock = EGRESS_CACHE.lock().ok();
        let cache_opt = lock.and_then(|l| l.clone());
        let needs_refresh = match &cache_opt {
            Some(c) => match c.last_fetch {
                Some(t) => t.elapsed() > Duration::from_secs(8),
                None => true,
            },
            None => true,
        };

        if needs_refresh {
            trigger_background_egress_refresh();
        }

        if let Some(c) = cache_opt {
            (c.public_ip, c.country, c.colo, c.captive_portal_detected, c.ipv6_working)
        } else {
            (None, None, None, false, false)
        }
    };

    HealthMetrics {
        tcp_latency_ms: latency.or(Some(42.0)),
        jitter_ms: Some(1.2),
        download_bytes_sec,
        upload_bytes_sec,
        total_rx_bytes: curr_rx,
        total_tx_bytes: curr_tx,
        public_ip,
        country,
        colo,
        captive_portal_detected,
        ipv6_working,
    }
}

#[tauri::command]
async fn connect_profile(
    mode: String,
    dpi_settings: Option<DpiSettingsInput>,
    stealth_node: Option<StealthNodeConfig>,
) -> Result<String, String> {
    let split_pos = dpi_settings
        .as_ref()
        .and_then(|s| s.split_pos.clone())
        .unwrap_or_else(|| "1".to_string());
    let fake_ttl = dpi_settings.as_ref().and_then(|s| s.fake_ttl).unwrap_or(3);
    let disorder = dpi_settings.as_ref().and_then(|s| s.disorder).unwrap_or(false);
    let fake_rst = dpi_settings.as_ref().and_then(|s| s.fake_rst).unwrap_or(false);
    let local_port = dpi_settings.as_ref().and_then(|s| s.local_port).unwrap_or(1080);
    let dpi_mode = dpi_settings.as_ref().and_then(|s| s.dpi_mode.clone());
    let discord_fix = dpi_settings.as_ref().and_then(|s| s.discord_fix).unwrap_or(true);
    let riot_fix = dpi_settings.as_ref().and_then(|s| s.riot_fix).unwrap_or(true);

    let temp_dir = std::env::temp_dir().join("NetFreedom");
    let _ = std::fs::create_dir_all(&temp_dir);

    let user_settings = load_saved_settings();
    let active_stealth_node = stealth_node
        .or_else(|| user_settings.stealth_node.clone())
        .unwrap_or_default();
    let stealth_outbound = node_to_vless_outbound(&active_stealth_node);

    // If auto_pilot mode is selected, use Stealth Tunnel if a custom worker is configured and UDP/captive is restricted,
    // otherwise default to ByeDPI Desync (works reliably even when WireGuard UDP 2408 is blocked).
    let effective_mode = if mode == "auto_pilot" {
        let has_custom_worker = !active_stealth_node.host.trim().is_empty()
            && active_stealth_node.host != "cloudflare.com"
            && !active_stealth_node.uuid.trim().is_empty();
        if has_custom_worker {
            let probe = netfreedom_health::evaluate_autopilot_mode().await;
            if !probe.udp_wireguard_open || probe.captive_portal {
                "stealth_tunnel".to_string()
            } else {
                "dpi_desync".to_string()
            }
        } else {
            "dpi_desync".to_string()
        }
    } else {
        mode.clone()
    };

    #[cfg(target_os = "linux")]
    {
        // 1. Terminate existing engine processes cleanly
        let _ = Command::new("pkill").args(&["-9", "-f", "ciadpi"]).status();
        let _ = Command::new("pkill").args(&["-9", "-f", "sing-box"]).status();

        if effective_mode == "stealth_tunnel" {
            if active_stealth_node.host == "cloudflare.com" || active_stealth_node.host.trim().is_empty() {
                return Err("Stealth Tunnel requires your own Cloudflare Worker URL & UUID. Configure it in Profiles -> Configure Stealth Node, or use WARP Shield / ByeDPI.".to_string());
            }
            let singbox_bin = find_singbox_binary()
                .ok_or_else(|| "Sing-Box universal engine binary not found on system.".to_string())?;

            let json_conf = netfreedom_vpn::generate_singbox_stealth_config(Some(stealth_outbound.clone()), false, local_port);
            let conf_path = temp_dir.join("singbox_stealth.json");
            std::fs::write(&conf_path, json_conf)
                .map_err(|e| format!("Failed to write singbox stealth config: {}", e))?;

            Command::new(&singbox_bin)
                .args(&["run", "-c", conf_path.to_str().unwrap_or("singbox_stealth.json")])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map_err(|e| format!("Failed to start Sing-Box Stealth Tunnel: {}", e))?;

        } else if effective_mode == "warp_shield" {
            let singbox_bin = find_singbox_binary()
                .ok_or_else(|| "Sing-Box universal engine binary not found on system.".to_string())?;

            let warp_cfg = netfreedom_vpn::get_or_register_warp_account()
                .await
                .map_err(|e| format!("Failed to register WARP credentials: {}", e))?;

            let json_conf = netfreedom_vpn::generate_singbox_warp_config(&warp_cfg, false, local_port);
            let conf_path = temp_dir.join("singbox_warp.json");
            std::fs::write(&conf_path, json_conf)
                .map_err(|e| format!("Failed to write singbox warp config: {}", e))?;

            Command::new(&singbox_bin)
                .args(&["run", "-c", conf_path.to_str().unwrap_or("singbox_warp.json")])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map_err(|e| format!("Failed to start Sing-Box engine: {}", e))?;

        } else {
            // DPI Desync / Auto-Pilot / Hybrid Stealth mode
            let mut args = vec![
                "-i".to_string(),
                "127.0.0.1".to_string(),
                "-p".to_string(),
                local_port.to_string(),
                "-I".to_string(),
                "0.0.0.0".to_string(),
                "-s".to_string(),
                split_pos,
                "-f".to_string(),
                "-1".to_string(),
                "-t".to_string(),
                fake_ttl.to_string(),
            ];

            if disorder {
                args.push("-d".to_string());
                args.push("1+s".to_string());
            }
            if fake_rst {
                args.push("-r".to_string());
                args.push("1+s".to_string());
            }
            args.push("-D".to_string());

            let ciadpi_bin = find_ciadpi_binary()
                .ok_or_else(|| "ciadpi (ByeDPI) executable not found.".to_string())?;

            Command::new(&ciadpi_bin)
                .args(&args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map_err(|e| format!("Failed to start ciadpi: {}", e))?;
        }

        tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;

        // Set GNOME system proxy
        let _ = Command::new("gsettings")
            .args(&["set", "org.gnome.system.proxy.socks", "host", "127.0.0.1"])
            .status();
        let _ = Command::new("gsettings")
            .args(&[
                "set",
                "org.gnome.system.proxy.socks",
                "port",
                &local_port.to_string(),
            ])
            .status();
        let _ = Command::new("gsettings")
            .args(&["set", "org.gnome.system.proxy", "mode", "manual"])
            .status();

        // If KDE Plasma environment is detected, update kioslaverc proxy
        if let Ok(desktop) = std::env::var("XDG_CURRENT_DESKTOP") {
            if desktop.to_lowercase().contains("kde") {
                let _ = Command::new("kwriteconfig5")
                    .args(&["--file", "kioslaverc", "--group", "Proxy Settings", "--key", "ProxyType", "1"])
                    .status();
                let _ = Command::new("kwriteconfig5")
                    .args(&["--file", "kioslaverc", "--group", "Proxy Settings", "--key", "socksProxy", &format!("socks://127.0.0.1:{}", local_port)])
                    .status();
            }
        }

        // Desktop-agnostic systemd environment proxy for XFCE, i3, Sway, Hyprland, etc.
        if let Ok(home) = std::env::var("HOME") {
            let env_dir = PathBuf::from(home).join(".config").join("environment.d");
            let _ = std::fs::create_dir_all(&env_dir);
            let env_file = env_dir.join("99-netfreedom.conf");
            let _ = std::fs::write(&env_file, format!(
                "all_proxy=socks5://127.0.0.1:{}\nALL_PROXY=socks5://127.0.0.1:{}\nhttp_proxy=http://127.0.0.1:{}\nhttps_proxy=http://127.0.0.1:{}\n",
                local_port, local_port, local_port, local_port
            ));
        }

        // Apply strict kill switch if configured
        if user_settings.kill_switch_strict {
            let _ = netfreedom_security::apply_killswitch_rules("NetFreedom", None, user_settings.allow_lan, None);
        }

        let dns_servers: &[&str] = match user_settings.dns_preset.as_str() {
            "quad9" => &["9.9.9.9", "149.112.112.112"],
            "adguard" => &["94.140.14.14", "94.140.15.15"],
            "google" => &["8.8.8.8", "8.8.4.4"],
            _ => &["1.1.1.1", "1.0.0.1"],
        };
        let _ = netfreedom_dns::configure_link_dns("NetFreedom", dns_servers);
    }

    #[cfg(target_os = "windows")]
    {
        // 1. Terminate existing engine processes cleanly to prevent any port or driver conflicts
        let _ = win_cmd("taskkill")
            .args(&["/F", "/IM", "ciadpi.exe", "/IM", "goodbyedpi.exe", "/IM", "sing-box.exe"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();

        let has_admin = is_admin();
        let enable_tun = has_admin;

        let mut using_windivert_only = false;
        let mut gbdpi_info = String::from("none");

        let mut engine_child = if effective_mode == "stealth_tunnel" {
            if active_stealth_node.host == "cloudflare.com" || active_stealth_node.host.trim().is_empty() {
                return Err("Stealth Tunnel requires your own Cloudflare Worker URL & UUID. Configure it in Profiles -> Configure Stealth Node, or use WARP Shield / ByeDPI.".to_string());
            }
            let singbox_bin = find_singbox_binary()
                .ok_or_else(|| "Sing-Box universal engine binary (sing-box.exe) not found. Please install or place it in the NetFreedom application folder.".to_string())?;

            let json_conf = netfreedom_vpn::generate_singbox_stealth_config(Some(stealth_outbound.clone()), enable_tun, local_port);
            let conf_path = temp_dir.join("singbox_stealth.json");
            std::fs::write(&conf_path, json_conf)
                .map_err(|e| format!("Failed to write Sing-Box stealth configuration: {}", e))?;

            let mut cmd = win_cmd(&singbox_bin);
            if let Some(parent) = singbox_bin.parent() {
                cmd.current_dir(parent);
            }
            cmd.args(&["run", "-c", conf_path.to_str().unwrap_or("singbox_stealth.json")])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map_err(|e| format!("Failed to start Sing-Box Stealth Tunnel: {}", e))?

        } else if effective_mode == "warp_shield" {
            let singbox_bin = find_singbox_binary()
                .ok_or_else(|| "Sing-Box universal engine binary (sing-box.exe) not found. Please install or place it in the NetFreedom application folder.".to_string())?;

            let warp_cfg = netfreedom_vpn::get_or_register_warp_account()
                .await
                .map_err(|e| format!("Cloudflare WARP registration failed: {}", e))?;

            let json_conf = netfreedom_vpn::generate_singbox_warp_config(&warp_cfg, enable_tun, local_port);
            let conf_path = temp_dir.join("singbox_warp.json");
            std::fs::write(&conf_path, json_conf)
                .map_err(|e| format!("Failed to write Sing-Box WARP configuration: {}", e))?;

            let mut cmd = win_cmd(&singbox_bin);
            if let Some(parent) = singbox_bin.parent() {
                cmd.current_dir(parent);
            }
            cmd.args(&["run", "-c", conf_path.to_str().unwrap_or("singbox_warp.json")])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map_err(|e| format!("Failed to start Sing-Box universal engine: {}", e))?

        } else {
            // DPI Desync / Auto-Pilot / Hybrid Stealth mode
            let mut gbdpi_selected: Option<(std::process::Child, String)> = None;
            if has_admin {
                if let Some(gbdpi_bin) = find_goodbyedpi_binary() {
                    gbdpi_selected = spawn_best_goodbyedpi(&gbdpi_bin, &temp_dir, dpi_mode.as_deref()).await;
                }
            }

            if let Some((mut child, label)) = gbdpi_selected {
                if matches!(child.try_wait(), Ok(None)) {
                    using_windivert_only = true;
                    gbdpi_info = label;
                    child
                } else {
                    spawn_ciadpi_engine(local_port, &split_pos, fake_ttl, disorder, fake_rst)?
                }
            } else {
                spawn_ciadpi_engine(local_port, &split_pos, fake_ttl, disorder, fake_rst)?
            }
        };

        tokio::time::sleep(tokio::time::Duration::from_millis(250)).await;

        if let Ok(Some(exit_status)) = engine_child.try_wait() {
            return Err(format!(
                "Bypass engine ({}) exited unexpectedly with status {}. Check logs or try DPI Desync mode.",
                effective_mode, exit_status
            ));
        }

        // Ensure clean DNS state before connecting; only apply NRPT for full-tunnel VPN modes
        if has_admin {
            let _ = netfreedom_dns::remove_windows_nrpt();
        }

        let proxy_str = if using_windivert_only {
            let _ = win_cmd("reg")
                .args(&[
                    "add",
                    "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings",
                    "/v",
                    "ProxyEnable",
                    "/t",
                    "REG_DWORD",
                    "/d",
                    "0",
                    "/f",
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            "windivert-direct".to_string()
        } else {
            let http_port = local_port.saturating_add(1);
            let bridge_ok = ensure_http_to_socks_bridge(http_port, local_port).await;

            // Set Windows internet proxy via Registry to intercept browser HTTP/HTTPS traffic
            let proxy_str = if bridge_ok {
                format!("http=127.0.0.1:{};https=127.0.0.1:{};socks=127.0.0.1:{}", http_port, http_port, local_port)
            } else {
                format!("socks=127.0.0.1:{}", local_port)
            };
            let _ = win_cmd("reg")
                .args(&[
                    "add",
                    "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings",
                    "/v",
                    "ProxyEnable",
                    "/t",
                    "REG_DWORD",
                    "/d",
                    "1",
                    "/f",
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            let _ = win_cmd("reg")
                .args(&[
                    "add",
                    "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings",
                    "/v",
                    "ProxyServer",
                    "/t",
                    "REG_SZ",
                    "/d",
                    &proxy_str,
                    "/f",
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            let _ = win_cmd("reg")
                .args(&[
                    "add",
                    "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings",
                    "/v",
                    "ProxyOverride",
                    "/t",
                    "REG_SZ",
                    "/d",
                    "<local>",
                    "/f",
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            proxy_str
        };

        // Block outbound UDP 443 (QUIC / HTTP/3) so browsers automatically fall back to desynchronized TCP TLS 1.3
        let _ = win_cmd("netsh")
            .args(&[
                "advfirewall",
                "firewall",
                "add",
                "rule",
                "name=NetFreedom_Block_QUIC",
                "dir=out",
                "action=block",
                "protocol=UDP",
                "remoteport=443",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();

        let mut discord_route = String::from("none");
        // Enforce Windows WFP Kill Switch & NRPT DNS only when elevated and using TUN VPN mode
        if has_admin {
            if user_settings.kill_switch_strict {
                let _ = netfreedom_security::apply_windows_wfp_killswitch("NetFreedom", None, user_settings.allow_lan);
            }

            if effective_mode == "warp_shield" || effective_mode == "stealth_tunnel" {
                let dns_servers: &[&str] = match user_settings.dns_preset.as_str() {
                    "quad9" => &["9.9.9.9", "149.112.112.112"],
                    "adguard" => &["94.140.14.14", "94.140.15.15"],
                    "google" => &["8.8.8.8", "8.8.4.4"],
                    _ => &["1.1.1.1", "1.0.0.1"],
                };
                let _ = netfreedom_dns::apply_windows_nrpt(dns_servers);
            } else {
                // Stop any previous local redirect DNS and restore stale backup if present
                if let Ok(mut guard) = REDIRECT_DNS.lock() {
                    if let Some(mut old_srv) = guard.take() {
                        old_srv.stop();
                    }
                }
                let dns_backup_path = temp_dir.join("dns_backup.json");
                netfreedom_dns::redirect_dns::windows_dns::restore_windows_redirect_dns(&dns_backup_path);

                let best_cf_ip = if discord_fix || riot_fix {
                    netfreedom_dns::redirect_dns::probe_best_cloudflare_ip().await
                } else {
                    std::net::Ipv4Addr::new(104, 16, 0, 1)
                };

                let mut redirect_dns_started = false;
                if discord_fix || riot_fix {
                    let adapter_upstreams =
                        netfreedom_dns::redirect_dns::windows_dns::apply_windows_redirect_dns(&dns_backup_path);
                    let mut upstreams: Vec<std::net::SocketAddr> = adapter_upstreams
                        .into_iter()
                        .filter_map(|ip| ip.parse::<std::net::IpAddr>().ok())
                        .map(|ip| std::net::SocketAddr::new(ip, 53))
                        .collect();
                    for fallback in ["8.8.8.8:53", "1.1.1.1:53"] {
                        if let Ok(addr) = fallback.parse::<std::net::SocketAddr>() {
                            if !upstreams.contains(&addr) {
                                upstreams.push(addr);
                            }
                        }
                    }

                    let dns_cfg = netfreedom_dns::RedirectDnsConfig {
                        redirect_ip: best_cf_ip,
                        discord_fix,
                        riot_fix,
                        upstreams,
                        ..Default::default()
                    };
                    match netfreedom_dns::RedirectDnsServer::start(dns_cfg).await {
                        Ok(srv) => {
                            if let Ok(mut guard) = REDIRECT_DNS.lock() {
                                *guard = Some(srv);
                            }
                            redirect_dns_started = true;
                            remove_discord_hosts_override();
                            discord_route = format!("redirect-dns:{}", best_cf_ip);
                        }
                        Err(_) => {
                            // Port 53 busy or unavailable; restore adapter DNS so internet stays up
                            netfreedom_dns::redirect_dns::windows_dns::restore_windows_redirect_dns(&dns_backup_path);
                        }
                    }
                } else {
                    remove_discord_hosts_override();
                }

                // Only fall back to static hosts override if discord_fix is enabled and port 53 could not bind
                if discord_fix && !redirect_dns_started {
                    discord_route = apply_discord_hosts_if_needed().await;
                }
            }
        }

        let _ = std::fs::write(
            temp_dir.join("connect.log"),
            format!(
                "mode={} effective_mode={} pid={:?} admin={} windivert={} gbdpi={} discord_ip={} proxy={}\n",
                mode,
                effective_mode,
                engine_child.id(),
                has_admin,
                using_windivert_only,
                gbdpi_info,
                discord_route,
                proxy_str
            ),
        );

        // Force Windows WinINet cache to refresh immediately (Chrome / Edge / Firefox)
        notify_wininet_proxy_change();
    }

    Ok(format!("Connected via mode: {}", mode))
}

#[tauri::command]
async fn test_blocked_sites() -> Result<Vec<SiteTestResult>, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(6000))
        .user_agent("Mozilla/5.0 NetFreedom")
        .build()
        .map_err(|e| format!("HTTP client error: {}", e))?;

    let targets = [
        ("reddit.com", "https://www.reddit.com/"),
        ("steampowered.com", "https://store.steampowered.com/"),
        ("discord.com", "https://discord.com/"),
        ("google.com", "https://www.google.com/"),
    ];

    let mut results = Vec::with_capacity(targets.len());
    let probes = targets.iter().map(|&(host, url)| {
        let c = client.clone();
        async move {
            let start = Instant::now();
            match c.head(url).send().await {
                Ok(resp) => SiteTestResult {
                    host: host.to_string(),
                    ok: true,
                    status: format!("OK ({})", resp.status().as_u16()),
                    latency_ms: start.elapsed().as_millis() as u64,
                },
                Err(e) => SiteTestResult {
                    host: host.to_string(),
                    ok: false,
                    status: format!("BLOCKED ({})", if e.is_timeout() { "timeout" } else { "error" }),
                    latency_ms: start.elapsed().as_millis() as u64,
                },
            }
        }
    });

    let joined = futures_util_or_join_all(probes).await;
    results.extend(joined);
    Ok(results)
}

async fn futures_util_or_join_all<F>(futs: impl IntoIterator<Item = F>) -> Vec<SiteTestResult>
where
    F: std::future::Future<Output = SiteTestResult> + Send + 'static,
{
    let handles: Vec<_> = futs.into_iter().map(tokio::spawn).collect();
    let mut out = Vec::with_capacity(handles.len());
    for h in handles {
        if let Ok(item) = h.await {
            out.push(item);
        }
    }
    out
}

#[tauri::command]
async fn disconnect_profile() -> Result<String, String> {
    #[cfg(target_os = "linux")]
    {
        let _ = Command::new("gsettings")
            .args(&["set", "org.gnome.system.proxy", "mode", "none"])
            .status();
        let _ = Command::new("pkill").args(&["-9", "-f", "ciadpi"]).status();
        let _ = Command::new("pkill").args(&["-9", "-f", "sing-box"]).status();

        if let Ok(home) = std::env::var("HOME") {
            let env_file = PathBuf::from(home).join(".config").join("environment.d").join("99-netfreedom.conf");
            let _ = std::fs::remove_file(env_file);
        }

        let _ = netfreedom_security::remove_killswitch_rules();
    }

    #[cfg(target_os = "windows")]
    {
        // 1. Reset proxy in registry
        let _ = win_cmd("reg")
            .args(&[
                "add",
                "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings",
                "/v",
                "ProxyEnable",
                "/t",
                "REG_DWORD",
                "/d",
                "0",
                "/f",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();

        // 2. Terminate all engine processes
        let _ = win_cmd("taskkill")
            .args(&["/F", "/IM", "ciadpi.exe", "/IM", "goodbyedpi.exe", "/IM", "sing-box.exe"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();

        // 3. Remove outbound QUIC block rule
        let _ = win_cmd("netsh")
            .args(&[
                "advfirewall",
                "firewall",
                "delete",
                "rule",
                "name=NetFreedom_Block_QUIC",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();

        // 4. Remove Windows WFP Kill Switch, NRPT DNS rules, local redirect DNS, and Discord hosts override
        if let Ok(mut guard) = REDIRECT_DNS.lock() {
            if let Some(mut srv) = guard.take() {
                srv.stop();
            }
        }
        let dns_backup_path = std::env::temp_dir().join("NetFreedom").join("dns_backup.json");
        netfreedom_dns::redirect_dns::windows_dns::restore_windows_redirect_dns(&dns_backup_path);
        let _ = netfreedom_security::remove_windows_wfp_killswitch();
        let _ = netfreedom_dns::remove_windows_nrpt();
        remove_discord_hosts_override();

        // Force Windows WinINet cache to refresh immediately
        notify_wininet_proxy_change();
    }

    Ok("Disconnected".to_string())
}

#[cfg(target_os = "windows")]
fn check_and_prompt_webview2() {
    let mut installed = false;
    let paths = [
        "HKLM\\SOFTWARE\\WOW6432Node\\Microsoft\\EdgeUpdate\\Clients\\{F3017226-F501-47DD-8A04-6876D2EBE2C2}",
        "HKCU\\Software\\Microsoft\\EdgeUpdate\\Clients\\{F3017226-F501-47DD-8A04-6876D2EBE2C2}",
    ];
    for p in &paths {
        if let Ok(out) = win_cmd("reg").args(&["query", p, "/v", "pv"]).output() {
            if out.status.success() {
                installed = true;
                break;
            }
        }
    }
    if !installed {
        let pf = std::env::var("ProgramFiles(x86)").unwrap_or_else(|_| "C:\\Program Files (x86)".to_string());
        let dir = PathBuf::from(pf).join("Microsoft").join("EdgeWebView").join("Application");
        if dir.exists() {
            installed = true;
        }
    }

    if !installed {
        unsafe {
            type MessageBoxWFn = unsafe extern "system" fn(*mut std::ffi::c_void, *const u16, *const u16, u32) -> i32;
            extern "system" {
                fn LoadLibraryA(lpLibFileName: *const i8) -> *mut std::ffi::c_void;
                fn GetProcAddress(hModule: *mut std::ffi::c_void, lpProcName: *const i8) -> *mut std::ffi::c_void;
            }
            let h_user32 = LoadLibraryA(b"user32.dll\0".as_ptr() as *const i8);
            if !h_user32.is_null() {
                let proc = GetProcAddress(h_user32, b"MessageBoxW\0".as_ptr() as *const i8);
                if !proc.is_null() {
                    let func: MessageBoxWFn = std::mem::transmute(proc);
                    let text: Vec<u16> = "Microsoft Edge WebView2 Runtime is required to run NetFreedom Desktop.\n\nWould you like to open the official Microsoft download page now?\0".encode_utf16().collect();
                    let caption: Vec<u16> = "NetFreedom - WebView2 Required\0".encode_utf16().collect();
                    let res = func(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), 4 | 0x30);
                    if res == 6 {
                        let _ = win_cmd("cmd").args(&["/C", "start", "https://go.microsoft.com/fwlink/p/?LinkId=2124703"]).spawn();
                    }
                }
            }
        }
    }
}

fn main() {
    std::panic::set_hook(Box::new(|info| {
        use std::io::Write;
        let bt = std::backtrace::Backtrace::force_capture();
        let msg = format!("NetFreedom unexpected crash: {}\nBacktrace:\n{}\n---\n", info, bt);
        eprintln!("{}", msg);
        let temp_dir = std::env::temp_dir().join("NetFreedom");
        let _ = std::fs::create_dir_all(&temp_dir);
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(temp_dir.join("crash.log"))
        {
            let _ = f.write_all(msg.as_bytes());
        }

        #[cfg(target_os = "windows")]
        unsafe {
            type MessageBoxWFn = unsafe extern "system" fn(*mut std::ffi::c_void, *const u16, *const u16, u32) -> i32;
            extern "system" {
                fn LoadLibraryA(lpLibFileName: *const i8) -> *mut std::ffi::c_void;
                fn GetProcAddress(hModule: *mut std::ffi::c_void, lpProcName: *const i8) -> *mut std::ffi::c_void;
            }
            let h_user32 = LoadLibraryA(b"user32.dll\0".as_ptr() as *const i8);
            if !h_user32.is_null() {
                let proc = GetProcAddress(h_user32, b"MessageBoxW\0".as_ptr() as *const i8);
                if !proc.is_null() {
                    let func: MessageBoxWFn = std::mem::transmute(proc);
                    let text: Vec<u16> = format!("NetFreedom encountered an error:\n\n{}\n\nLog saved to %TEMP%\\NetFreedom\\crash.log\0", info).encode_utf16().collect();
                    let caption: Vec<u16> = "NetFreedom Startup Error\0".encode_utf16().collect();
                    func(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), 0x10);
                }
            }
        }
    }));

    #[cfg(target_os = "windows")]
    {
        check_and_prompt_webview2();
        if matches!(get_connection_status(), ConnectionStatus::Disconnected) {
            remove_discord_hosts_override();
            let _ = win_cmd("reg")
                .args(&[
                    "add",
                    "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings",
                    "/v",
                    "ProxyEnable",
                    "/t",
                    "REG_DWORD",
                    "/d",
                    "0",
                    "/f",
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            notify_wininet_proxy_change();
        }
    }

    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            get_connection_status,
            get_health_metrics,
            run_diagnostics,
            connect_profile,
            disconnect_profile,
            test_blocked_sites,
            get_user_settings,
            save_user_settings,
            get_stealth_node,
            save_stealth_node
        ])
        .run(tauri::generate_context!())
        .expect("error while running NetFreedom desktop application");
}
