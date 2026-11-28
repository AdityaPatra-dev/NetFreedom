import SwiftUI

struct SettingsView: View {
    @AppStorage("netfreedom_killswitch", store: UserDefaults(suiteName: TunnelManager.appGroupId))
    private var killSwitch = false

    @AppStorage("netfreedom_allow_lan", store: UserDefaults(suiteName: TunnelManager.appGroupId))
    private var allowLan = true

    @AppStorage("netfreedom_dns_provider", store: UserDefaults(suiteName: TunnelManager.appGroupId))
    private var dnsProvider = "1.1.1.1"

    @AppStorage("netfreedom_mtu", store: UserDefaults(suiteName: TunnelManager.appGroupId))
    private var mtu = 1420

    @AppStorage("netfreedom_worker_url", store: UserDefaults(suiteName: TunnelManager.appGroupId))
    private var workerUrl = ""

    @AppStorage("netfreedom_worker_uuid", store: UserDefaults(suiteName: TunnelManager.appGroupId))
    private var workerUuid = ""

    var body: some View {
        ScrollView {
            VStack(spacing: 20) {
                Text("App & Tunnel Settings")
                    .font(.title3)
                    .fontWeight(.bold)
                    .foregroundColor(.white)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal)

                VStack(alignment: .leading, spacing: 14) {
                    Toggle(isOn: $killSwitch) {
                        VStack(alignment: .leading, spacing: 4) {
                            Text("Strict Kill Switch (On-Demand)")
                                .font(.headline)
                                .foregroundColor(.white)
                            Text("Automatically enforce VPN On-Demand if tunnel drops")
                                .font(.caption)
                                .foregroundColor(.gray)
                        }
                    }
                    .toggleStyle(SwitchToggleStyle(tint: .cyan))

                    Divider().background(Color.gray.opacity(0.3))

                    Toggle(isOn: $allowLan) {
                        VStack(alignment: .leading, spacing: 4) {
                            Text("Allow LAN & AirDrop Traffic")
                                .font(.headline)
                                .foregroundColor(.white)
                            Text("Exclude RFC1918 local subnets from tunnel routing")
                                .font(.caption)
                                .foregroundColor(.gray)
                        }
                    }
                    .toggleStyle(SwitchToggleStyle(tint: .cyan))
                }
                .padding()
                .background(Color(red: 0.11, green: 0.16, blue: 0.23))
                .cornerRadius(12)
                .padding(.horizontal)

                VStack(alignment: .leading, spacing: 12) {
                    Text("Custom Stealth Node (Cloudflare Worker)")
                        .font(.headline)
                        .foregroundColor(.white)
                    Text("Enter your deployed VLESS WebSocket worker to bypass strict campus firewalls")
                        .font(.caption)
                        .foregroundColor(.gray)

                    TextField("my-tunnel.workers.dev", text: $workerUrl)
                        .textFieldStyle(.roundedBorder)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled(true)

                    TextField("VLESS UUID (e.g. d342d110-...)", text: $workerUuid)
                        .textFieldStyle(.roundedBorder)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled(true)
                }
                .padding()
                .background(Color(red: 0.11, green: 0.16, blue: 0.23))
                .cornerRadius(12)
                .padding(.horizontal)

                VStack(alignment: .leading, spacing: 14) {
                    Text("Encrypted DNS Resolver")
                        .font(.headline)
                        .foregroundColor(.white)

                    Picker("DNS Provider", selection: $dnsProvider) {
                        Text("Cloudflare (1.1.1.1)").tag("1.1.1.1")
                        Text("Quad9 Security (9.9.9.9)").tag("9.9.9.9")
                        Text("Google DNS (8.8.8.8)").tag("8.8.8.8")
                    }
                    .pickerStyle(.segmented)

                    Divider().background(Color.gray.opacity(0.3))

                    Text("Tunnel MTU: \(mtu)")
                        .font(.headline)
                        .foregroundColor(.white)
                    Slider(value: Binding(
                        get: { Double(mtu) },
                        set: { mtu = Int($0) }
                    ), in: 1280...1500, step: 10)
                    .accentColor(.cyan)
                }
                .padding()
                .background(Color(red: 0.11, green: 0.16, blue: 0.23))
                .cornerRadius(12)
                .padding(.horizontal)
            }
            .padding(.vertical)
        }
        .background(Color(red: 0.06, green: 0.09, blue: 0.16).ignoresSafeArea())
    }
}
