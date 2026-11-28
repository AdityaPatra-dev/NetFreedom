import SwiftUI
import Darwin

struct DiagnosticsView: View {
    @State private var isRunning = false
    @State private var tcpPing: String = "Tap Run Tests"
    @State private var tcpPassed: Bool = true
    @State private var captiveStatus: String = "Tap Run Tests"
    @State private var captivePassed: Bool = true
    @State private var ipv6Status: String = "Tap Run Tests"
    @State private var ipv6Passed: Bool = true
    @State private var egressStatus: String = "Tap Run Tests"
    @State private var egressPassed: Bool = true

    var body: some View {
        ScrollView {
            VStack(spacing: 18) {
                HStack {
                    Text("Empirical Network Diagnostics")
                        .font(.title3)
                        .fontWeight(.bold)
                        .foregroundColor(.white)
                    Spacer()
                    Button(action: runTests) {
                        HStack(spacing: 6) {
                            if isRunning {
                                ProgressView()
                                    .scaleEffect(0.8)
                            } else {
                                Image(systemName: "arrow.clockwise")
                            }
                            Text(isRunning ? "Probing..." : "Run Tests")
                                .fontWeight(.semibold)
                        }
                        .font(.caption)
                        .foregroundColor(.black)
                        .padding(.horizontal, 12)
                        .padding(.vertical, 6)
                        .background(Color.cyan)
                        .cornerRadius(8)
                    }
                    .buttonStyle(.plain)
                    .disabled(isRunning)
                }
                .padding(.horizontal)

                DiagnosticCard(title: "TCP Handshake RTT (1.1.1.1:443)", result: tcpPing, icon: "timer", passed: tcpPassed)
                DiagnosticCard(title: "Captive Portal Detection", result: captiveStatus, icon: "shield.lefthalf.filled", passed: captivePassed)
                DiagnosticCard(title: "IPv6 Dual-Stack Reachability", result: ipv6Status, icon: "network", passed: ipv6Passed)
                DiagnosticCard(title: "Public Egress Verification", result: egressStatus, icon: "checkmark.shield.fill", passed: egressPassed)
            }
            .padding(.vertical)
        }
        .background(Color(red: 0.06, green: 0.09, blue: 0.16).ignoresSafeArea())
        .onAppear {
            if tcpPing == "Tap Run Tests" {
                runTests()
            }
        }
    }

    private func runTests() {
        isRunning = true
        let group = DispatchGroup()

        var rttText = "Timeout / Blocked"
        var rttOk = false
        var capText = "Check Failed"
        var capOk = false
        var v6Text = "Unreachable (IPv4-Only)"
        var v6Ok = false
        var egText = "Unreachable"
        var egOk = false

        group.enter()
        DispatchQueue.global(qos: .userInitiated).async {
            if let ms = TunnelManager.measureTcpLatency(host: "1.1.1.1", port: 443) {
                rttText = "\(String(format: "%.1f", ms)) ms"
                rttOk = true
            }
            group.leave()
        }

        group.enter()
        if let url = URL(string: "http://connectivitycheck.gstatic.com/generate_204") {
            let cfg = URLSessionConfiguration.ephemeral
            cfg.timeoutIntervalForRequest = 3.0
            URLSession(configuration: cfg).dataTask(with: url) { _, resp, err in
                if let http = resp as? HTTPURLResponse {
                    if http.statusCode == 204 {
                        capText = "Clear (Open Internet)"
                        capOk = true
                    } else {
                        capText = "Captive Portal Detected (HTTP \(http.statusCode))"
                        capOk = false
                    }
                } else if let err = err {
                    capText = "Offline (\(err.localizedDescription))"
                    capOk = false
                }
                group.leave()
            }.resume()
        } else {
            group.leave()
        }

        group.enter()
        DispatchQueue.global(qos: .userInitiated).async {
            let sock = Darwin.socket(AF_INET6, SOCK_STREAM, 0)
            if sock >= 0 {
                var tv = timeval(tv_sec: 2, tv_usec: 0)
                setsockopt(sock, SOL_SOCKET, SO_SNDTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
                var addr6 = sockaddr_in6()
                addr6.sin6_len = UInt8(MemoryLayout<sockaddr_in6>.size)
                addr6.sin6_family = sa_family_t(AF_INET6)
                addr6.sin6_port = in_port_t(443).bigEndian
                if inet_pton(AF_INET6, "2606:4700:4700::1111", &addr6.sin6_addr) == 1 {
                    let rc = withUnsafePointer(to: &addr6) {
                        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                            Darwin.connect(sock, $0, socklen_t(MemoryLayout<sockaddr_in6>.size))
                        }
                    }
                    if rc == 0 {
                        v6Text = "Dual-Stack Active"
                        v6Ok = true
                    }
                }
                Darwin.close(sock)
            }
            group.leave()
        }

        group.enter()
        if let url = URL(string: "https://1.1.1.1/cdn-cgi/trace") {
            let cfg = URLSessionConfiguration.ephemeral
            cfg.timeoutIntervalForRequest = 4.0
            URLSession(configuration: cfg).dataTask(with: url) { data, _, _ in
                if let data = data, let text = String(data: data, encoding: .utf8) {
                    var ip = ""
                    var colo = ""
                    for line in text.split(separator: "\n") {
                        let kv = line.split(separator: "=", maxSplits: 1)
                        if kv.count == 2 {
                            if kv[0] == "ip" { ip = String(kv[1]) }
                            if kv[0] == "colo" { colo = String(kv[1]) }
                        }
                    }
                    if !ip.isEmpty {
                        egText = colo.isEmpty ? ip : "\(ip) (\(colo))"
                        egOk = true
                    }
                }
                group.leave()
            }.resume()
        } else {
            group.leave()
        }

        group.notify(queue: .main) {
            self.tcpPing = rttText
            self.tcpPassed = rttOk
            self.captiveStatus = capText
            self.captivePassed = capOk
            self.ipv6Status = v6Text
            self.ipv6Passed = v6Ok
            self.egressStatus = egText
            self.egressPassed = egOk
            self.isRunning = false
        }
    }
}

struct DiagnosticCard: View {
    let title: String
    let result: String
    let icon: String
    let passed: Bool

    var body: some View {
        HStack {
            Image(systemName: icon)
                .font(.title3)
                .foregroundColor(passed ? .green : .orange)
                .frame(width: 32)
            VStack(alignment: .leading, spacing: 4) {
                Text(title)
                    .font(.caption)
                    .foregroundColor(.gray)
                Text(result)
                    .font(.subheadline)
                    .fontWeight(.bold)
                    .foregroundColor(.white)
            }
            Spacer()
            Image(systemName: passed ? "checkmark.circle.fill" : "exclamationmark.triangle.fill")
                .foregroundColor(passed ? .green : .orange)
        }
        .padding()
        .background(Color(red: 0.11, green: 0.16, blue: 0.23))
        .cornerRadius(12)
        .padding(.horizontal)
    }
}
