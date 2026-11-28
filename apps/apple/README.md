# NetFreedom for Apple (iOS & macOS)

Unified, native Swift & SwiftUI application for Apple platforms with system-level VPN packet routing powered by `NetworkExtension` and `HevSocks5Tunnel.xcframework`.

---

## Architecture Overview

```
┌─────────────────────────────────────────────────────────────┐
│              NetFreedom SwiftUI App (iOS / macOS)           │
│  - Dashboard & Power Button                                 │
│  - Profiles (Auto-Pilot, Stealth, ByeDPI, WARP, Hybrid)     │
│  - Empirical Diagnostics (TCP Handshake RTT, Captive Check) │
│  - Settings (Kill Switch, MTU, Cloudflare Worker Node)       │
└──────────────────────────────┬──────────────────────────────┘
                               │ NETunnelProviderManager API
┌──────────────────────────────▼──────────────────────────────┐
│              PacketTunnel (NEPacketTunnelProvider)          │
│  - utun virtual TUN interface                               │
│  - System DNS hijack to 1.1.1.1                             │
│  - HevSocks5Tunnel.xcframework FFI Bridge                   │
└──────────────────────────────┬──────────────────────────────┘
                               │ SOCKS5 TCP 1080
┌──────────────────────────────▼──────────────────────────────┐
│        ByeDPI (ciadpi) / Sing-Box Anti-Censorship Engine     │
│  - TCP/TLS SNI packet fragmentation                         │
│  - VLESS over WebSocket (TCP 443)                           │
│  - Cloudflare Anycast egress                                │
└─────────────────────────────────────────────────────────────┘
```

---

## Building & Deployment

### Prerequisites
- macOS 14+ with Xcode 15+
- Apple Developer Account (required for NetworkExtension entitlements)

### Steps
1. **Compile Native Frameworks:**
   ```bash
   ./scripts/build-apple-frameworks.sh
   ```
2. **Generate Xcode Project (`xcodegen`):**
   ```bash
   cd apps/apple
   brew install xcodegen
   xcodegen generate
   open NetFreedom.xcodeproj
   ```
3. **Capabilities & Signing:**
   - Select your Apple Developer Team in Xcode for both `NetFreedom` and `PacketTunnel` targets (`group.org.netfreedom.app` App Group and `packet-tunnel-provider` NetworkExtension entitlements are pre-configured).
4. **Build & Run:**
   Target physical iPhone or iPad (iOS 15.0+).
