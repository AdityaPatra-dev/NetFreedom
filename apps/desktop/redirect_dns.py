import select
import socket
import threading
import time
from typing import Optional, Sequence, Tuple

DISCORD_SUFFIXES = (
    "discord.com",
    "discord.gg",
    "discord.media",
    "discordapp.com",
    "discordapp.net",
    "discord.dev",
    "discord.new",
    "discord.co",
)

RIOT_SUFFIXES = ("riotcdn.net",)


def parse_dns_question(pkt: bytes) -> Optional[Tuple[str, int, int]]:
    """Parses the first question's (name, qtype, qend) from a raw DNS query packet."""
    if len(pkt) < 17:
        return None
    labels = []
    off = 12
    while off < len(pkt) and pkt[off] != 0:
        ln = pkt[off]
        if ln > 63 or off + 1 + ln > len(pkt):
            return None
        try:
            labels.append(pkt[off + 1 : off + 1 + ln].decode("ascii").lower())
        except UnicodeDecodeError:
            return None
        off += 1 + ln
    off += 1
    if off + 4 > len(pkt):
        return None
    qtype = (pkt[off] << 8) | pkt[off + 1]
    qend = off + 4
    return ".".join(labels), qtype, qend


def matches_suffix(name: str, suffixes: Sequence[str]) -> bool:
    lower = name.lower()
    return any(lower == s or lower.endswith("." + s) for s in suffixes)


def _skip_dns_name(pkt: bytes, off: int) -> Optional[int]:
    """Advances `off` past a DNS name (supporting compression pointers)."""
    jumps = 0
    while off < len(pkt):
        ln = pkt[off]
        if ln == 0:
            return off + 1
        if (ln & 0xC0) == 0xC0:
            return off + 2 if off + 2 <= len(pkt) else None
        if ln > 63 or off + 1 + ln > len(pkt):
            return None
        off += 1 + ln
        jumps += 1
        if jumps > 128:
            return None
    return None


def extract_first_ipv4_from_dns(resp: bytes) -> Optional[str]:
    """Parses a raw DNS response and returns the first A (IPv4) answer address."""
    if len(resp) < 12 or (resp[3] & 0x0F) != 0:
        return None
    qdcount = (resp[4] << 8) | resp[5]
    ancount = (resp[6] << 8) | resp[7]
    if ancount == 0:
        return None

    off = 12
    for _ in range(qdcount):
        nxt = _skip_dns_name(resp, off)
        if nxt is None or nxt + 4 > len(resp):
            return None
        off = nxt + 4

    for _ in range(ancount):
        nxt = _skip_dns_name(resp, off)
        if nxt is None or nxt + 10 > len(resp):
            return None
        rtype = (resp[nxt] << 8) | resp[nxt + 1]
        rclass = (resp[nxt + 2] << 8) | resp[nxt + 3]
        rdlen = (resp[nxt + 8] << 8) | resp[nxt + 9]
        rdata_off = nxt + 10
        if rdata_off + rdlen > len(resp):
            return None
        if rtype == 1 and rclass == 1 and rdlen == 4:
            return socket.inet_ntoa(resp[rdata_off : rdata_off + 4])
        off = rdata_off + rdlen
    return None


def probe_best_cloudflare_ip(
    candidates: Sequence[str] = (
        "104.16.0.1",
        "172.67.69.50",
        "104.21.86.69",
        "104.26.0.43",
        "104.16.132.229",
    ),
    timeout_s: float = 1.5,
) -> str:
    """Concurrently probes Cloudflare Anycast IPs on TCP 443 and returns the fastest reachable one."""
    import concurrent.futures

    def _probe(ip: str) -> Tuple[float, str]:
        t0 = time.monotonic()
        try:
            with socket.create_connection((ip, 443), timeout=timeout_s):
                return (time.monotonic() - t0, ip)
        except OSError:
            return (9999.0, ip)

    with concurrent.futures.ThreadPoolExecutor(max_workers=len(candidates)) as pool:
        best_t, best_ip = min(pool.map(_probe, candidates), key=lambda x: x[0])
        return best_ip if best_t < 9999.0 else candidates[0]


def build_redirect_answer(query: bytes, qend: int, qtype: int, redirect_ip: str = "104.16.0.1") -> bytes:
    """Builds a DNS NOERROR response: A -> redirect_ip (TTL 60s), AAAA/other -> 0 answers."""
    is_a = qtype == 1
    resp = bytearray()
    resp.extend(query[:2])  # Transaction ID
    resp.extend(b"\x81\x80")  # Standard response, NOERROR
    resp.extend(bytes([0, 1, 0, 1 if is_a else 0, 0, 0, 0, 0]))
    resp.extend(query[12:qend])
    if is_a:
        resp.extend(b"\xC0\x0C\x00\x01\x00\x01\x00\x00\x00\x3C\x00\x04")
        resp.extend(socket.inet_aton(redirect_ip))
    return bytes(resp)


def query_doh_parallel(
    pkt: bytes,
    doh_urls: Sequence[str] = (
        "https://1.1.1.1/dns-query",
        "https://8.8.8.8/dns-query",
        "https://9.9.9.9/dns-query",
    ),
    timeout_s: float = 2.5,
) -> Optional[bytes]:
    """Races DNS-over-HTTPS (RFC 8484) endpoints over TCP 443 and returns the first valid reply."""
    import concurrent.futures
    import urllib.request

    if len(pkt) < 12 or not doh_urls:
        return None

    def _ask(url: str) -> Optional[bytes]:
        try:
            req = urllib.request.Request(
                url,
                data=pkt,
                method="POST",
                headers={
                    "Content-Type": "application/dns-message",
                    "Accept": "application/dns-message",
                },
            )
            with urllib.request.urlopen(req, timeout=timeout_s) as resp:
                if resp.status == 200:
                    data = resp.read()
                    if len(data) >= 12 and data[0] == pkt[0] and data[1] == pkt[1]:
                        return data
        except Exception:
            pass
        return None

    pool = concurrent.futures.ThreadPoolExecutor(max_workers=len(doh_urls))
    futures = [pool.submit(_ask, u) for u in doh_urls]
    try:
        for fut in concurrent.futures.as_completed(futures, timeout=timeout_s + 0.5):
            try:
                res = fut.result()
                if res is not None:
                    pool.shutdown(wait=False, cancel_futures=True)
                    return res
            except Exception:
                pass
    except concurrent.futures.TimeoutError:
        pass
    pool.shutdown(wait=False, cancel_futures=True)
    return None


def race_upstreams(pkt: bytes, upstreams: Sequence[str], timeout_ms: int = 2000) -> Optional[bytes]:
    """Races UDP-53 upstreams and DoH (TCP 443) in parallel, returning the first valid reply."""
    import concurrent.futures

    if len(pkt) < 12:
        return None

    def _race_udp() -> Optional[bytes]:
        if not upstreams:
            return None
        upstream_ips = set(upstreams)
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as u:
            u.bind(("0.0.0.0", 0))
            for _attempt in range(2):
                for ip in upstreams:
                    try:
                        u.sendto(pkt, (ip, 53))
                    except OSError:
                        pass
                deadline = time.monotonic() + (timeout_ms / 1000.0)
                while True:
                    left = deadline - time.monotonic()
                    if left <= 0:
                        break
                    ready, _, _ = select.select([u], [], [], left)
                    if not ready:
                        break
                    try:
                        rbuf, (rip, _rport) = u.recvfrom(4096)
                    except OSError:
                        continue
                    if len(rbuf) < 12 or rbuf[0] != pkt[0] or rbuf[1] != pkt[1]:
                        continue
                    if rip not in upstream_ips:
                        continue
                    return rbuf
        return None

    pool = concurrent.futures.ThreadPoolExecutor(max_workers=2)
    f_doh = pool.submit(query_doh_parallel, pkt)
    f_udp = pool.submit(_race_udp)
    try:
        for fut in concurrent.futures.as_completed([f_doh, f_udp], timeout=(timeout_ms / 1000.0) + 1.0):
            try:
                res = fut.result()
                if res is not None:
                    pool.shutdown(wait=False, cancel_futures=True)
                    return res
            except Exception:
                pass
    except concurrent.futures.TimeoutError:
        pass
    pool.shutdown(wait=False, cancel_futures=True)
    return None


class RedirectDnsServer:
    """Lightweight local DNS server that redirects Discord/Riot domains and races upstreams."""

    def __init__(
        self,
        bind_ip: str = "127.0.0.1",
        port: int = 53,
        redirect_ip: str = "104.16.0.1",
        discord_fix: bool = True,
        riot_fix: bool = True,
        upstreams: Optional[Sequence[str]] = None,
    ):
        self.bind_ip = bind_ip
        self.port = port
        self.redirect_ip = redirect_ip
        self.discord_fix = discord_fix
        self.riot_fix = riot_fix
        self.upstreams = list(upstreams) if upstreams else ["8.8.8.8", "1.1.1.1", "9.9.9.9"]
        self._sock: Optional[socket.socket] = None
        self._running = False
        self._thread: Optional[threading.Thread] = None

    @property
    def running(self) -> bool:
        return self._running

    def start(self) -> bool:
        if self._running:
            return True
        sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        try:
            sock.bind((self.bind_ip, self.port))
            self.port = sock.getsockname()[1]
        except OSError as exc:
            sock.close()
            print(f"[!] RedirectDnsServer could not bind {self.bind_ip}:{self.port}: {exc}")
            return False

        self._sock = sock
        self._running = True
        self._thread = threading.Thread(target=self._serve_loop, daemon=True, name="RedirectDns")
        self._thread.start()
        return True

    def stop(self) -> None:
        self._running = False
        if self._sock is not None:
            try:
                self._sock.close()
            except OSError:
                pass
            self._sock = None

    def _serve_loop(self) -> None:
        assert self._sock is not None
        while self._running:
            try:
                pkt, client = self._sock.recvfrom(4096)
            except OSError:
                if self._running:
                    continue
                break
            threading.Thread(target=self._handle_packet, args=(pkt, client), daemon=True).start()

    def _handle_packet(self, pkt: bytes, client) -> None:
        sock = self._sock
        if sock is None:
            return
        parsed = parse_dns_question(pkt)
        if parsed is not None:
            name, qtype, qend = parsed
            matched = (self.discord_fix and matches_suffix(name, DISCORD_SUFFIXES)) or (
                self.riot_fix and matches_suffix(name, RIOT_SUFFIXES)
            )
            if matched:
                try:
                    sock.sendto(build_redirect_answer(pkt, qend, qtype, self.redirect_ip), client)
                except OSError:
                    pass
                return

        resp = race_upstreams(pkt, self.upstreams)
        if resp is not None:
            try:
                sock.sendto(resp, client)
            except OSError:
                pass
