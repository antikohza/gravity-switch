import SwiftUI

struct MenuBarView: View {
    @ObservedObject var state: AppState
    @ObservedObject var proxyState: ProxyState
    let onOpenWindow: () -> Void
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            activeHeader

            Divider()

            candidatesSection

            Divider()

            VStack(alignment: .leading, spacing: 8) {
                Toggle("Auto-switch", isOn: $state.autoSwitch)
                    .toggleStyle(.switch)
                    .controlSize(.mini)
                    .font(.system(size: 12))

                HStack(spacing: 6) {
                    Toggle("Efficient Mode", isOn: $state.efficientMode)
                        .toggleStyle(.switch)
                        .controlSize(.mini)
                        .font(.system(size: 12))
                    if state.efficientMode {
                        Image(systemName: "leaf")
                            .font(.system(size: 10.5))
                            .foregroundStyle(.secondary)
                    }
                }

                HStack(spacing: 8) {
                    Button {
                        state.switchNextBest()
                    } label: {
                        Text(state.isSwitching ? "Switching..." : "Next Best")
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
                    .disabled(state.isSwitching || state.topReadyCandidates.isEmpty)

                    Button {
                        state.refreshAll()
                    } label: {
                        Text(state.isManualRefreshing ? "Refreshing..." : "Refresh")
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                    .disabled(state.isManualRefreshing || state.isSwitching)
                }
            }

            Divider()

            proxyRow

            Divider()

            HStack {
                Button("Open GravitySwitch") {
                    onOpenWindow()
                    openWindow(id: "main")
                    NSApp.activate(ignoringOtherApps: true)
                }
                .buttonStyle(.plain)
                .font(.system(size: 12))

                Spacer()

                Button("Run Headless") {
                    state.launchHeadlessDaemonAndQuit()
                }
                .buttonStyle(.plain)
                .font(.system(size: 11.5))
                .foregroundStyle(.secondary)
                .help("Quit UI and keep Rust daemon running (~15 MB RAM)")

                Text("·")
                    .foregroundStyle(.tertiary)

                Button("Quit") {
                    NSApp.terminate(nil)
                }
                .buttonStyle(.plain)
                .font(.system(size: 12))
                .foregroundStyle(.secondary)
                .keyboardShortcut("q", modifiers: .command)
            }
        }
        .padding(14)
        .frame(width: 280)
        .onAppear {
            state.start()
        }
    }

    private var proxyRow: some View {
        HStack(spacing: 8) {
            Circle()
                .fill(proxyState.status.running ? Theme.statusReady : .secondary.opacity(0.45))
                .frame(width: 6, height: 6)

            if proxyState.status.running {
                let idleStr = proxyState.status.idleRemainingSecs.map {
                    " (idle \(Theme.formatDurationShort(TimeInterval($0))))"
                } ?? ""
                Text("Proxy :\(proxyState.status.port)\(idleStr)")
                    .font(.system(size: 11.5).monospacedDigit())
                    .foregroundStyle(.secondary)
            } else {
                Text("Proxy Off")
                    .font(.system(size: 11.5))
                    .foregroundStyle(.secondary)
            }

            Spacer()

            Button(proxyState.status.running ? "Stop" : "Start") {
                if proxyState.status.running {
                    proxyState.stopProxy()
                } else {
                    proxyState.startProxy()
                }
            }
            .buttonStyle(.bordered)
            .controlSize(.mini)
            .disabled(proxyState.isBusy)
        }
    }

    private var activeHeader: some View {
        let active = state.activeAccount
        let pool = state.poolStats

        return VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                Circle()
                    .fill(active != nil ? Theme.statusColor(for: active!.status) : .secondary)
                    .frame(width: 7, height: 7)
                Text(active?.email ?? "No active account")
                    .font(.system(size: 12.5, weight: .medium))
                    .lineLimit(1)
            }

            if let active {
                Text(
                    "G \(Theme.formatPct(active.gemini5h)) / \(Theme.formatPct(active.geminiWeekly))  ·  C \(Theme.formatPct(active.claude5h)) / \(Theme.formatPct(active.claudeWeekly))"
                )
                .font(.system(size: 11.5).monospacedDigit())
                .foregroundStyle(.secondary)
            }

            if pool.readyCount > 0 {
                Text(
                    "Pool  G \(Theme.formatPct(pool.gemini5h.pct)) · \(Theme.formatPct(pool.geminiWeekly.pct))   C \(Theme.formatPct(pool.claude5h.pct)) · \(Theme.formatPct(pool.claudeWeekly.pct))"
                )
                .font(.system(size: 11.5).monospacedDigit())
                .foregroundStyle(.secondary)
            }
        }
    }

    private var candidatesSection: some View {
        let candidates = Array(state.topReadyCandidates.prefix(5))

        return VStack(alignment: .leading, spacing: 2) {
            Text("Ready Candidates")
                .font(.system(size: 11, weight: .medium))
                .foregroundStyle(.secondary)
                .padding(.bottom, 4)

            if candidates.isEmpty {
                Text("No ready candidates above \(Int(state.thresholdPct))%")
                    .font(.system(size: 11.5))
                    .foregroundStyle(.secondary)
            } else {
                ForEach(candidates) { acc in
                    MenuBarCandidateRow(
                        handle: Theme.emailHandle(acc.email),
                        pct: acc.minQuota(for: state.watchFamily),
                        isDisabled: state.isSwitching
                    ) {
                        state.switchTo(email: acc.email)
                    }
                }
            }
        }
    }
}

private final class MenuHoverState: ObservableObject {
    @Published var isHovered = false
}

private struct MenuBarCandidateRow: View {
    let handle: String
    let pct: Double
    let isDisabled: Bool
    let action: () -> Void

    @StateObject private var hover = MenuHoverState()

    var body: some View {
        Button(action: action) {
            HStack {
                Text(handle)
                    .font(.system(size: 12))
                    .foregroundStyle(.primary)
                    .lineLimit(1)
                Spacer()
                Text(Theme.formatPct(pct))
                    .font(.system(size: 11.5).monospacedDigit())
                    .foregroundStyle(Theme.listMetricColor(for: pct))
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 5)
            .background(
                RoundedRectangle(cornerRadius: 5)
                    .fill(hover.isHovered ? Color.primary.opacity(0.08) : Color.clear)
            )
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(isDisabled)
        .onHover { hover.isHovered = $0 }
    }
}
