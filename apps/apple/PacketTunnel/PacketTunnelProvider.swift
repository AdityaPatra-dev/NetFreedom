import NetworkExtension
import Foundation
import Darwin
import ByeDPI
import HevSocks5Tunnel

class PacketTunnelProvider: NEPacketTunnelProvider {
    private static let appGroupId = "group.org.netfreedom.app"
    private var isRunning = false
    private var activeMode = "auto_pilot"

    override func startTunnel(options: [String: NSObject]?, completionHandler: @escaping (Error?) -> Void) {
        let defaults = UserDefaults(suiteName: PacketTunnelProvider.appGroupId)
        let requestedMode = (options?["mode"] as? String)
            ?? defaults?.string(forKey: "netfreedom_selected_mode")
            ?? "auto_pilot"
        let localPort = (options?["localPort"] as? Int) ?? 1080
        let dnsServer = defaults?.string(forKey: "netfreedom_dns_provider") ?? "1.1.1.1"
        let allowLan = defaults?.object(forKey: "netfreedom_allow_lan") as? Bool ?? true
        let rawMtu = defaults?.integer(forKey: "netfreedom_mtu") ?? 1420
        let mtu = rawMtu >= 1280 ? rawMtu : 1420

        let splitPos = defaults?.string(forKey: "netfreedom_dpi_split_pos") ?? "1"
        let useDisorder = defaults?.object(forKey: "netfreedom_dpi_disorder") as? Bool ?? true

        // Note: iOS currently runs native ByeDPI + HevSocks5Tunnel (Apple __APPLE__ build
        // supports -s, -d, -r, -o, -M, -K, -c; -f and -T are Linux/Windows-only in ByeDPI).
        activeMode = requestedMode

        var byedpiArgs = [
            "ciadpi",
            "-i", "127.0.0.1",
            "-p", String(localPort),
            "-c", "2048",
            "-K", "tls,http",
            "-s", splitPos,
        ]
        if useDisorder {
            byedpiArgs.append(contentsOf: ["-d", "1+s"])
        }
        byedpiArgs.append(contentsOf: [
            "-r", "1+s",
            "-A", "torst,redirect,ssl_err",
            "-s", "1+s",
            "-d", "2+s",
            "-A", "torst,redirect,ssl_err",
            "-o", "1"
        ])
        startByeDpiThread(args: byedpiArgs)

        guard waitForLocalPort(port: UInt16(localPort), timeoutMs: 1200) else {
            netfreedom_byedpi_stop()
            completionHandler(NSError(
                domain: "org.netfreedom.app.PacketTunnel",
                code: -1,
                userInfo: [NSLocalizedDescriptionKey: "ByeDPI engine failed to bind 127.0.0.1:\(localPort)"]
            ))
            return
        }

        let settings = NEPacketTunnelNetworkSettings(tunnelRemoteAddress: "127.0.0.1")
        let ipv4Settings = NEIPv4Settings(addresses: ["10.0.0.2"], subnetMasks: ["255.255.255.0"])
        ipv4Settings.includedRoutes = [NEIPv4Route.default()]

        var excluded: [NEIPv4Route] = [
            NEIPv4Route(destinationAddress: "127.0.0.0", subnetMask: "255.0.0.0")
        ]
        if allowLan {
            excluded.append(NEIPv4Route(destinationAddress: "10.0.0.0", subnetMask: "255.0.0.0"))
            excluded.append(NEIPv4Route(destinationAddress: "172.16.0.0", subnetMask: "255.240.0.0"))
            excluded.append(NEIPv4Route(destinationAddress: "192.168.0.0", subnetMask: "255.255.0.0"))
        }
        ipv4Settings.excludedRoutes = excluded
        settings.ipv4Settings = ipv4Settings

        if #available(iOS 14.0, *) {
            let dohSettings = NEDNSOverHTTPSSettings(servers: [dnsServer, "1.0.0.1", "8.8.8.8"])
            let dohUrl: String
            switch dnsServer {
            case "8.8.8.8":
                dohUrl = "https://8.8.8.8/dns-query"
            case "9.9.9.9":
                dohUrl = "https://9.9.9.9/dns-query"
            default:
                dohUrl = "https://1.1.1.1/dns-query"
            }
            dohSettings.serverURL = URL(string: dohUrl)
            dohSettings.matchDomains = [""]
            settings.dnsSettings = dohSettings
        } else {
            let dnsSettings = NEDNSSettings(servers: [dnsServer, "1.0.0.1"])
            dnsSettings.matchDomains = [""]
            settings.dnsSettings = dnsSettings
        }
        settings.mtu = NSNumber(value: mtu)

        setTunnelNetworkSettings(settings) { [weak self] error in
            if let error = error {
                netfreedom_byedpi_stop()
                completionHandler(error)
                return
            }

            guard let self = self else { return }
            self.isRunning = true

            if let fd = self.resolveTunnelFileDescriptor() {
                DispatchQueue.global(qos: .userInteractive).async {
                    let configYaml = """
                    tunnel:
                      name: utun
                      mtu: \(mtu)
                    socks5:
                      port: \(localPort)
                      address: 127.0.0.1
                    misc:
                      task-stack-size: 81920
                      connect-timeout: 5000
                      read-write-timeout: 60000
                    """
                    let tempConfigPath = NSTemporaryDirectory() + "hev_tunnel.yml"
                    try? configYaml.write(toFile: tempConfigPath, atomically: true, encoding: .utf8)
                    hev_socks5_tunnel_main(tempConfigPath, fd)
                }
            } else {
                self.isRunning = false
                netfreedom_byedpi_stop()
                completionHandler(NSError(
                    domain: "org.netfreedom.app.PacketTunnel",
                    code: -2,
                    userInfo: [NSLocalizedDescriptionKey: "Failed to resolve utun file descriptor"]
                ))
                return
            }

            completionHandler(nil)
        }
    }

    override func stopTunnel(with reason: NEProviderStopReason, completionHandler: @escaping () -> Void) {
        isRunning = false
        hev_socks5_tunnel_quit()
        netfreedom_byedpi_stop()
        completionHandler()
    }

    override func handleAppMessage(_ messageData: Data, completionHandler: ((Data?) -> Void)?) {
        let msg = String(data: messageData, encoding: .utf8) ?? ""
        if msg == "status" {
            let payload: [String: Any] = ["running": isRunning, "mode": activeMode]
            let data = try? JSONSerialization.data(withJSONObject: payload)
            completionHandler?(data)
            return
        }
        completionHandler?(nil)
    }

    private func startByeDpiThread(args: [String]) {
        DispatchQueue.global(qos: .userInteractive).async {
            var cArgs: [UnsafeMutablePointer<CChar>?] = args.map { strdup($0) }
            cArgs.append(nil)
            _ = cArgs.withUnsafeMutableBufferPointer { buf in
                netfreedom_byedpi_start(Int32(args.count), buf.baseAddress)
            }
            for ptr in cArgs {
                if let ptr = ptr { free(ptr) }
            }
        }
    }

    private func waitForLocalPort(port: UInt16, timeoutMs: Int) -> Bool {
        let deadline = Date().addingTimeInterval(Double(timeoutMs) / 1000.0)
        while Date() < deadline {
            let sock = Darwin.socket(AF_INET, SOCK_STREAM, 0)
            if sock >= 0 {
                var addr = sockaddr_in()
                addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
                addr.sin_family = sa_family_t(AF_INET)
                addr.sin_port = in_port_t(port).bigEndian
                inet_pton(AF_INET, "127.0.0.1", &addr.sin_addr)
                let ok = withUnsafePointer(to: &addr) {
                    $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                        Darwin.connect(sock, $0, socklen_t(MemoryLayout<sockaddr_in>.size)) == 0
                    }
                }
                Darwin.close(sock)
                if ok { return true }
            }
            usleep(50_000)
        }
        return false
    }

    private func resolveTunnelFileDescriptor() -> Int32? {
        if let fd = self.packetFlow.value(forKeyPath: "socket.fileDescriptor") as? Int32, fd >= 0 {
            return fd
        }
        for fd in Int32(3)..<Int32(1024) {
            var sa = sockaddr()
            var saLen = socklen_t(MemoryLayout<sockaddr>.size)
            if getpeername(fd, &sa, &saLen) == 0 && sa.sa_family == sa_family_t(AF_SYSTEM) {
                var optLen = socklen_t(MemoryLayout<Int32>.size)
                var flags: Int32 = 0
                if getsockopt(fd, 2 /* SYSPROTO_CONTROL */, 1 /* UTUN_OPT_FLAGS */, &flags, &optLen) == 0 {
                    return fd
                }
            }
        }
        return nil
    }
}
