import Foundation
import NetworkExtension
import Combine
import Darwin

public enum ConnectionState: String {
    case disconnected = "Disconnected"
    case connecting = "Connecting..."
    case connected = "Connected"
    case disconnecting = "Disconnecting..."
    case error = "Error"
}

public enum AppleOperatingMode: String, CaseIterable, Identifiable {
    case autoPilot = "auto_pilot"
    case dpiDesync = "dpi_desync"
    case hybridShield = "hybrid_shield"
    case stealthTunnel = "stealth_tunnel"
    case warpShield = "warp_shield"

    public var id: String { rawValue }

    public var title: String {
        switch self {
        case .autoPilot: return "Auto-Pilot"
        case .dpiDesync: return "ByeDPI Desync"
        case .hybridShield: return "Hybrid Desync"
        case .stealthTunnel: return "Stealth Tunnel (TCP 443)"
        case .warpShield: return "WARP Privacy Shield"
        }
    }

    public var subtitle: String {
        switch self {
        case .autoPilot: return "Adaptive ByeDPI + HevSocks5Tunnel bypass"
        case .dpiDesync: return "Local TCP/TLS SNI packet fragmentation"
        case .hybridShield: return "Aggressive SNI split + TLS record disorder"
        case .stealthTunnel: return "Uses ByeDPI fallback on iOS until Libbox is bundled"
        case .warpShield: return "Uses ByeDPI fallback on iOS until Libbox is bundled"
        }
    }
}

public class TunnelManager: ObservableObject {
    public static let shared = TunnelManager()
    public static let appGroupId = "group.org.netfreedom.app"

    @Published public var state: ConnectionState = .disconnected
    @Published public var selectedMode: AppleOperatingMode = .autoPilot
    @Published public var activeResolvedMode: String? = nil
    @Published public var latencyMs: Double = 0.0
    @Published public var downloadBytesPerSec: UInt64 = 0
    @Published public var uploadBytesPerSec: UInt64 = 0
    @Published public var publicIp: String = "Detecting..."
    @Published public var colo: String = "Detecting..."
    @Published public var lastError: String? = nil

    private var providerManager: NETunnelProviderManager?
    private var pendingReconnect = false
    private var metricsTimer: Timer?
    private var prevRxBytes: UInt64 = 0
    private var prevTxBytes: UInt64 = 0
    private var prevSampleTime: Date?

    private var sharedDefaults: UserDefaults? {
        UserDefaults(suiteName: TunnelManager.appGroupId)
    }

    private init() {
        if let saved = sharedDefaults?.string(forKey: "netfreedom_selected_mode"),
           let mode = AppleOperatingMode(rawValue: saved) {
            selectedMode = mode
        }
        loadTunnelPreferences()
        observeSystemVpnStatus()
        refreshTelemetry()
        startMetricsLoop()
    }

    public func selectMode(_ mode: AppleOperatingMode) {
        selectedMode = mode
        sharedDefaults?.set(mode.rawValue, forKey: "netfreedom_selected_mode")
        if state == .connected || state == .connecting {
            pendingReconnect = true
            disconnect()
        }
    }

    public func loadTunnelPreferences(completion: (() -> Void)? = nil) {
        NETunnelProviderManager.loadAllFromPreferences { [weak self] managers, error in
            DispatchQueue.main.async {
                guard let self = self else { return }
                if let error = error {
                    self.lastError = error.localizedDescription
                }
                if let existing = managers?.first {
                    self.providerManager = existing
                    self.syncStatus(from: existing.connection.status)
                    completion?()
                } else {
                    let manager = NETunnelProviderManager()
                    let proto = NETunnelProviderProtocol()
                    proto.providerBundleIdentifier = "org.netfreedom.app.PacketTunnel"
                    proto.serverAddress = "127.0.0.1"
                    manager.protocolConfiguration = proto
                    manager.localizedDescription = "NetFreedom Universal Shield"
                    manager.isEnabled = true
                    manager.saveToPreferences { err in
                        DispatchQueue.main.async {
                            if let err = err {
                                self.lastError = err.localizedDescription
                            } else {
                                manager.loadFromPreferences { _ in
                                    DispatchQueue.main.async {
                                        self.providerManager = manager
                                        completion?()
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    public func toggleConnection() {
        if state == .connected || state == .connecting {
            pendingReconnect = false
            disconnect()
        } else {
            connect()
        }
    }

    public func connect() {
        lastError = nil
        state = .connecting
        sharedDefaults?.set(selectedMode.rawValue, forKey: "netfreedom_selected_mode")

        guard let manager = providerManager else {
            loadTunnelPreferences { [weak self] in
                guard let self = self, self.providerManager != nil else {
                    self?.state = .error
                    self?.lastError = "VPN profile could not be initialized."
                    return
                }
                self.startConfiguredTunnel()
            }
            return
        }

        startConfiguredTunnel(with: manager)
    }

    private func startConfiguredTunnel(with existing: NETunnelProviderManager? = nil) {
        guard let manager = existing ?? providerManager else { return }
        let killSwitch = sharedDefaults?.bool(forKey: "netfreedom_killswitch") ?? false

        manager.isEnabled = true
        manager.isOnDemandEnabled = killSwitch
        if killSwitch {
            let rule = NEOnDemandRuleConnect()
            rule.interfaceTypeMatch = .any
            manager.onDemandRules = [rule]
        } else {
            manager.onDemandRules = []
        }

        manager.saveToPreferences { [weak self] saveErr in
            guard let self = self else { return }
            if let saveErr = saveErr {
                DispatchQueue.main.async {
                    self.state = .error
                    self.lastError = saveErr.localizedDescription
                }
                return
            }

            manager.loadFromPreferences { loadErr in
                DispatchQueue.main.async {
                    if let loadErr = loadErr {
                        self.state = .error
                        self.lastError = loadErr.localizedDescription
                        return
                    }

                    let options: [String: NSObject] = [
                        "mode": self.selectedMode.rawValue as NSString,
                        "localPort": 1080 as NSNumber
                    ]
                    do {
                        try manager.connection.startVPNTunnel(options: options)
                    } catch {
                        self.state = .error
                        self.lastError = error.localizedDescription
                    }
                }
            }
        }
    }

    public func disconnect() {
        state = .disconnecting
        if let manager = providerManager, manager.isOnDemandEnabled {
            manager.isOnDemandEnabled = false
            manager.saveToPreferences { _ in }
        }
        providerManager?.connection.stopVPNTunnel()
    }

    public func refreshTelemetry() {
        DispatchQueue.global(qos: .utility).async { [weak self] in
            let rtt = TunnelManager.measureTcpLatency(host: "1.1.1.1", port: 443)
            DispatchQueue.main.async {
                if let rtt = rtt {
                    self?.latencyMs = rtt
                }
            }
        }

        guard let url = URL(string: "https://1.1.1.1/cdn-cgi/trace") else { return }
        let config = URLSessionConfiguration.ephemeral
        config.timeoutIntervalForRequest = 4.0
        URLSession(configuration: config).dataTask(with: url) { [weak self] data, _, _ in
            guard let data = data, let text = String(data: data, encoding: .utf8) else { return }
            var map: [String: String] = [:]
            for line in text.split(separator: "\n") {
                let parts = line.split(separator: "=", maxSplits: 1)
                if parts.count == 2 {
                    map[String(parts[0])] = String(parts[1])
                }
            }
            DispatchQueue.main.async {
                if let ip = map["ip"] { self?.publicIp = ip }
                if let loc = map["loc"], let colo = map["colo"] {
                    self?.colo = "\(loc) (\(colo))"
                } else if let colo = map["colo"] {
                    self?.colo = colo
                }
            }
        }.resume()
    }

    private func startMetricsLoop() {
        metricsTimer?.invalidate()
        metricsTimer = Timer.scheduledTimer(withTimeInterval: 1.0, repeats: true) { [weak self] _ in
            self?.sampleInterfaceThroughput()
            if self?.state == .connected {
                self?.pollExtensionStatus()
            }
        }
    }

    private func pollExtensionStatus() {
        guard let session = providerManager?.connection as? NETunnelProviderSession,
              let msgData = "status".data(using: .utf8) else { return }
        try? session.sendProviderMessage(msgData) { [weak self] respData in
            guard let data = respData,
                  let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                  let mode = obj["mode"] as? String else { return }
            DispatchQueue.main.async {
                self?.activeResolvedMode = mode
            }
        }
    }

    private func sampleInterfaceThroughput() {
        var ifaddr: UnsafeMutablePointer<ifaddrs>?
        guard getifaddrs(&ifaddr) == 0, let first = ifaddr else { return }
        defer { freeifaddrs(ifaddr) }

        var totalRx: UInt64 = 0
        var totalTx: UInt64 = 0
        var cursor: UnsafeMutablePointer<ifaddrs>? = first
        while let ptr = cursor {
            let flags = Int32(ptr.pointee.ifa_flags)
            let isUp = (flags & IFF_UP) != 0
            let isLoopback = (flags & IFF_LOOPBACK) != 0
            if isUp && !isLoopback,
               let addr = ptr.pointee.ifa_addr,
               addr.pointee.sa_family == UInt8(AF_LINK),
               let namePtr = ptr.pointee.ifa_name,
               let dataPtr = ptr.pointee.ifa_data {
                let name = String(cString: namePtr)
                if name.hasPrefix("en") || name.hasPrefix("pdp_ip") {
                    let ifData = dataPtr.assumingMemoryBound(to: if_data.self).pointee
                    totalRx &+= UInt64(ifData.ifi_ibytes)
                    totalTx &+= UInt64(ifData.ifi_obytes)
                }
            }
            cursor = ptr.pointee.ifa_next
        }

        let now = Date()
        if let prevTime = prevSampleTime {
            let dt = now.timeIntervalSince(prevTime)
            if dt >= 0.25 {
                let dl = totalRx >= prevRxBytes ? UInt64(Double(totalRx - prevRxBytes) / dt) : 0
                let ul = totalTx >= prevTxBytes ? UInt64(Double(totalTx - prevTxBytes) / dt) : 0
                downloadBytesPerSec = dl
                uploadBytesPerSec = ul
            }
        }
        prevRxBytes = totalRx
        prevTxBytes = totalTx
        prevSampleTime = now
    }

    public static func measureTcpLatency(host: String, port: UInt16) -> Double? {
        let sock = Darwin.socket(AF_INET, SOCK_STREAM, 0)
        guard sock >= 0 else { return nil }
        defer { Darwin.close(sock) }

        var tv = timeval(tv_sec: 2, tv_usec: 0)
        setsockopt(sock, SOL_SOCKET, SO_RCVTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
        setsockopt(sock, SOL_SOCKET, SO_SNDTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))

        var addr = sockaddr_in()
        addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_port = in_port_t(port).bigEndian
        guard inet_pton(AF_INET, host, &addr.sin_addr) == 1 else { return nil }

        let start = Date()
        let res = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.connect(sock, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        guard res == 0 else { return nil }
        return Date().timeIntervalSince(start) * 1000.0
    }

    private func syncStatus(from status: NEVPNStatus) {
        switch status {
        case .connected:
            state = .connected
            refreshTelemetry()
        case .connecting, .reasserting:
            state = .connecting
        case .disconnecting:
            state = .disconnecting
        case .disconnected, .invalid:
            state = .disconnected
            activeResolvedMode = nil
            if pendingReconnect {
                pendingReconnect = false
                connect()
            }
        @unknown default:
            break
        }
    }

    private func observeSystemVpnStatus() {
        NotificationCenter.default.addObserver(
            forName: .NEVPNStatusDidChange,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            guard let self = self, let conn = self.providerManager?.connection else { return }
            self.syncStatus(from: conn.status)
        }
    }
}
