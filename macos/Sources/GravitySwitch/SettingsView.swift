import ServiceManagement
import SwiftUI

private final class LaunchAtLoginState: ObservableObject {
    @Published var isEnabled: Bool = (SMAppService.mainApp.status == .enabled)

    func refresh() {
        isEnabled = (SMAppService.mainApp.status == .enabled)
    }

    func setEnabled(_ newValue: Bool, onError: ((String) -> Void)? = nil) {
        do {
            if newValue {
                try SMAppService.mainApp.register()
            } else {
                try SMAppService.mainApp.unregister()
            }
            isEnabled = newValue
        } catch {
            isEnabled = (SMAppService.mainApp.status == .enabled)
            onError?("Launch at login failed: \(error.localizedDescription)")
        }
    }
}

struct SettingsView: View {
    @ObservedObject var state: AppState
    @StateObject private var launchAtLogin = LaunchAtLoginState()

    var body: some View {
        Form {
            Section("Polling & Switching") {
                Toggle("Auto-switch when quota is low", isOn: $state.autoSwitch)

                Picker("Rotation strategy", selection: $state.switchStrategy) {
                    ForEach(SwitchStrategy.allCases) { strategy in
                        Text(strategy.displayLabel).tag(strategy)
                    }
                }

                LabeledContent("Switch threshold") {
                    HStack(spacing: 12) {
                        Slider(value: $state.thresholdPct, in: 1...30, step: 1)
                            .frame(width: 170)
                        Text("\(Int(state.thresholdPct))%")
                            .font(.body.monospacedDigit())
                            .foregroundStyle(.secondary)
                            .frame(width: 38, alignment: .trailing)
                    }
                }

                LabeledContent("Active poll interval") {
                    HStack(spacing: 12) {
                        Slider(value: $state.activePollSecs, in: 3...30, step: 1) { editing in
                            if !editing {
                                state.commitPollingIntervals()
                            }
                        }
                        .frame(width: 170)
                        Text("\(Int(state.activePollSecs))s")
                            .font(.body.monospacedDigit())
                            .foregroundStyle(.secondary)
                            .frame(width: 38, alignment: .trailing)
                    }
                }

                LabeledContent("Pool poll interval") {
                    HStack(spacing: 12) {
                        Slider(value: $state.poolPollSecs, in: 30...300, step: 10) { editing in
                            if !editing {
                                state.commitPollingIntervals()
                            }
                        }
                        .frame(width: 170)
                        Text("\(Int(state.poolPollSecs))s")
                            .font(.body.monospacedDigit())
                            .foregroundStyle(.secondary)
                            .frame(width: 38, alignment: .trailing)
                    }
                }
            }

            Section("System") {
                Toggle("Launch at login", isOn: Binding(
                    get: { launchAtLogin.isEnabled },
                    set: { newValue in
                        launchAtLogin.setEnabled(newValue) { msg in
                            state.reportNotice(msg, isError: true)
                        }
                    }
                ))
                Toggle("Show % in menu bar", isOn: $state.showMenuBarPct)
                Toggle("Notifications", isOn: $state.notificationsEnabled)

                LabeledContent("Global Next Best shortcut") {
                    Text("⌃⌥⌘N")
                        .font(.body.monospaced())
                        .foregroundStyle(.secondary)
                }
            }

            Section("Efficiency") {
                Toggle("Efficient Mode", isOn: $state.efficientMode)
                Text("Frees window caches & unused RAM when closed. All features stay identical.")
                    .font(.caption)
                    .foregroundStyle(.secondary)

                HStack {
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Run Headless (Ultra-Low RAM)")
                        Text("Quits UI and keeps pure Rust daemon running (~15 MB RAM). Reopen app anytime.")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button("Run Headless") {
                        state.launchHeadlessDaemonAndQuit()
                    }
                }
            }

            Section("Antigravity Sync") {
                HStack {
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Sync active account from Antigravity")
                        Text("Reads last logged-in user from app_storage.json")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button("Sync Active") {
                        state.syncActiveAccount()
                    }
                }
            }

            Section("About") {
                LabeledContent("Version") {
                    Text(Self.appVersionLabel)
                        .font(.callout.monospacedDigit())
                        .foregroundStyle(.secondary)
                }

                LabeledContent("Accounts database") {
                    Text("~/.gravity-switch/accounts.db")
                        .font(.caption.monospaced())
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                }
            }
        }
        .formStyle(.grouped)
        .frame(width: 480, height: 610)
        .onAppear {
            launchAtLogin.refresh()
        }
    }

    private static var appVersionLabel: String {
        let info = Bundle.main.infoDictionary
        let shortVersion = info?["CFBundleShortVersionString"] as? String ?? "—"
        let buildVersion = info?["CFBundleVersion"] as? String
        if let buildVersion, !buildVersion.isEmpty {
            return "\(shortVersion) (\(buildVersion))"
        }
        return shortVersion
    }
}
