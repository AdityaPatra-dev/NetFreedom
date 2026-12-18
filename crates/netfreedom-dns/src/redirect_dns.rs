use anyhow::Result;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

pub const DISCORD_SUFFIXES: &[&str] = &[
    "discord.com",
    "discord.gg",
    "discord.media",
    "discordapp.com",
    "discordapp.net",
    "discord.dev",
    "discord.new",
    "discord.co",
];

pub const RIOT_SUFFIXES: &[&str] = &["riotcdn.net"];

pub const CLOUDFLARE_EDGE_CANDIDATES: &[Ipv4Addr] = &[
    Ipv4Addr::new(104, 16, 0, 1),
    Ipv4Addr::new(172, 67, 69, 50),
    Ipv4Addr::new(104, 21, 86, 69),
    Ipv4Addr::new(104, 26, 0, 43),
    Ipv4Addr::new(104, 16, 132, 229),
];

/// Concurrently probes candidate Cloudflare Anycast IPs on TCP 443 and returns
/// the fastest reachable one (falling back to 104.16.0.1 if all fail).
pub async fn probe_best_cloudflare_ip() -> Ipv4Addr {
    let mut handles = Vec::with_capacity(CLOUDFLARE_EDGE_CANDIDATES.len());
    for &ip in CLOUDFLARE_EDGE_CANDIDATES {
        handles.push(tokio::spawn(async move {
            let start = Instant::now();
            let addr = SocketAddr::new(IpAddr::V4(ip), 443);
            match tokio::time::timeout(Duration::from_millis(1500), tokio::net::TcpStream::connect(addr)).await {
                Ok(Ok(_)) => Some((start.elapsed(), ip)),
                _ => None,
            }
        }));
    }

    let mut best: Option<(Duration, Ipv4Addr)> = None;
    for h in handles {
        if let Ok(Some((elapsed, ip))) = h.await {
            if best.is_none_or(|(b_dur, _)| elapsed < b_dur) {
                best = Some((elapsed, ip));
            }
        }
    }
    best.map(|(_, ip)| ip).unwrap_or(Ipv4Addr::new(104, 16, 0, 1))
}

#[derive(Debug, Clone)]
pub struct RedirectDnsConfig {
    pub bind_addr: SocketAddr,
    pub redirect_ip: Ipv4Addr,
    pub discord_fix: bool,
    pub riot_fix: bool,
    pub upstreams: Vec<SocketAddr>,
}

impl Default for RedirectDnsConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 53),
            redirect_ip: Ipv4Addr::new(104, 16, 0, 1),
            discord_fix: true,
            riot_fix: true,
            upstreams: vec![
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 53),
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 53),
            ],
        }
    }
}

pub struct RedirectDnsServer {
    local_addr: SocketAddr,
    running: Arc<AtomicBool>,
    task: Option<JoinHandle<()>>,
}

impl RedirectDnsServer {
    /// Starts the local redirecting and parallel-racing DNS server.
    pub async fn start(config: RedirectDnsConfig) -> Result<Self> {
        let socket = Arc::new(UdpSocket::bind(config.bind_addr).await?);
        let local_addr = socket.local_addr()?;
        let running = Arc::new(AtomicBool::new(true));
        let running_loop = running.clone();
        let cfg = Arc::new(config);

        info!("RedirectDnsServer listening on {}", local_addr);

        let task = tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            while running_loop.load(Ordering::Relaxed) {
                let recv = tokio::time::timeout(
                    Duration::from_millis(500),
                    socket.recv_from(&mut buf),
                )
                .await;

                let (len, peer) = match recv {
                    Ok(Ok(res)) => res,
                    Ok(Err(e)) => {
                        if running_loop.load(Ordering::Relaxed) {
                            debug!("RedirectDnsServer recv error: {}", e);
                        }
                        continue;
                    }
                    Err(_) => continue,
                };

                let pkt = buf[..len].to_vec();
                let sock = socket.clone();
                let cfg_req = cfg.clone();
                tokio::spawn(async move {
                    handle_dns_packet(sock, pkt, peer, cfg_req).await;
                });
            }
        });

        Ok(Self {
            local_addr,
            running,
            task: Some(task),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(handle) = self.task.take() {
            handle.abort();
        }
    }
}

impl Drop for RedirectDnsServer {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn handle_dns_packet(
    server_sock: Arc<UdpSocket>,
    pkt: Vec<u8>,
    client: SocketAddr,
    cfg: Arc<RedirectDnsConfig>,
) {
    if let Some((name, qtype, qend)) = parse_dns_question(&pkt) {
        let matched = (cfg.discord_fix && matches_suffix(&name, DISCORD_SUFFIXES))
            || (cfg.riot_fix && matches_suffix(&name, RIOT_SUFFIXES));
        if matched {
            let resp = build_redirect_answer(&pkt, qend, qtype, cfg.redirect_ip);
            let _ = server_sock.send_to(&resp, client).await;
            return;
        }
    }

    // Parallel upstream racing: race UDP-53 upstreams and DoH (TCP 443) simultaneously
    let udp_fut = race_upstreams(&pkt, &cfg.upstreams);
    let doh_fut = race_doh_upstreams(&pkt);
    let resp = tokio::select! {
        r = udp_fut => match r {
            Some(v) => Some(v),
            None => race_doh_upstreams(&pkt).await,
        },
        r = doh_fut => match r {
            Some(v) => Some(v),
            None => race_upstreams(&pkt, &cfg.upstreams).await,
        },
    };
    if let Some(resp) = resp {
        let _ = server_sock.send_to(&resp, client).await;
    } else {
        warn!("All upstream DNS and DoH servers timed out for query");
    }
}

async fn race_doh_upstreams(pkt: &[u8]) -> Option<Vec<u8>> {
    if pkt.len() < 12 {
        return None;
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(2500))
        .build()
        .ok()?;
    let urls = [
        "https://1.1.1.1/dns-query",
        "https://8.8.8.8/dns-query",
        "https://9.9.9.9/dns-query",
    ];
    let mut handles = Vec::with_capacity(urls.len());
    for url in urls {
        let c = client.clone();
        let body = pkt.to_vec();
        let id0 = pkt[0];
        let id1 = pkt[1];
        handles.push(tokio::spawn(async move {
            let res = c
                .post(url)
                .header("Content-Type", "application/dns-message")
                .header("Accept", "application/dns-message")
                .body(body)
                .send()
                .await
                .ok()?;
            if !res.status().is_success() {
                return None;
            }
            let bytes = res.bytes().await.ok()?;
            if bytes.len() >= 12 && bytes[0] == id0 && bytes[1] == id1 {
                Some(bytes.to_vec())
            } else {
                None
            }
        }));
    }
    for h in handles {
        if let Ok(Some(ans)) = h.await {
            return Some(ans);
        }
    }
    None
}

async fn race_upstreams(pkt: &[u8], upstreams: &[SocketAddr]) -> Option<Vec<u8>> {
    if pkt.len() < 12 || upstreams.is_empty() {
        return None;
    }

    let sock = UdpSocket::bind("0.0.0.0:0").await.ok()?;
    let mut rbuf = [0u8; 4096];

    for _attempt in 0..2 {
        for up in upstreams {
            let _ = sock.send_to(pkt, up).await;
        }

        let deadline = Instant::now() + Duration::from_millis(2000);
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, sock.recv_from(&mut rbuf)).await {
                Ok(Ok((m, from))) => {
                    if m < 12 || rbuf[0] != pkt[0] || rbuf[1] != pkt[1] {
                        continue;
                    }
                    if !upstreams.iter().any(|u| u.ip() == from.ip()) {
                        continue;
                    }
                    return Some(rbuf[..m].to_vec());
                }
                Ok(Err(_)) => continue,
                Err(_) => break,
            }
        }
    }

    None
}

/// Parses the first question's QNAME (lowercased), QTYPE, and end offset from a DNS packet.
pub fn parse_dns_question(pkt: &[u8]) -> Option<(String, u16, usize)> {
    if pkt.len() < 17 {
        return None;
    }
    let mut labels = Vec::new();
    let mut off = 12usize;

    while off < pkt.len() && pkt[off] != 0 {
        let len = pkt[off] as usize;
        if len > 63 || off + 1 + len > pkt.len() {
            return None;
        }
        let label = std::str::from_utf8(&pkt[off + 1..off + 1 + len]).ok()?;
        labels.push(label.to_ascii_lowercase());
        off += 1 + len;
    }

    off += 1; // skip null terminator
    if off + 4 > pkt.len() {
        return None;
    }
    let qtype = u16::from_be_bytes([pkt[off], pkt[off + 1]]);
    let qend = off + 4;
    Some((labels.join("."), qtype, qend))
}

/// Returns true if `name` equals or is a subdomain of any suffix in `suffixes`.
pub fn matches_suffix(name: &str, suffixes: &[&str]) -> bool {
    let lower = name.to_ascii_lowercase();
    suffixes.iter().any(|&s| {
        lower == s
            || (lower.len() > s.len()
                && lower.ends_with(s)
                && lower.as_bytes()[lower.len() - s.len() - 1] == b'.')
    })
}

/// Builds a DNS response for a redirected domain:
/// - QTYPE A (1): 1 answer record pointing to `ip` (TTL 60s)
/// - QTYPE AAAA (28) / others: NOERROR with 0 answers (forces IPv4)
pub fn build_redirect_answer(query: &[u8], qend: usize, qtype: u16, ip: Ipv4Addr) -> Vec<u8> {
    let is_a = qtype == 1;
    let mut resp = Vec::with_capacity(qend + if is_a { 16 } else { 0 });
    resp.extend_from_slice(&query[..2]); // Transaction ID
    resp.extend_from_slice(&[0x81, 0x80]); // Standard query response, NOERROR
    resp.extend_from_slice(&[
        0,
        1, // QDCOUNT = 1
        0,
        if is_a { 1 } else { 0 }, // ANCOUNT
        0,
        0, // NSCOUNT
        0,
        0, // ARCOUNT
    ]);
    resp.extend_from_slice(&query[12..qend]); // Question section

    if is_a {
        // Pointer to QNAME at offset 12 (0xC00C), Type A (1), Class IN (1), TTL 60s, RDLENGTH 4
        resp.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
        resp.extend_from_slice(&ip.octets());
    }

    resp
}

#[cfg(target_os = "windows")]
pub mod windows_dns {
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::process::Command;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// Switches active physical Windows adapters' IPv4 DNS to 127.0.0.1 (preserving a backup
    /// JSON file so original static/DHCP DNS can be restored cleanly on disconnect).
    /// Returns the discovered upstream DNS servers from those adapters.
    pub fn apply_windows_redirect_dns(backup_path: &Path) -> Vec<String> {
        let backup_str = backup_path.to_string_lossy().replace('\'', "''");
        let ps_script = format!(
            r#"$ErrorActionPreference = 'SilentlyContinue'
$bakPath = '{bak}'
$adapters = Get-NetAdapter | Where-Object {{ $_.Status -eq 'Up' -and $_.InterfaceDescription -notmatch 'Loopback|Wintun|WireGuard|TAP|Tunnel' }}
$bak = @{{}}
if (Test-Path $bakPath) {{
    try {{ $bak = Get-Content $bakPath -Raw | ConvertFrom-Json -AsHashtable }} catch {{ $bak = @{{}} }}
}}
$upstreams = New-Object System.Collections.Generic.List[string]
foreach ($a in $adapters) {{
    $idx = $a.ifIndex
    $key = [string]$a.InterfaceGuid
    $cur = (Get-DnsClientServerAddress -InterfaceIndex $idx -AddressFamily IPv4).ServerAddresses
    foreach ($d in $cur) {{
        if ($d -and $d -ne '127.0.0.1' -and -not $upstreams.Contains($d)) {{ $upstreams.Add($d) }}
    }}
    if (-not $bak.ContainsKey($key)) {{
        $regPath = "HKLM:\SYSTEM\CurrentControlSet\Services\Tcpip\Parameters\Interfaces\$key"
        $ns = (Get-ItemProperty -Path $regPath -Name NameServer).NameServer
        $alreadyLoopback = $cur -contains '127.0.0.1'
        if (-not $alreadyLoopback -and $ns) {{
            $bak[$key] = "static:" + ($ns -replace ' ', ',')
        }} else {{
            $bak[$key] = "dhcp"
        }}
    }}
    $fallback = ($cur | Where-Object {{ $_ -ne '127.0.0.1' }} | Select-Object -First 1)
    if (-not $fallback) {{ $fallback = '8.8.8.8' }}
    Set-DnsClientServerAddress -InterfaceIndex $idx -ServerAddresses @('127.0.0.1', $fallback)
}}
$bak | ConvertTo-Json -Compress | Set-Content -Path $bakPath -Encoding UTF8
ipconfig /flushdns | Out-Null
$upstreams -join ','"#,
            bak = backup_str
        );

        let out = Command::new("powershell")
            .creation_flags(CREATE_NO_WINDOW)
            .args(["-NoProfile", "-NonInteractive", "-Command", &ps_script])
            .output();

        match out {
            Ok(res) => {
                let text = String::from_utf8_lossy(&res.stdout);
                text.trim()
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            }
            Err(_) => Vec::new(),
        }
    }

    /// Restores Windows adapter DNS from `backup_path` and flushes the resolver cache.
    pub fn restore_windows_redirect_dns(backup_path: &Path) {
        if !backup_path.exists() {
            return;
        }
        let backup_str = backup_path.to_string_lossy().replace('\'', "''");
        let ps_script = format!(
            r#"$ErrorActionPreference = 'SilentlyContinue'
$bakPath = '{bak}'
if (-not (Test-Path $bakPath)) {{ exit 0 }}
$bak = Get-Content $bakPath -Raw | ConvertFrom-Json
foreach ($a in Get-NetAdapter) {{
    $key = [string]$a.InterfaceGuid
    $val = $bak.$key
    if (-not $val) {{ continue }}
    if ($val -like 'static:*') {{
        $addrs = $val.Substring(7).Split(',') | Where-Object {{ $_ }}
        if ($addrs.Count -gt 0) {{
            Set-DnsClientServerAddress -InterfaceIndex $a.ifIndex -ServerAddresses $addrs
        }}
    }} else {{
        Set-DnsClientServerAddress -InterfaceIndex $a.ifIndex -ResetServerAddresses
    }}
}}
Remove-Item $bakPath -Force
ipconfig /flushdns | Out-Null"#,
            bak = backup_str
        );

        let _ = Command::new("powershell")
            .creation_flags(CREATE_NO_WINDOW)
            .args(["-NoProfile", "-NonInteractive", "-Command", &ps_script])
            .status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_query(id: [u8; 2], domain: &str, qtype: u16) -> Vec<u8> {
        let mut pkt = Vec::new();
        pkt.extend_from_slice(&id);
        pkt.extend_from_slice(&[0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        for label in domain.split('.') {
            pkt.push(label.len() as u8);
            pkt.extend_from_slice(label.as_bytes());
        }
        pkt.push(0);
        pkt.extend_from_slice(&qtype.to_be_bytes());
        pkt.extend_from_slice(&[0x00, 0x01]); // IN
        pkt
    }

    #[test]
    fn test_matches_suffix() {
        assert!(matches_suffix("discord.com", DISCORD_SUFFIXES));
        assert!(matches_suffix("c-1234-abcd.discord.media", DISCORD_SUFFIXES));
        assert!(matches_suffix("ASSETS.RIOTCDN.NET", RIOT_SUFFIXES));
        assert!(!matches_suffix("notdiscord.com", DISCORD_SUFFIXES));
        assert!(!matches_suffix("google.com", DISCORD_SUFFIXES));
    }

    #[test]
    fn test_parse_and_build_redirect_answer() {
        let q_a = make_query([0x12, 0x34], "gateway.discord.gg", 1);
        let (name, qtype, qend) = parse_dns_question(&q_a).expect("parse A query");
        assert_eq!(name, "gateway.discord.gg");
        assert_eq!(qtype, 1);

        let ip = Ipv4Addr::new(104, 16, 0, 1);
        let resp_a = build_redirect_answer(&q_a, qend, qtype, ip);
        assert_eq!(&resp_a[0..2], &[0x12, 0x34]);
        assert_eq!(resp_a[7], 1); // ANCOUNT = 1
        assert_eq!(&resp_a[resp_a.len() - 4..], &[104, 16, 0, 1]);

        let q_aaaa = make_query([0xAB, 0xCD], "c-123.discord.media", 28);
        let (_, qtype6, qend6) = parse_dns_question(&q_aaaa).expect("parse AAAA query");
        let resp_aaaa = build_redirect_answer(&q_aaaa, qend6, qtype6, ip);
        assert_eq!(resp_aaaa[7], 0); // ANCOUNT = 0 (empty NOERROR)
    }

    #[tokio::test]
    async fn test_redirect_dns_server_local_and_upstream_race() {
        // Mock upstream DNS server that echoes back a canned A record
        let upstream = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 512];
            if let Ok((len, peer)) = upstream.recv_from(&mut buf).await {
                let mut resp = buf[..len].to_vec();
                resp[2] = 0x81;
                resp[3] = 0x80;
                resp[7] = 1;
                resp.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 93, 184, 216, 34]);
                let _ = upstream.send_to(&resp, peer).await;
            }
        });

        let cfg = RedirectDnsConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            redirect_ip: Ipv4Addr::new(104, 16, 0, 1),
            discord_fix: true,
            riot_fix: true,
            upstreams: vec![upstream_addr],
        };
        let mut srv = RedirectDnsServer::start(cfg).await.unwrap();
        let srv_addr = srv.local_addr();

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();

        // 1. Redirected Discord A query
        let q1 = make_query([0x01, 0x02], "c-999.discord.media", 1);
        client.send_to(&q1, srv_addr).await.unwrap();
        let mut buf = [0u8; 512];
        let (n1, _) = client.recv_from(&mut buf).await.unwrap();
        assert_eq!(&buf[n1 - 4..n1], &[104, 16, 0, 1]);

        // 2. Upstream-raced non-Discord query
        let q2 = make_query([0x03, 0x04], "example.com", 1);
        client.send_to(&q2, srv_addr).await.unwrap();
        let (n2, _) = client.recv_from(&mut buf).await.unwrap();
        assert_eq!(&buf[n2 - 4..n2], &[93, 184, 216, 34]);

        srv.stop();
    }
}
