import AppKit
import Darwin
import Foundation
import Network
import Security
import SwiftUI

struct LiveTestOutcome: Equatable, Sendable {
    let ok: Bool
    let status: Int?
    let latencyMs: Int
    let replyPreview: String
    let error: String?
}

@MainActor
final class ProxyState: ObservableObject {
    @Published var status: ProxyStatusPayload = .stoppedDefault
    @Published var isBusy: Bool = false
    @Published var isTesting: Bool = false
    @Published var selfTestSteps: [ProxyTestStep] = []
    @Published var selfTestSummary: String?
    @Published var liveTestOutcome: LiveTestOutcome?
    @Published private(set) var cachedLanIPv4: String?
    @Published var portError: String?
    @Published var isVisible: Bool = false {
        didSet {
            updatePollingLoop()
            updatePathMonitor()
        }
    }
    var efficientMode: Bool = false

    var logLimit: Int {
        efficientMode ? 25 : 100
    }

    @Published var portText: String {
        didSet {
            let trimmed = portText.trimmingCharacters(in: .whitespacesAndNewlines)
            if let parsed = Int(trimmed), (1...65535).contains(parsed) {
                if portError != nil { portError = nil }
                UserDefaults.standard.set(parsed, forKey: Keys.port)
            } else {
                portError = "Enter a valid port (1–65535)"
            }
        }
    }
    @Published var lanAccess: Bool {
        didSet {
            UserDefaults.standard.set(lanAccess, forKey: Keys.lanAccess)
            if lanAccess {
                refreshLanIPv4()
            }
            updatePathMonitor()
        }
    }
    @Published var apiKey: String {
        didSet { UserDefaults.standard.set(apiKey, forKey: Keys.apiKey) }
    }
    @Published var autoStart: Bool {
        didSet { UserDefaults.standard.set(autoStart, forKey: Keys.autoStart) }
    }
    @Published var idleTimeoutSecs: Int {
        didSet { UserDefaults.standard.set(idleTimeoutSecs, forKey: Keys.idleTimeoutSecs) }
    }
    @Published var modelAliases: [String: String] {
        didSet { UserDefaults.standard.set(modelAliases, forKey: Keys.modelAliases) }
    }
    @Published var pinnedAccount: String {
        didSet { UserDefaults.standard.set(pinnedAccount, forKey: Keys.pinnedAccount) }
    }
    @Published var strictPin: Bool {
        didSet { UserDefaults.standard.set(strictPin, forKey: Keys.strictPin) }
    }

    var onNotice: ((String, Bool) -> Void)?
    var onPinChanged: ((String?, Bool) -> Void)?

    private enum Keys {
        static let port = "gs.proxy.port"
        static let lanAccess = "gs.proxy.lanAccess"
        static let apiKey = "gs.proxy.apiKey"
        static let autoStart = "gs.proxy.autoStart"
        static let idleTimeoutSecs = "gs.proxy.idleTimeoutSecs"
        static let modelAliases = "gs.proxy.modelAliases"
        static let pinnedAccount = "gs.proxy.pinnedAccount"
        static let strictPin = "gs.proxy.strictPin"
    }

    private let client: EngineClient
    private var pollTask: Task<Void, Never>?
    private var pathMonitor: NWPathMonitor?
    private let pathMonitorQueue = DispatchQueue(label: "com.gravityswitch.path-monitor", qos: .utility)
    private var hasAutoStarted = false
    private var lastNotifiedPinEmail: String?
    private var lastNotifiedStrictPin: Bool = false

    init(client: EngineClient) {
        self.client = client
        let defaults = UserDefaults.standard
        let storedPort = defaults.object(forKey: Keys.port) as? Int ?? 8045
        let clampedPort = (1...65535).contains(storedPort) ? storedPort : 8045
        self.portText = "\(clampedPort)"
        self.lanAccess = defaults.bool(forKey: Keys.lanAccess)
        self.apiKey = defaults.string(forKey: Keys.apiKey) ?? ""
        self.autoStart = defaults.object(forKey: Keys.autoStart) as? Bool ?? false
        self.idleTimeoutSecs = defaults.object(forKey: Keys.idleTimeoutSecs) as? Int ?? 1800
        self.modelAliases = defaults.dictionary(forKey: Keys.modelAliases) as? [String: String] ?? [:]
        self.pinnedAccount = (defaults.string(forKey: Keys.pinnedAccount) ?? "")
            .trimmingCharacters(in: .whitespacesAndNewlines)
        self.strictPin = defaults.bool(forKey: Keys.strictPin)
        self.lastNotifiedPinEmail = self.pinnedAccount.isEmpty ? nil : self.pinnedAccount.lowercased()
        self.lastNotifiedStrictPin = self.strictPin
        if self.lanAccess {
            self.cachedLanIPv4 = Self.detectLocalIPv4()
            updatePathMonitor()
        }
    }

    var configuredPort: Int {
        if let parsed = Int(portText.trimmingCharacters(in: .whitespacesAndNewlines)), (1...65535).contains(parsed) {
            return parsed
        }
        if let stored = UserDefaults.standard.object(forKey: Keys.port) as? Int, (1...65535).contains(stored) {
            return stored
        }
        return 8045
    }

    private func validatedPort() -> Int? {
        let trimmed = portText.trimmingCharacters(in: .whitespacesAndNewlines)
        if let parsed = Int(trimmed), (1...65535).contains(parsed) {
            if portError != nil { portError = nil }
            return parsed
        }
        portError = "Enter a valid port (1–65535)"
        onNotice?("Invalid proxy port — enter a value between 1 and 65535", true)
        return nil
    }

    var lanIPv4: String? {
        cachedLanIPv4
    }

    func refreshLanIPv4() {
        let next = Self.detectLocalIPv4()
        if cachedLanIPv4 != next {
            cachedLanIPv4 = next
        }
    }

    func trimTransientCaches() {
        guard efficientMode else { return }
        selfTestSteps = []
        selfTestSummary = nil
        liveTestOutcome = nil
    }

    var displayHost: String {
        if lanAccess, let ip = lanIPv4 {
            return ip
        }
        return "127.0.0.1"
    }

    var activePort: Int {
        status.running ? status.port : configuredPort
    }

    var hasPendingRestartChanges: Bool {
        guard status.running else { return false }
        let keyMatches = status.apiKeySet == !apiKey.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        let localPin = normalizedPinEmail(pinnedAccount)
        let statusPin = normalizedPinEmail(status.pinnedAccount)
        let pinMatches = localPin?.lowercased() == statusPin?.lowercased()
        let strictMatches = (localPin == nil ? false : strictPin) == (statusPin == nil ? false : status.strictPin)
        return status.port != configuredPort
            || status.lanAccess != lanAccess
            || status.idleTimeoutSecs != idleTimeoutSecs
            || status.modelAliases != modelAliases
            || !keyMatches
            || !pinMatches
            || !strictMatches
    }

    var selectableModels: [String] {
        if !status.availableModels.isEmpty {
            return status.availableModels
        }
        return [
            "gemini-2.5-flash",
            "gemini-2.5-pro",
            "claude-sonnet-4-5",
            "claude-opus-4-5"
        ]
    }

    func startIfConfigured() {
        guard !hasAutoStarted else { return }
        hasAutoStarted = true
        if autoStart {
            startProxy()
        } else {
            refreshStatus()
        }
    }

    func startProxy() {
        guard !isBusy else { return }
        guard let port = validatedPort() else { return }
        if portText != "\(port)" { portText = "\(port)" }
        refreshLanIPv4()
        let pinEmail = normalizedPinEmail(pinnedAccount)
        let effectiveStrict = pinEmail == nil ? false : strictPin
        isBusy = true

        Task { [weak self] in
            guard let self else { return }
            defer { self.isBusy = false }
            do {
                let next = try await self.client.proxyStart(
                    port: port,
                    lanAccess: self.lanAccess,
                    apiKey: self.apiKey,
                    modelAliases: self.modelAliases,
                    idleTimeoutSecs: self.idleTimeoutSecs,
                    maxLogs: self.logLimit,
                    pinnedAccount: pinEmail,
                    strictPin: effectiveStrict
                )
                self.applyStatus(next)
                self.onNotice?("Proxy listening on \(next.bindAddr)", false)
            } catch {
                self.onNotice?("Proxy start failed: \(error.localizedDescription)", true)
            }
        }
    }

    func applyAndRestartProxy() {
        guard !isBusy else { return }
        guard let port = validatedPort() else { return }
        if portText != "\(port)" { portText = "\(port)" }
        refreshLanIPv4()
        let pinEmail = normalizedPinEmail(pinnedAccount)
        let effectiveStrict = pinEmail == nil ? false : strictPin
        isBusy = true

        Task { [weak self] in
            guard let self else { return }
            defer { self.isBusy = false }
            do {
                if self.status.running {
                    _ = try await self.client.proxyStop()
                }
                let next = try await self.client.proxyStart(
                    port: port,
                    lanAccess: self.lanAccess,
                    apiKey: self.apiKey,
                    modelAliases: self.modelAliases,
                    idleTimeoutSecs: self.idleTimeoutSecs,
                    maxLogs: self.logLimit,
                    pinnedAccount: pinEmail,
                    strictPin: effectiveStrict
                )
                self.applyStatus(next)
                self.onNotice?("Proxy restarted on \(next.bindAddr)", false)
            } catch {
                self.onNotice?("Proxy restart failed: \(error.localizedDescription)", true)
            }
        }
    }

    func setPinnedAccount(_ email: String?, strict: Bool? = nil) {
        let normalized = normalizedPinEmail(email)
        let effectiveStrict = normalized == nil ? false : (strict ?? strictPin)

        Task { [weak self] in
            guard let self else { return }
            do {
                let next = try await self.client.proxySetPin(email: normalized, strict: effectiveStrict)
                self.applyStatus(next)
                if let resolved = self.normalizedPinEmail(next.pinnedAccount) {
                    let suffix = next.strictPin ? " (strict)" : ""
                    self.onNotice?("Proxy pinned to \(Theme.emailHandle(resolved))\(suffix)", false)
                } else {
                    self.onNotice?("Proxy set to full pool", false)
                }
            } catch {
                self.onNotice?("Failed to update proxy account: \(error.localizedDescription)", true)
            }
        }
    }

    func stopProxy() {
        guard !isBusy else { return }
        isBusy = true

        Task { [weak self] in
            guard let self else { return }
            defer { self.isBusy = false }
            do {
                let next = try await self.client.proxyStop()
                self.applyStatus(next)
                self.onNotice?("Proxy stopped", false)
            } catch {
                self.onNotice?("Proxy stop failed: \(error.localizedDescription)", true)
            }
        }
    }

    func refreshStatus() {
        if lanAccess {
            refreshLanIPv4()
        }
        Task { [weak self] in
            guard let self else { return }
            do {
                let next = try await self.client.proxyStatus(maxLogs: self.logLimit)
                self.applyStatus(next)
            } catch {
                if self.isVisible {
                    self.onNotice?("Proxy status error: \(error.localizedDescription)", true)
                }
            }
        }
    }

    func clearLogs() {
        Task { [weak self] in
            guard let self else { return }
            do {
                let next = try await self.client.proxyClearLogs()
                self.applyStatus(next)
            } catch {
                self.onNotice?("Failed to clear proxy logs: \(error.localizedDescription)", true)
            }
        }
    }

    func resetCooldowns() {
        Task { [weak self] in
            guard let self else { return }
            do {
                let next = try await self.client.proxyResetCooldowns()
                self.applyStatus(next)
                self.onNotice?("Cleared proxy cooldowns", false)
            } catch {
                self.onNotice?("Reset cooldowns failed: \(error.localizedDescription)", true)
            }
        }
    }

    func runSelfTest() {
        guard status.running, !isTesting else { return }
        isTesting = true
        selfTestSteps = []
        selfTestSummary = nil

        let port = status.port
        let key = apiKey.trimmingCharacters(in: .whitespacesAndNewlines)
        let requireAuth = status.apiKeySet

        Task { [weak self] in
            guard let self else { return }
            defer { self.isTesting = false }

            let base = "http://127.0.0.1:\(port)"
            var steps: [ProxyTestStep] = []

            steps.append(await Self.httpCheck(
                name: "GET /health",
                url: "\(base)/health",
                method: "GET",
                headers: [:],
                body: nil,
                expectedStatuses: Set([200])
            ))

            if requireAuth {
                steps.append(await Self.httpCheck(
                    name: "Auth guard (no key)",
                    url: "\(base)/v1/models",
                    method: "GET",
                    headers: [:],
                    body: nil,
                    expectedStatuses: Set([401])
                ))
            }

            var authHeaders: [String: String] = [:]
            if !key.isEmpty {
                authHeaders["Authorization"] = "Bearer \(key)"
            }

            steps.append(await Self.httpCheck(
                name: "GET /v1/models",
                url: "\(base)/v1/models",
                method: "GET",
                headers: authHeaders,
                body: nil,
                expectedStatuses: Set([200])
            ))

            steps.append(await Self.httpCheck(
                name: "GET /v1beta/models",
                url: "\(base)/v1beta/models",
                method: "GET",
                headers: key.isEmpty ? [:] : ["x-goog-api-key": key],
                body: nil,
                expectedStatuses: Set([200])
            ))

            let countBody = Data("{\"model\":\"claude-sonnet-4-5\",\"messages\":[{\"role\":\"user\",\"content\":\"hello\"}]}".utf8)
            var countHeaders = authHeaders
            countHeaders["Content-Type"] = "application/json"
            steps.append(await Self.httpCheck(
                name: "POST /v1/messages/count_tokens",
                url: "\(base)/v1/messages/count_tokens",
                method: "POST",
                headers: countHeaders,
                body: countBody,
                expectedStatuses: Set([200])
            ))

            self.selfTestSteps = steps
            let passed = steps.filter(\.ok).count
            self.selfTestSummary = "Self-test: \(passed)/\(steps.count) checks passed"
        }
    }

    func runLiveTest(format: ProxyLiveFormat, model: String) {
        guard status.running, !isTesting else { return }
        isTesting = true
        liveTestOutcome = nil

        let port = status.port
        let key = apiKey.trimmingCharacters(in: .whitespacesAndNewlines)

        Task { [weak self] in
            guard let self else { return }
            defer { self.isTesting = false }

            let base = "http://127.0.0.1:\(port)"
            let urlStr: String
            var headers: [String: String] = ["Content-Type": "application/json"]
            let bodyObj: [String: Any]

            switch format {
            case .openai:
                urlStr = "\(base)/v1/chat/completions"
                if !key.isEmpty { headers["Authorization"] = "Bearer \(key)" }
                bodyObj = [
                    "model": model,
                    "messages": [["role": "user", "content": "Reply with exactly: OK"]],
                    "max_tokens": 16
                ]
            case .anthropic:
                urlStr = "\(base)/v1/messages"
                if !key.isEmpty { headers["x-api-key"] = key }
                headers["anthropic-version"] = "2023-06-01"
                bodyObj = [
                    "model": model,
                    "messages": [["role": "user", "content": "Reply with exactly: OK"]],
                    "max_tokens": 16
                ]
            case .gemini:
                let encodedModel = Self.urlPathEncoded(model)
                urlStr = "\(base)/v1beta/models/\(encodedModel):generateContent"
                if !key.isEmpty { headers["x-goog-api-key"] = key }
                bodyObj = [
                    "contents": [["role": "user", "parts": [["text": "Reply with exactly: OK"]]]]
                ]
            }

            let started = Date()
            do {
                let bodyData = try JSONSerialization.data(withJSONObject: bodyObj, options: [])
                guard let url = URL(string: urlStr) else {
                    self.liveTestOutcome = LiveTestOutcome(ok: false, status: nil, latencyMs: 0, replyPreview: "", error: "Invalid URL")
                    return
                }
                var req = URLRequest(url: url, timeoutInterval: 25.0)
                req.httpMethod = "POST"
                for (k, v) in headers { req.setValue(v, forHTTPHeaderField: k) }
                req.httpBody = bodyData

                let (data, resp) = try await URLSession.shared.data(for: req)
                let ms = Int(Date().timeIntervalSince(started).magnitude * 1000)
                let code = (resp as? HTTPURLResponse)?.statusCode ?? 0
                let preview = Self.extractReplyPreview(format: format, data: data)
                let ok = (200..<300).contains(code)
                self.liveTestOutcome = LiveTestOutcome(
                    ok: ok,
                    status: code,
                    latencyMs: ms,
                    replyPreview: preview,
                    error: ok ? nil : (String(data: data, encoding: .utf8) ?? "HTTP \(code)")
                )
            } catch {
                let ms = Int(Date().timeIntervalSince(started).magnitude * 1000)
                self.liveTestOutcome = LiveTestOutcome(
                    ok: false,
                    status: nil,
                    latencyMs: ms,
                    replyPreview: "",
                    error: error.localizedDescription
                )
            }

            if let next = try? await self.client.proxyStatus() {
                self.applyStatus(next)
            }
        }
    }

    func snippet(for format: ProxySnippetFormat, model: String) -> String {
        let host = displayHost
        let port = activePort
        let keyVal = apiKey.trimmingCharacters(in: .whitespacesAndNewlines)
        let effectiveKey = keyVal.isEmpty ? "local" : keyVal

        switch format {
        case .curl:
            let url = Self.shellSingleQuoted("http://\(host):\(port)/v1/chat/completions")
            let authHeader = Self.shellSingleQuoted("Authorization: Bearer \(effectiveKey)")
            let jsonModel = Self.jsonEncoded(model)
            let payload = Self.shellSingleQuoted("{\"model\":\(jsonModel),\"messages\":[{\"role\":\"user\",\"content\":\"Hello\"}]}")
            return """
            curl \(url) \\
              -H \(authHeader) \\
              -H "Content-Type: application/json" \\
              -d \(payload)
            """
        case .python:
            let pyBase = Self.jsonEncoded("http://\(host):\(port)/v1")
            let pyKey = Self.jsonEncoded(effectiveKey)
            let pyModel = Self.jsonEncoded(model)
            return """
            from openai import OpenAI

            client = OpenAI(base_url=\(pyBase), api_key=\(pyKey))
            resp = client.chat.completions.create(
                model=\(pyModel),
                messages=[{"role": "user", "content": "Hello"}],
            )
            print(resp.choices[0].message.content)
            """
        case .claudeCode:
            let baseUrl = Self.shellSingleQuoted("http://\(host):\(port)")
            let token = Self.shellSingleQuoted(effectiveKey)
            let safeModel = Self.shellSingleQuoted(model)
            return """
            export ANTHROPIC_BASE_URL=\(baseUrl)
            export ANTHROPIC_AUTH_TOKEN=\(token)
            claude --model \(safeModel)
            """
        case .openai:
            let jsBase = Self.jsonEncoded("http://\(host):\(port)/v1")
            let jsKey = Self.jsonEncoded(effectiveKey)
            return """
            import OpenAI from "openai";

            const client = new OpenAI({
              baseURL: \(jsBase),
              apiKey: \(jsKey),
            });
            """
        case .gemini:
            let encodedModel = Self.urlPathEncoded(model)
            let url = Self.shellSingleQuoted("http://\(host):\(port)/v1beta/models/\(encodedModel):generateContent")
            let apiKeyHeader = Self.shellSingleQuoted("x-goog-api-key: \(effectiveKey)")
            return """
            curl \(url) \\
              -H \(apiKeyHeader) \\
              -H "Content-Type: application/json" \\
              -d '{"contents":[{"role":"user","parts":[{"text":"Hello"}]}]}'
            """
        }
    }

    func generateApiKey() {
        var bytes = [UInt8](repeating: 0, count: 16)
        let rc = SecRandomCopyBytes(kSecRandomDefault, bytes.count, &bytes)
        if rc == errSecSuccess {
            apiKey = "gs-" + bytes.map { String(format: "%02x", $0) }.joined()
        } else {
            apiKey = "gs-" + UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()
        }
    }

    func addAlias(from: String, to: String) {
        let src = from.trimmingCharacters(in: .whitespacesAndNewlines)
        let dst = to.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !src.isEmpty, !dst.isEmpty else { return }
        modelAliases[src] = dst
    }

    func removeAlias(_ from: String) {
        modelAliases.removeValue(forKey: from)
    }

    func copyText(_ text: String, label: String = "Copied") {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
        onNotice?(label, false)
    }

    func shutdown() {
        pollTask?.cancel()
        pollTask = nil
        stopPathMonitor()
    }

    private func updatePathMonitor() {
        let shouldMonitor = lanAccess || isVisible
        if shouldMonitor && pathMonitor == nil {
            let monitor = NWPathMonitor()
            monitor.pathUpdateHandler = { [weak self] _ in
                Task { @MainActor [weak self] in
                    guard let self, self.lanAccess || self.isVisible else { return }
                    self.refreshLanIPv4()
                }
            }
            monitor.start(queue: pathMonitorQueue)
            pathMonitor = monitor
        } else if !shouldMonitor {
            stopPathMonitor()
        }
    }

    private func stopPathMonitor() {
        pathMonitor?.cancel()
        pathMonitor = nil
    }

    private func applyStatus(_ next: ProxyStatusPayload) {
        let merged: ProxyStatusPayload
        if next.unchanged {
            merged = ProxyStatusPayload(
                running: next.running,
                bindAddr: next.bindAddr,
                port: next.port,
                lanAccess: next.lanAccess,
                apiKeySet: next.apiKeySet,
                totalRequests: next.totalRequests,
                totalErrors: next.totalErrors,
                totalRetries: next.totalRetries,
                inputTokens: next.inputTokens,
                outputTokens: next.outputTokens,
                cachedTokens: next.cachedTokens,
                cooldownCount: next.cooldownCount,
                uptimeSecs: next.uptimeSecs,
                modelAliases: next.modelAliases,
                recentLogs: status.recentLogs,
                eligibleAccounts: next.eligibleAccounts,
                availableModels: status.availableModels.isEmpty ? next.availableModels : status.availableModels,
                idleTimeoutSecs: next.idleTimeoutSecs,
                idleRemainingSecs: next.idleRemainingSecs,
                cooldowns: next.cooldowns,
                pinnedAccount: next.pinnedAccount,
                strictPin: next.strictPin,
                revision: next.revision > 0 ? next.revision : status.revision,
                unchanged: false
            )
        } else {
            merged = next
        }

        let authPin = normalizedPinEmail(merged.pinnedAccount)
        let authPinString = authPin ?? ""
        let authStrict = authPin == nil ? false : merged.strictPin
        if pinnedAccount != authPinString {
            pinnedAccount = authPinString
        }
        if strictPin != authStrict {
            strictPin = authStrict
        }
        let lowerPin = authPin?.lowercased()
        let prevPin = lastNotifiedPinEmail
        let prevStrict = lastNotifiedStrictPin
        if prevPin != lowerPin || prevStrict != authStrict {
            lastNotifiedPinEmail = lowerPin
            lastNotifiedStrictPin = authStrict
            onPinChanged?(authPin, authStrict)
        }

        if status != merged {
            status = merged
        }
        updatePollingLoop()
    }

    private func normalizedPinEmail(_ raw: String?) -> String? {
        guard let raw else { return nil }
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    private func updatePollingLoop() {
        let shouldPoll = isVisible || status.running
        if shouldPoll && pollTask == nil {
            pollTask = Task { [weak self] in
                while !Task.isCancelled {
                    try? await Task.sleep(nanoseconds: 2_000_000_000)
                    if Task.isCancelled { break }
                    await self?.pollOnce()
                }
            }
        } else if !shouldPoll {
            pollTask?.cancel()
            pollTask = nil
        }
    }

    private func pollOnce() async {
        do {
            let since = status.revision > 0 ? status.revision : nil
            let next = try await client.proxyStatus(sinceSeq: since, maxLogs: logLimit)
            applyStatus(next)
        } catch {
            // Silent on background ticks; explicit actions report errors.
        }
    }

    nonisolated private static func httpCheck(
        name: String,
        url: String,
        method: String,
        headers: [String: String],
        body: Data?,
        expectedStatuses: Set<Int>
    ) async -> ProxyTestStep {
        let started = Date()
        guard let parsedUrl = URL(string: url) else {
            return ProxyTestStep(name: name, ok: false, status: nil, latencyMs: 0, detail: "Invalid URL")
        }
        var req = URLRequest(url: parsedUrl, timeoutInterval: 10.0)
        req.httpMethod = method
        for (k, v) in headers { req.setValue(v, forHTTPHeaderField: k) }
        req.httpBody = body

        do {
            let (_, resp) = try await URLSession.shared.data(for: req)
            let ms = Int(Date().timeIntervalSince(started).magnitude * 1000)
            let code = (resp as? HTTPURLResponse)?.statusCode ?? 0
            let ok = expectedStatuses.contains(code)
            return ProxyTestStep(
                name: name,
                ok: ok,
                status: code,
                latencyMs: ms,
                detail: ok ? "HTTP \(code)" : "Unexpected HTTP \(code)"
            )
        } catch {
            let ms = Int(Date().timeIntervalSince(started).magnitude * 1000)
            return ProxyTestStep(name: name, ok: false, status: nil, latencyMs: ms, detail: error.localizedDescription)
        }
    }

    nonisolated private static func extractReplyPreview(format: ProxyLiveFormat, data: Data) -> String {
        guard let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            return String(data: data, encoding: .utf8)?.prefix(120).description ?? ""
        }
        switch format {
        case .openai:
            if let choices = obj["choices"] as? [[String: Any]],
               let msg = choices.first?["message"] as? [String: Any],
               let content = msg["content"] as? String {
                return content.trimmingCharacters(in: .whitespacesAndNewlines)
            }
        case .anthropic:
            if let content = obj["content"] as? [[String: Any]],
               let text = content.first?["text"] as? String {
                return text.trimmingCharacters(in: .whitespacesAndNewlines)
            }
        case .gemini:
            if let candidates = obj["candidates"] as? [[String: Any]],
               let content = candidates.first?["content"] as? [String: Any],
               let parts = content["parts"] as? [[String: Any]],
               let text = parts.first?["text"] as? String {
                return text.trimmingCharacters(in: .whitespacesAndNewlines)
            }
        }
        return String(data: data, encoding: .utf8)?.prefix(120).description ?? ""
    }

    nonisolated private static let modelPathAllowed: CharacterSet = {
        var set = CharacterSet.urlPathAllowed
        set.remove(charactersIn: "/:")
        return set
    }()

    nonisolated private static func urlPathEncoded(_ value: String) -> String {
        value.addingPercentEncoding(withAllowedCharacters: modelPathAllowed) ?? value
    }

    nonisolated private static func shellSingleQuoted(_ value: String) -> String {
        "'" + value.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }

    nonisolated private static func jsonEncoded(_ value: String) -> String {
        if let data = try? JSONSerialization.data(withJSONObject: [value], options: [.withoutEscapingSlashes]),
           let arrayJson = String(data: data, encoding: .utf8),
           arrayJson.count >= 2,
           arrayJson.first == "[",
           arrayJson.last == "]" {
            return String(arrayJson.dropFirst().dropLast())
        }
        var escaped = "\""
        for scalar in value.unicodeScalars {
            switch scalar {
            case "\"": escaped += "\\\""
            case "\\": escaped += "\\\\"
            case "\n": escaped += "\\n"
            case "\r": escaped += "\\r"
            case "\t": escaped += "\\t"
            case "\u{08}": escaped += "\\b"
            case "\u{0C}": escaped += "\\f"
            default:
                if scalar.value < 0x20 {
                    escaped += String(format: "\\u%04x", scalar.value)
                } else {
                    escaped.unicodeScalars.append(scalar)
                }
            }
        }
        escaped += "\""
        return escaped
    }

    nonisolated private static func detectLocalIPv4() -> String? {
        var ifaddr: UnsafeMutablePointer<ifaddrs>?
        guard getifaddrs(&ifaddr) == 0, let first = ifaddr else { return nil }
        defer { freeifaddrs(ifaddr) }

        var fallback: String?
        var ptr: UnsafeMutablePointer<ifaddrs>? = first
        while let current = ptr {
            let flags = Int32(current.pointee.ifa_flags)
            let isUp = (flags & IFF_UP) != 0
            let isLoopback = (flags & IFF_LOOPBACK) != 0
            if isUp && !isLoopback,
               let addr = current.pointee.ifa_addr,
               addr.pointee.sa_family == UInt8(AF_INET) {
                var hostname = [CChar](repeating: 0, count: Int(NI_MAXHOST))
                let res = getnameinfo(
                    addr,
                    socklen_t(addr.pointee.sa_len),
                    &hostname,
                    socklen_t(hostname.count),
                    nil,
                    0,
                    NI_NUMERICHOST
                )
                if res == 0 {
                    let ip = String(cString: hostname)
                    if !ip.hasPrefix("127.") {
                        let name = String(cString: current.pointee.ifa_name)
                        if name == "en0" {
                            return ip
                        }
                        if fallback == nil {
                            fallback = ip
                        }
                    }
                }
            }
            ptr = current.pointee.ifa_next
        }
        return fallback
    }
}
