import SwiftUI

struct DashboardView: View {
    @EnvironmentObject var tm: TunnelManager

    var isConnected: Bool {
        tm.state == .connected
    }

    private func formatSpeed(_ bytesPerSec: UInt64) -> String {
        let mbps = Double(bytesPerSec) / (1024.0 * 1024.0)
        return String(format: "%.1f MB/s", mbps)
    }

    var body: some View {
        VStack(spacing: 20) {
            HStack {
                VStack(alignment: .leading, spacing: 4) {
                    Text("NetFreedom Universal")
                        .font(.title2)
                        .fontWeight(.bold)
                        .foregroundColor(.white)
                    Text(tm.activeResolvedMode.map { "\(tm.selectedMode.title) (\($0))" } ?? tm.selectedMode.title)
                        .font(.subheadline)
                        .foregroundColor(.cyan)
                }
                Spacer()
                Circle()
                    .fill(isConnected ? Color.green : Color.gray)
                    .frame(width: 12, height: 12)
                    .overlay(
                        Circle()
                            .stroke(isConnected ? Color.green.opacity(0.5) : Color.clear, lineWidth: 6)
                    )
            }
            .padding(.horizontal)

            if let err = tm.lastError {
                Text(err)
                    .font(.caption)
                    .foregroundColor(.red)
                    .padding(.horizontal, 12)
                    .padding(.vertical, 8)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(Color.red.opacity(0.15))
                    .cornerRadius(8)
                    .padding(.horizontal)
            }

            Spacer()

            Button(action: {
                tm.toggleConnection()
            }) {
                ZStack {
                    Circle()
                        .fill(isConnected ? Color.green.opacity(0.2) : Color.cyan.opacity(0.15))
                        .frame(width: 170, height: 170)
                    Circle()
                        .fill(isConnected ? Color.green : Color.cyan)
                        .frame(width: 132, height: 132)
                    Image(systemName: "power")
                        .font(.system(size: 52, weight: .bold))
                        .foregroundColor(.black)
                }
            }
            .buttonStyle(.plain)

            Text(tm.state.rawValue)
                .font(.headline)
                .foregroundColor(isConnected ? .green : .gray)

            Spacer()

            VStack(spacing: 12) {
                HStack(spacing: 12) {
                    TelemetryCard(
                        title: "Download",
                        value: formatSpeed(tm.downloadBytesPerSec),
                        icon: "arrow.down.circle.fill"
                    )
                    TelemetryCard(
                        title: "Upload",
                        value: formatSpeed(tm.uploadBytesPerSec),
                        icon: "arrow.up.circle.fill"
                    )
                }
                HStack(spacing: 12) {
                    TelemetryCard(
                        title: "Handshake RTT",
                        value: tm.latencyMs > 0 ? "\(String(format: "%.1f", tm.latencyMs)) ms" : "Probing...",
                        icon: "timer"
                    )
                    TelemetryCard(title: "Public IP", value: tm.publicIp, icon: "network")
                    TelemetryCard(title: "Gateway", value: tm.colo, icon: "globe.americas.fill")
                }
            }
            .padding(.horizontal)
            .padding(.bottom, 16)
        }
        .padding(.top)
        .background(Color(red: 0.06, green: 0.09, blue: 0.16).ignoresSafeArea())
        .onAppear {
            tm.refreshTelemetry()
        }
    }
}

struct TelemetryCard: View {
    let title: String
    let value: String
    let icon: String

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Image(systemName: icon)
                    .foregroundColor(.cyan)
                Text(title)
                    .font(.caption)
                    .foregroundColor(.gray)
            }
            Text(value)
                .font(.subheadline)
                .fontWeight(.bold)
                .foregroundColor(.white)
                .lineLimit(1)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(12)
        .background(Color(red: 0.11, green: 0.16, blue: 0.23))
        .cornerRadius(12)
    }
}
