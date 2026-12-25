import SwiftUI

private final class ProxyViewUIState: ObservableObject {
    @Published var revealApiKey = false
    @Published var aliasFrom = ""
    @Published var aliasTo = ""
    @Published var snippetFormat: ProxySnippetFormat = .curl
    @Published var selectedModel: String = "gemini-2.5-flash"
    @Published var liveFormat: ProxyLiveFormat = .openai
    @Published var logFilter: ProxyLogFilter = .all
    @Published var expandedLogID: Int?
    @Published var modelsExpanded: Bool = false
}

struct ProxyView: View {
    @ObservedObject var proxy: ProxyState
    var availableEmails: [String] = []
    @StateObject private var ui = ProxyViewUIState()

    var body: some View {
        ScrollView(.vertical) {
            VStack(alignment: .leading, spacing: 24) {
                header
                Divider()
                endpointsSection
                Divider()
                plugAndPlaySection
                Divider()
                testingSection
                Divider()
                configurationSection
                Divider()
                usageAndLogsSection
            }
            .padding(28)
            .frame(maxWidth: 920, alignment: .leading)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .background(Theme.windowBackground)
        .onAppear {
            proxy.isVisible = true
            proxy.refreshLanIPv4()
            proxy.refreshStatus()
            if !proxy.selectableModels.contains(ui.selectedModel),
               let first = proxy.selectableModels.first {
                ui.selectedModel = first
            }
        }
        .onDisappear {
            proxy.isVisible = false
            proxy.trimTransientCaches()
        }
    }

    // MARK: - Header

    private var header: some View {
        HStack(alignment: .top, spacing: 16) {
            VStack(alignment: .leading, spacing: 6) {
                Text("Reverse Proxy")
                    .font(.system(size: 22, weight: .semibold))
                    .foregroundStyle(.primary)

                HStack(spacing: 8) {
                    Circle()
                        .fill(proxy.status.running ? Theme.statusReady : .secondary.opacity(0.5))
                        .frame(width: 7, height: 7)

                    if proxy.status.running {
                        let pinPart: String = {
                            let trimmed = proxy.pinnedAccount.trimmingCharacters(in: .whitespacesAndNewlines)
                            guard !trimmed.isEmpty else { return "" }
                            let suffix = proxy.strictPin ? " strict" : ""
                            return " · pinned \(Theme.emailHandle(trimmed))\(suffix)"
                        }()
                        let idlePart = proxy.status.idleRemainingSecs.map {
                            " · idle stop in \(Theme.formatDurationShort(TimeInterval($0)))"
                        } ?? ""
                        Text(
                            "Running on \(proxy.status.bindAddr) · \(proxy.status.eligibleAccounts) accounts\(pinPart)\(idlePart)"
                        )
                        .font(.system(size: 13).monospacedDigit())
                        .foregroundStyle(.secondary)
                    } else {
                        Text("Stopped · On-demand (zero RAM when off)")
                            .font(.system(size: 13))
                            .foregroundStyle(.secondary)
                    }
                }
            }

            Spacer()

            HStack(spacing: 8) {
                if proxy.status.running {
                    Button("Test") {
                        proxy.runSelfTest()
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.regular)
                    .disabled(proxy.isTesting || proxy.isBusy)

                    if proxy.hasPendingRestartChanges {
                        Button(proxy.isBusy ? "Restarting..." : "Apply & Restart") {
                            proxy.applyAndRestartProxy()
                        }
                        .buttonStyle(.borderedProminent)
                        .controlSize(.regular)
                        .disabled(proxy.isBusy)
                    }

                    Button(proxy.isBusy ? "Stopping..." : "Stop") {
                        proxy.stopProxy()
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.regular)
                    .disabled(proxy.isBusy)
                } else {
                    Button(proxy.isBusy ? "Starting..." : "Start Proxy") {
                        proxy.startProxy()
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.regular)
                    .disabled(proxy.isBusy)
                }
            }
        }
    }

    // MARK: - Endpoints

    private var endpointsSection: some View {
        let host = proxy.displayHost
        let port = proxy.activePort

        return VStack(alignment: .leading, spacing: 14) {
            HStack(spacing: 10) {
                Text("Endpoints")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(.primary)

                if proxy.lanAccess, let ip = proxy.lanIPv4 {
                    Text("· LAN IP \(ip)")
                        .font(.system(size: 12).monospacedDigit())
                        .foregroundStyle(.secondary)
                } else if !proxy.status.apiKeySet {
                    Text("· Localhost only (open)")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                }
            }

            Grid(alignment: .leading, horizontalSpacing: 24, verticalSpacing: 10) {
                endpointRow(label: "OpenAI", url: "http://\(host):\(port)/v1")
                endpointRow(label: "Anthropic", url: "http://\(host):\(port)")
                endpointRow(label: "Gemini", url: "http://\(host):\(port)/v1beta")
            }
        }
    }

    private func endpointRow(label: String, url: String) -> some View {
        GridRow {
            Text(label)
                .font(.system(size: 12))
                .foregroundStyle(.secondary)
                .frame(width: 84, alignment: .leading)

            Text(url)
                .font(.system(size: 12).monospaced())
                .foregroundStyle(.primary)
                .textSelection(.enabled)

            Button {
                proxy.copyText(url, label: "Copied \(label) endpoint")
            } label: {
                Image(systemName: "doc.on.doc")
                    .font(.system(size: 11))
                    .foregroundStyle(.secondary)
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Copy \(label) endpoint")
            .help("Copy \(label) endpoint")
        }
    }

    // MARK: - Plug & Play Setup

    private var plugAndPlaySection: some View {
        let models = proxy.selectableModels
        let effectiveModel = models.contains(ui.selectedModel) ? ui.selectedModel : (models.first ?? "gemini-2.5-flash")
        let code = proxy.snippet(for: ui.snippetFormat, model: effectiveModel)

        return VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 12) {
                Text("Plug & Play Setup")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(.primary)

                Spacer()

                Picker("Model", selection: $ui.selectedModel) {
                    ForEach(models, id: \.self) { m in
                        Text(m).tag(m)
                    }
                }
                .labelsHidden()
                .frame(width: 200)

                Button("Copy") {
                    proxy.copyText(code, label: "Copied \(ui.snippetFormat.rawValue) snippet")
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
            }

            Picker("Snippet format", selection: $ui.snippetFormat) {
                ForEach(ProxySnippetFormat.allCases) { fmt in
                    Text(fmt.rawValue).tag(fmt)
                }
            }
            .pickerStyle(.segmented)
            .labelsHidden()

            Text(code)
                .font(.system(size: 11.5).monospaced())
                .foregroundStyle(.primary)
                .textSelection(.enabled)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(12)
                .background(Color.primary.opacity(0.04))
                .clipShape(RoundedRectangle(cornerRadius: 6))
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    // MARK: - Built-in Testing

    private var testingSection: some View {
        let models = proxy.selectableModels
        let effectiveModel = models.contains(ui.selectedModel) ? ui.selectedModel : (models.first ?? "gemini-2.5-flash")

        return VStack(alignment: .leading, spacing: 12) {
            Text("Built-in Testing")
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(.primary)

            HStack(spacing: 10) {
                Button("Run Self-Test") {
                    proxy.runSelfTest()
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
                .disabled(!proxy.status.running || proxy.isTesting)

                Divider()
                    .frame(height: 16)

                Picker("Live format", selection: $ui.liveFormat) {
                    ForEach(ProxyLiveFormat.allCases) { fmt in
                        Text(fmt.rawValue).tag(fmt)
                    }
                }
                .labelsHidden()
                .frame(width: 115)

                Button(proxy.isTesting ? "Testing..." : "Send Live Test") {
                    proxy.runLiveTest(format: ui.liveFormat, model: effectiveModel)
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
                .disabled(!proxy.status.running || proxy.isTesting)

                Spacer()

                if let summary = proxy.selfTestSummary {
                    Text(summary)
                        .font(.system(size: 11.5).monospacedDigit())
                        .foregroundStyle(.secondary)
                }
            }

            if !proxy.selfTestSteps.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(proxy.selfTestSteps) { step in
                        HStack(spacing: 8) {
                            Image(systemName: step.ok ? "checkmark.circle" : "xmark.circle")
                                .font(.system(size: 11.5))
                                .foregroundStyle(step.ok ? Theme.statusReady : Theme.statusDanger)
                            Text(step.name)
                                .font(.system(size: 12))
                                .foregroundStyle(.primary)
                            Spacer()
                            Text(step.detail)
                                .font(.system(size: 11.5).monospacedDigit())
                                .foregroundStyle(.secondary)
                            Text("· \(step.latencyMs)ms")
                                .font(.system(size: 11.5).monospacedDigit())
                                .foregroundStyle(.tertiary)
                        }
                    }
                }
                .padding(.top, 2)
            }

            if let live = proxy.liveTestOutcome {
                HStack(spacing: 8) {
                    Image(systemName: live.ok ? "checkmark.circle" : "xmark.circle")
                        .font(.system(size: 12))
                        .foregroundStyle(live.ok ? Theme.statusReady : Theme.statusDanger)
                    if live.ok {
                        Text("Live reply (\(live.status ?? 200), \(live.latencyMs)ms): \(live.replyPreview)")
                            .font(.system(size: 12).monospacedDigit())
                            .foregroundStyle(.primary)
                            .lineLimit(2)
                    } else {
                        Text("Live test failed (\(live.latencyMs)ms): \(live.error ?? "Unknown error")")
                            .font(.system(size: 12).monospacedDigit())
                            .foregroundStyle(Theme.statusDanger)
                            .lineLimit(2)
                    }
                }
                .padding(.top, 2)
            }
        }
    }

    // MARK: - Configuration

    private var configurationSection: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Configuration")
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(.primary)

            Grid(alignment: .leading, horizontalSpacing: 24, verticalSpacing: 12) {
                GridRow(alignment: .top) {
                    Text("Port")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                        .padding(.top, 4)
                    VStack(alignment: .leading, spacing: 4) {
                        TextField("8045", text: $proxy.portText)
                            .textFieldStyle(.roundedBorder)
                            .font(.system(size: 12).monospacedDigit())
                            .frame(width: 90)
                        if let portError = proxy.portError {
                            Text(portError)
                                .font(.caption)
                                .foregroundStyle(Theme.statusDanger)
                        }
                    }
                }

                GridRow {
                    Text("LAN access")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                    Toggle("Bind 0.0.0.0 for LAN / Windows access", isOn: $proxy.lanAccess)
                        .toggleStyle(.checkbox)
                        .font(.system(size: 12))
                }

                GridRow {
                    Text("API key")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                    HStack(spacing: 8) {
                        Group {
                            if ui.revealApiKey {
                                TextField("Optional bearer key", text: $proxy.apiKey)
                            } else {
                                SecureField("Optional bearer key", text: $proxy.apiKey)
                            }
                        }
                        .textFieldStyle(.roundedBorder)
                        .font(.system(size: 12).monospaced())
                        .frame(minWidth: 140, idealWidth: 220, maxWidth: 280)

                        Button(ui.revealApiKey ? "Hide" : "Reveal") {
                            ui.revealApiKey.toggle()
                        }
                        .buttonStyle(.link)
                        .font(.system(size: 12))

                        Button("Generate") {
                            proxy.generateApiKey()
                        }
                        .buttonStyle(.link)
                        .font(.system(size: 12))

                        if !proxy.apiKey.isEmpty {
                            Button("Copy") {
                                proxy.copyText(proxy.apiKey, label: "Copied API key")
                            }
                            .buttonStyle(.link)
                            .font(.system(size: 12))

                            Button("Clear") {
                                proxy.apiKey = ""
                            }
                            .buttonStyle(.link)
                            .font(.system(size: 12))
                        }
                    }
                }

                GridRow {
                    Text("Account")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                    Picker("Proxy account", selection: Binding(
                        get: { selectedAccountTag },
                        set: { val in
                            let trimmed = val.trimmingCharacters(in: .whitespacesAndNewlines)
                            proxy.setPinnedAccount(trimmed.isEmpty ? nil : trimmed)
                        }
                    )) {
                        Text("Pool (All ready)").tag("")
                        ForEach(mergedAvailableEmails, id: \.self) { email in
                            Text(email).tag(email)
                        }
                    }
                    .labelsHidden()
                    .frame(width: 260)
                }

                GridRow {
                    Text("Strict")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                    Toggle("Never fall back to other accounts", isOn: Binding(
                        get: { proxy.pinnedAccount.isEmpty ? false : proxy.strictPin },
                        set: { val in
                            proxy.setPinnedAccount(proxy.pinnedAccount, strict: val)
                        }
                    ))
                    .toggleStyle(.checkbox)
                    .font(.system(size: 12))
                    .disabled(proxy.pinnedAccount.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }

                GridRow {
                    Text("Idle auto-stop")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                    Picker("Idle auto-stop", selection: $proxy.idleTimeoutSecs) {
                        Text("24/7").tag(0)
                        Text("15m").tag(900)
                        Text("30m").tag(1800)
                        Text("60m").tag(3600)
                    }
                    .pickerStyle(.segmented)
                    .labelsHidden()
                    .frame(width: 220)
                }

                GridRow {
                    Text("Startup")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                    Toggle("Start automatically on launch (off by default)", isOn: $proxy.autoStart)
                        .toggleStyle(.checkbox)
                        .font(.system(size: 12))
                }

                GridRow(alignment: .top) {
                    Text("Model aliases")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                        .padding(.top, 4)

                    VStack(alignment: .leading, spacing: 8) {
                        ForEach(proxy.modelAliases.keys.sorted(), id: \.self) { fromKey in
                            HStack(spacing: 8) {
                                Text(fromKey)
                                    .font(.system(size: 12).monospaced())
                                Text("→")
                                    .foregroundStyle(.tertiary)
                                Text(proxy.modelAliases[fromKey] ?? "")
                                    .font(.system(size: 12).monospaced())
                                    .foregroundStyle(.secondary)
                                Spacer()
                                Button {
                                    proxy.removeAlias(fromKey)
                                } label: {
                                    Image(systemName: "xmark")
                                        .font(.system(size: 10))
                                        .foregroundStyle(.secondary)
                                }
                                .buttonStyle(.plain)
                                .accessibilityLabel("Remove alias \(fromKey)")
                            }
                        }

                        HStack(spacing: 8) {
                            TextField("From (e.g. gpt-4o)", text: $ui.aliasFrom)
                                .textFieldStyle(.roundedBorder)
                                .font(.system(size: 12).monospaced())
                                .frame(minWidth: 110, idealWidth: 150, maxWidth: 180)
                            Text("→")
                                .foregroundStyle(.tertiary)
                            TextField("To (e.g. gemini-2.5-pro)", text: $ui.aliasTo)
                                .textFieldStyle(.roundedBorder)
                                .font(.system(size: 12).monospaced())
                                .frame(minWidth: 120, idealWidth: 170, maxWidth: 210)
                            Button("Add") {
                                proxy.addAlias(from: ui.aliasFrom, to: ui.aliasTo)
                                ui.aliasFrom = ""
                                ui.aliasTo = ""
                            }
                            .buttonStyle(.bordered)
                            .controlSize(.small)
                            .disabled(
                                ui.aliasFrom.trimmingCharacters(in: .whitespaces).isEmpty
                                    || ui.aliasTo.trimmingCharacters(in: .whitespaces).isEmpty
                            )
                        }
                    }
                }
            }
        }
    }

    // MARK: - Usage, Cooldowns, Models & Logs

    private var usageAndLogsSection: some View {
        let totalTokens = proxy.status.inputTokens + proxy.status.outputTokens + proxy.status.cachedTokens
        let successRate: String = {
            guard proxy.status.totalRequests > 0 else { return "—" }
            let okCount = max(0, proxy.status.totalRequests - proxy.status.totalErrors)
            let pct = Double(okCount) / Double(proxy.status.totalRequests) * 100.0
            return String(format: "%.0f%%", pct)
        }()
        let filteredLogs = proxy.status.recentLogs.filter { entry in
            switch ui.logFilter {
            case .all: return true
            case .errors: return entry.status >= 400
            case .streaming: return entry.stream
            }
        }

        return VStack(alignment: .leading, spacing: 14) {
            HStack(spacing: 12) {
                Text("Usage & Recent Requests")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(.primary)

                Spacer()

                Picker("Log filter", selection: $ui.logFilter) {
                    ForEach(ProxyLogFilter.allCases) { f in
                        Text(f.rawValue).tag(f)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .frame(width: 210)

                if !proxy.status.recentLogs.isEmpty {
                    Button("Clear") {
                        proxy.clearLogs()
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                }
            }

            LazyVGrid(
                columns: [GridItem(.adaptive(minimum: 74), spacing: 16, alignment: .leading)],
                alignment: .leading,
                spacing: 12
            ) {
                statItem(label: "Requests", value: "\(proxy.status.totalRequests)")
                statItem(label: "Success", value: successRate)
                statItem(
                    label: "Errors",
                    value: "\(proxy.status.totalErrors)",
                    color: proxy.status.totalErrors > 0 ? Theme.statusDanger : .primary
                )
                statItem(label: "Retries", value: "\(proxy.status.totalRetries)")
                statItem(
                    label: "Tokens",
                    value: "\(totalTokens)",
                    sub: "\(proxy.status.inputTokens)/\(proxy.status.outputTokens)/\(proxy.status.cachedTokens)"
                )
                statItem(label: "Eligible", value: "\(proxy.status.eligibleAccounts)")
                HStack(alignment: .bottom, spacing: 8) {
                    statItem(
                        label: "Cooldowns",
                        value: "\(proxy.status.cooldownCount)",
                        color: proxy.status.cooldownCount > 0 ? Theme.statusWarn : .primary
                    )
                    if proxy.status.cooldownCount > 0 {
                        Button("Reset") {
                            proxy.resetCooldowns()
                        }
                        .buttonStyle(.link)
                        .font(.system(size: 11.5))
                    }
                }
            }

            if !proxy.status.cooldowns.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(proxy.status.cooldowns) { cd in
                        Text("\(cd.email) · \(cd.reason) · \(cd.remainingSecs)s left · \(cd.failures)f")
                            .font(.system(size: 11.5).monospacedDigit())
                            .foregroundStyle(Theme.statusWarn)
                    }
                }
            }

            if !proxy.selectableModels.isEmpty {
                DisclosureGroup("Available Models (\(proxy.selectableModels.count))", isExpanded: $ui.modelsExpanded) {
                    LazyVGrid(columns: [GridItem(.adaptive(minimum: 200), spacing: 8)], alignment: .leading, spacing: 6) {
                        ForEach(proxy.selectableModels, id: \.self) { modelId in
                            Button {
                                proxy.copyText(modelId, label: "Copied \(modelId)")
                            } label: {
                                HStack(spacing: 6) {
                                    Text(modelId)
                                        .font(.system(size: 11.5).monospaced())
                                        .foregroundStyle(.primary)
                                        .lineLimit(1)
                                    Spacer()
                                    Image(systemName: "doc.on.doc")
                                        .font(.system(size: 10))
                                        .foregroundStyle(.tertiary)
                                }
                                .padding(.horizontal, 8)
                                .padding(.vertical, 4)
                                .contentShape(Rectangle())
                            }
                            .buttonStyle(.plain)
                        }
                    }
                    .padding(.top, 6)
                }
                .font(.system(size: 12, weight: .medium))
            }

            if filteredLogs.isEmpty {
                Text("No matching proxy requests.")
                    .font(.system(size: 12))
                    .foregroundStyle(.secondary)
                    .padding(.top, 4)
            } else {
                LazyVStack(spacing: 0) {
                    ForEach(filteredLogs) { entry in
                        ProxyLogRow(
                            entry: entry,
                            isExpanded: ui.expandedLogID == entry.id,
                            onToggleExpand: {
                                ui.expandedLogID = (ui.expandedLogID == entry.id) ? nil : entry.id
                            },
                            onCopyError: { text in
                                proxy.copyText(text, label: "Copied request detail")
                            }
                        )
                        Divider()
                    }
                }
            }
        }
    }

    private var selectedAccountTag: String {
        let currentPin = proxy.pinnedAccount.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !currentPin.isEmpty else { return "" }
        if let match = mergedAvailableEmails.first(where: { $0.caseInsensitiveCompare(currentPin) == .orderedSame }) {
            return match
        }
        return currentPin
    }

    private var mergedAvailableEmails: [String] {
        var seen = Set<String>()
        var result: [String] = []
        for raw in availableEmails {
            let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !trimmed.isEmpty else { continue }
            let key = trimmed.lowercased()
            if seen.insert(key).inserted {
                result.append(trimmed)
            }
        }
        let currentPin = proxy.pinnedAccount.trimmingCharacters(in: .whitespacesAndNewlines)
        if !currentPin.isEmpty, seen.insert(currentPin.lowercased()).inserted {
            result.insert(currentPin, at: 0)
        }
        return result
    }

    private func statItem(label: String, value: String, color: Color = .primary, sub: String? = nil) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(label)
                .font(.system(size: 11))
                .foregroundStyle(.secondary)
            Text(value)
                .font(.system(size: 14, weight: .semibold).monospacedDigit())
                .foregroundStyle(color)
            if let sub {
                Text(sub)
                    .font(.system(size: 11).monospacedDigit())
                    .foregroundStyle(.tertiary)
            }
        }
    }
}

private struct ProxyLogRow: View {
    let entry: ProxyLogEntry
    let isExpanded: Bool
    let onToggleExpand: () -> Void
    let onCopyError: (String) -> Void

    private static let timeFormatter: DateFormatter = {
        let f = DateFormatter()
        f.dateFormat = "HH:mm:ss"
        return f
    }()

    var body: some View {
        let tsDate = Date(timeIntervalSince1970: TimeInterval(entry.tsMs) / 1000.0)
        let timeStr = Self.timeFormatter.string(from: tsDate)
        let accountStr = entry.accountEmail.map { Theme.emailHandle($0) } ?? "—"
        let statusColor: Color = entry.status >= 400 ? Theme.statusDanger : .secondary

        VStack(alignment: .leading, spacing: 6) {
            Button(action: onToggleExpand) {
                HStack(spacing: 8) {
                    Text(timeStr)
                        .foregroundStyle(.tertiary)
                    Text("· \(entry.method) \(entry.path)")
                        .foregroundStyle(.primary)
                        .lineLimit(1)
                    Text("· \(entry.resolvedModel) → \(accountStr)")
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                    Spacer()
                    Text("\(entry.status)")
                        .foregroundStyle(statusColor)
                    Text("· \(entry.latencyMs)ms")
                        .foregroundStyle(.tertiary)
                }
                .font(.system(size: 11.5).monospacedDigit())
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if isExpanded {
                VStack(alignment: .leading, spacing: 4) {
                    Text(
                        "Format: \(entry.format) · Stream: \(entry.stream ? "yes" : "no") · Requested: \(entry.requestedModel) · Resolved: \(entry.resolvedModel)"
                    )
                    .font(.system(size: 11.5).monospacedDigit())
                    .foregroundStyle(.secondary)

                    Text(
                        "Account: \(entry.accountEmail ?? "—") · Tokens: \(entry.inputTokens) in / \(entry.outputTokens) out / \(entry.cachedTokens) cached · Latency: \(entry.latencyMs)ms"
                    )
                    .font(.system(size: 11.5).monospacedDigit())
                    .foregroundStyle(.secondary)

                    if let err = entry.error, !err.isEmpty {
                        HStack(spacing: 8) {
                            Text(err)
                                .font(.system(size: 11.5).monospaced())
                                .foregroundStyle(Theme.statusDanger)
                                .textSelection(.enabled)
                            Spacer()
                            Button("Copy") {
                                onCopyError(err)
                            }
                            .buttonStyle(.link)
                            .font(.system(size: 11.5))
                        }
                    }
                }
                .padding(.leading, 12)
                .padding(.bottom, 4)
            }
        }
        .padding(.vertical, 8)
    }
}
