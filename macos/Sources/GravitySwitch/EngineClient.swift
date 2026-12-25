import Foundation

enum EngineClientError: LocalizedError, Sendable {
    case binaryNotFound
    case commandFailed(String)
    case invalidJSON(String)

    var errorDescription: String? {
        switch self {
        case .binaryNotFound:
            return "gravity-switch binary not found"
        case .commandFailed(let message):
            return message
        case .invalidJSON(let message):
            return "Invalid engine JSON: \(message)"
        }
    }
}

private struct ServeResponseEnvelope<T: Decodable>: Decodable {
    let id: UInt64
    let ok: Bool
    let result: T?
    let error: String?
}

private final class ProcessRegistry: @unchecked Sendable {
    private let lock = NSLock()
    private var serveProcess: Process?
    private var serveStdin: FileHandle?
    private var addProcess: Process?

    func setServe(process: Process?, stdin: FileHandle?) {
        lock.lock()
        serveProcess = process
        serveStdin = stdin
        lock.unlock()
    }

    func setAdd(process: Process?) {
        lock.lock()
        addProcess = process
        lock.unlock()
    }

    func terminateAdd() {
        lock.lock()
        let proc = addProcess
        addProcess = nil
        lock.unlock()
        if let proc, proc.isRunning {
            proc.terminate()
        }
    }

    func shutdownAllSync() {
        lock.lock()
        let sProc = serveProcess
        let sStdin = serveStdin
        let aProc = addProcess
        serveProcess = nil
        serveStdin = nil
        addProcess = nil
        lock.unlock()

        try? sStdin?.close()
        if let sProc, sProc.isRunning {
            sProc.terminate()
        }
        if let aProc, aProc.isRunning {
            aProc.terminate()
        }
    }
}

private final class ServeSession: @unchecked Sendable {
    let process: Process
    let stdinHandle: FileHandle
    let stdoutHandle: FileHandle
    private let ioLock = NSLock()
    private let stateLock = NSLock()
    private var buffer = Data()

    init(binaryURL: URL) throws {
        let process = Process()
        process.executableURL = binaryURL
        process.arguments = ["serve"]

        let stdinPipe = Pipe()
        let stdoutPipe = Pipe()
        let stderrPipe = Pipe()
        process.standardInput = stdinPipe
        process.standardOutput = stdoutPipe
        process.standardError = stderrPipe

        // Drain stderr asynchronously so the child never blocks on a full stderr pipe.
        stderrPipe.fileHandleForReading.readabilityHandler = { handle in
            _ = handle.availableData
        }

        try process.run()
        _ = fcntl(stdinPipe.fileHandleForWriting.fileDescriptor, F_SETNOSIGPIPE, 1)
        self.process = process
        self.stdinHandle = stdinPipe.fileHandleForWriting
        self.stdoutHandle = stdoutPipe.fileHandleForReading
    }

    var isRunning: Bool {
        process.isRunning
    }

    func sendAndReceiveLine(jsonLine: Data, timeoutSeconds: TimeInterval = 25.0) throws -> Data {
        ioLock.lock()
        defer { ioLock.unlock() }

        let semaphore = DispatchSemaphore(value: 0)
        var resolvedLine: Data?
        var eofReached = false
        var signaled = false

        func popLineLocked() -> Data? {
            while let newlineIdx = buffer.firstIndex(of: 0x0A) {
                let line = buffer.subdata(in: buffer.startIndex..<newlineIdx)
                buffer.removeSubrange(buffer.startIndex...newlineIdx)
                if !line.isEmpty {
                    return line
                }
            }
            return nil
        }

        stdoutHandle.readabilityHandler = { [weak self] handle in
            guard let self else { return }
            let chunk = handle.availableData
            self.stateLock.lock()
            if chunk.isEmpty {
                eofReached = true
                if !signaled {
                    signaled = true
                    semaphore.signal()
                }
            } else {
                self.buffer.append(chunk)
                if resolvedLine == nil, let line = popLineLocked() {
                    resolvedLine = line
                    if !signaled {
                        signaled = true
                        semaphore.signal()
                    }
                }
            }
            self.stateLock.unlock()
        }

        defer {
            stdoutHandle.readabilityHandler = nil
        }

        var payload = jsonLine
        payload.append(0x0A)
        try stdinHandle.write(contentsOf: payload)

        // Check if a complete line was already buffered before this write.
        stateLock.lock()
        if resolvedLine == nil, let line = popLineLocked() {
            resolvedLine = line
            if !signaled {
                signaled = true
                semaphore.signal()
            }
        }
        stateLock.unlock()

        let waitResult = semaphore.wait(timeout: .now() + timeoutSeconds)

        stateLock.lock()
        let line = resolvedLine
        let hitEOF = eofReached
        stateLock.unlock()

        if let line {
            return line
        }
        if waitResult == .timedOut {
            terminate()
            throw EngineClientError.commandFailed("Warm engine worker timed out after \(Int(timeoutSeconds))s")
        }
        if hitEOF {
            throw EngineClientError.commandFailed("Warm engine worker closed stdout")
        }
        throw EngineClientError.commandFailed("Warm engine worker failed to return response")
    }

    func terminate() {
        stdoutHandle.readabilityHandler = nil
        try? stdinHandle.close()
        if process.isRunning {
            process.terminate()
        }
    }
}

actor EngineClient {
    private let registry = ProcessRegistry()
    private var isSwitchInFlight = false
    private var switchWaiters: [CheckedContinuation<Void, Never>] = []
    private var isServeInFlight = false
    private var serveWaiters: [CheckedContinuation<Void, Never>] = []
    private var serveSession: ServeSession?
    private var nextRequestID: UInt64 = 1
    private var cachedBinaryURL: URL?

    func fetchStatus(cached: Bool, activeOnly: Bool) async throws -> StatusPayload {
        let req: [String: Any] = [
            "id": allocID(),
            "cmd": "status",
            "cached": cached,
            "active_only": activeOnly
        ]
        var fallbackArgs = ["status", "--json"]
        if cached { fallbackArgs.append("--cached") }
        if activeOnly { fallbackArgs.append("--active-only") }
        return try await runServeOrFallback(requestDict: req, fallbackArgs: fallbackArgs, allowRetry: true)
    }

    func refreshPool() async throws -> StatusPayload {
        let req: [String: Any] = [
            "id": allocID(),
            "cmd": "refresh"
        ]
        return try await runServeOrFallback(requestDict: req, fallbackArgs: ["refresh", "--json"], allowRetry: true)
    }

    func switchAccount(email: String, autoResume: Bool) async throws -> SwitchPayload {
        try await withSwitchLock {
            let req: [String: Any] = [
                "id": self.allocID(),
                "cmd": "switch",
                "email": email,
                "no_resume": !autoResume
            ]
            var fallbackArgs = ["switch", email, "--json"]
            if !autoResume { fallbackArgs.append("--no-resume") }
            return try await self.runServeOrFallback(
                requestDict: req,
                fallbackArgs: fallbackArgs,
                allowRetry: false,
                timeoutSeconds: 45.0
            )
        }
    }

    func switchNext(
        family: WatchFamily,
        strategy: SwitchStrategy,
        excludedEmails: [String],
        autoResume: Bool
    ) async throws -> SwitchPayload {
        try await withSwitchLock {
            let req: [String: Any] = [
                "id": self.allocID(),
                "cmd": "next",
                "family": family.rawValue,
                "strategy": strategy.rawValue,
                "exclude": excludedEmails,
                "no_resume": !autoResume
            ]
            var fallbackArgs = [
                "next",
                "--family", family.rawValue,
                "--strategy", strategy.rawValue,
                "--json"
            ]
            for email in excludedEmails {
                fallbackArgs.append("--exclude")
                fallbackArgs.append(email)
            }
            if !autoResume { fallbackArgs.append("--no-resume") }
            return try await self.runServeOrFallback(
                requestDict: req,
                fallbackArgs: fallbackArgs,
                allowRetry: false,
                timeoutSeconds: 45.0
            )
        }
    }

    func removeAccount(email: String) async throws -> RemoveAccountPayload {
        let req: [String: Any] = [
            "id": allocID(),
            "cmd": "remove",
            "email": email
        ]
        return try await runServeOrFallback(requestDict: req, fallbackArgs: ["remove", email, "--json"], allowRetry: false)
    }

    func verifyUrl(email: String, open: Bool) async throws -> VerifyUrlPayload {
        let req: [String: Any] = [
            "id": allocID(),
            "cmd": "verify-url",
            "email": email,
            "open": open
        ]
        var fallbackArgs = ["verify-url", email, "--json"]
        if open { fallbackArgs.append("--open") }
        return try await runServeOrFallback(requestDict: req, fallbackArgs: fallbackArgs, allowRetry: true)
    }

    func syncActive() async throws -> SyncActivePayload {
        let req: [String: Any] = [
            "id": allocID(),
            "cmd": "sync-active"
        ]
        return try await runServeOrFallback(requestDict: req, fallbackArgs: ["sync-active", "--json"], allowRetry: true)
    }

    func proxyStart(
        port: Int,
        lanAccess: Bool,
        apiKey: String,
        modelAliases: [String: String],
        idleTimeoutSecs: Int = 0,
        maxLogs: Int? = nil,
        pinnedAccount: String? = nil,
        strictPin: Bool = false
    ) async throws -> ProxyStatusPayload {
        var req: [String: Any] = [
            "id": allocID(),
            "cmd": "proxy-start",
            "port": port,
            "lan_access": lanAccess,
            "api_key": apiKey,
            "model_aliases": modelAliases,
            "idle_timeout_secs": idleTimeoutSecs,
            "strict_pin": strictPin
        ]
        if let maxLogs {
            req["max_logs"] = maxLogs
        }
        if let pinnedAccount {
            let trimmed = pinnedAccount.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmed.isEmpty {
                req["pinned_account"] = trimmed
            }
        }
        return try await runServeOrFallback(
            requestDict: req,
            fallbackArgs: ["proxy", "status", "--json"],
            allowRetry: false
        )
    }

    func proxySetPin(email: String?, strict: Bool) async throws -> ProxyStatusPayload {
        var req: [String: Any] = [
            "id": allocID(),
            "cmd": "proxy-set-pin",
            "strict": strict
        ]
        if let email {
            let trimmed = email.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmed.isEmpty {
                req["email"] = trimmed
            }
        }
        return try await runServeOrFallback(
            requestDict: req,
            fallbackArgs: ["proxy", "status", "--json"],
            allowRetry: false
        )
    }

    func proxyStop() async throws -> ProxyStatusPayload {
        let req: [String: Any] = [
            "id": allocID(),
            "cmd": "proxy-stop"
        ]
        return try await runServeOrFallback(
            requestDict: req,
            fallbackArgs: ["proxy", "status", "--json"],
            allowRetry: false
        )
    }

    func proxyStatus(sinceSeq: Int? = nil, maxLogs: Int? = nil) async throws -> ProxyStatusPayload {
        var req: [String: Any] = [
            "id": allocID(),
            "cmd": "proxy-status"
        ]
        if let sinceSeq {
            req["since_seq"] = sinceSeq
        }
        if let maxLogs {
            req["max_logs"] = maxLogs
        }
        return try await runServeOrFallback(
            requestDict: req,
            fallbackArgs: ["proxy", "status", "--json"],
            allowRetry: true
        )
    }

    func proxyClearLogs() async throws -> ProxyStatusPayload {
        let req: [String: Any] = [
            "id": allocID(),
            "cmd": "proxy-clear-logs"
        ]
        return try await runServeOrFallback(
            requestDict: req,
            fallbackArgs: ["proxy", "status", "--json"],
            allowRetry: false
        )
    }

    func proxyResetCooldowns() async throws -> ProxyStatusPayload {
        let req: [String: Any] = [
            "id": allocID(),
            "cmd": "proxy-reset-cooldowns"
        ]
        return try await runServeOrFallback(
            requestDict: req,
            fallbackArgs: ["proxy", "status", "--json"],
            allowRetry: false
        )
    }

    func addAccount(timeoutSecs: Int = 180) async throws -> AddAccountPayload {
        try await runJSON(args: ["add", "--timeout-secs", "\(timeoutSecs)", "--json"], trackAddProcess: true)
    }

    func cancelAddAccount() {
        registry.terminateAdd()
    }

    nonisolated func shutdownSync() {
        registry.shutdownAllSync()
    }

    private func allocID() -> UInt64 {
        let id = nextRequestID
        nextRequestID += 1
        return id
    }

    private func ensureServeSession() throws -> ServeSession {
        if let existing = serveSession, existing.isRunning {
            return existing
        }
        serveSession?.terminate()
        serveSession = nil
        registry.setServe(process: nil, stdin: nil)
        guard let binaryURL = resolveBinaryURL() else {
            throw EngineClientError.binaryNotFound
        }
        do {
            let created = try ServeSession(binaryURL: binaryURL)
            serveSession = created
            registry.setServe(process: created.process, stdin: created.stdinHandle)
            return created
        } catch {
            cachedBinaryURL = nil
            throw error
        }
    }

    private func runServeOrFallback<T: Decodable & Sendable>(
        requestDict: [String: Any],
        fallbackArgs: [String],
        allowRetry: Bool,
        timeoutSeconds: TimeInterval = 25.0
    ) async throws -> T {
        try await withServeLock {
            let requestData = try JSONSerialization.data(withJSONObject: requestDict, options: [])
            let maxAttempts = allowRetry ? 2 : 1

            for attempt in 0..<maxAttempts {
                do {
                    let session = try self.ensureServeSession()
                    let lineData = try await self.performServeIO(
                        session: session,
                        requestData: requestData,
                        timeoutSeconds: timeoutSeconds
                    )
                    let envelope = try JSONDecoder().decode(ServeResponseEnvelope<T>.self, from: lineData)
                    if envelope.ok, let result = envelope.result {
                        return result
                    }
                    throw EngineClientError.commandFailed(envelope.error ?? "Engine command failed")
                } catch let err as EngineClientError {
                    if case .commandFailed = err, self.serveSession?.isRunning == true {
                        throw err
                    }
                    self.serveSession?.terminate()
                    self.serveSession = nil
                    self.registry.setServe(process: nil, stdin: nil)
                    if !allowRetry {
                        throw err
                    }
                    if attempt == maxAttempts - 1 {
                        return try await self.runJSON(args: fallbackArgs)
                    }
                } catch {
                    self.serveSession?.terminate()
                    self.serveSession = nil
                    self.registry.setServe(process: nil, stdin: nil)
                    if !allowRetry {
                        throw error
                    }
                    if attempt == maxAttempts - 1 {
                        return try await self.runJSON(args: fallbackArgs)
                    }
                }
            }

            return try await self.runJSON(args: fallbackArgs)
        }
    }

    private func performServeIO(
        session: ServeSession,
        requestData: Data,
        timeoutSeconds: TimeInterval
    ) async throws -> Data {
        try await withCheckedThrowingContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                do {
                    let line = try session.sendAndReceiveLine(jsonLine: requestData, timeoutSeconds: timeoutSeconds)
                    continuation.resume(returning: line)
                } catch {
                    continuation.resume(throwing: error)
                }
            }
        }
    }

    private func withServeLock<T: Sendable>(_ operation: () async throws -> T) async throws -> T {
        if isServeInFlight {
            await withCheckedContinuation { continuation in
                serveWaiters.append(continuation)
            }
        }
        isServeInFlight = true
        defer {
            if !serveWaiters.isEmpty {
                let next = serveWaiters.removeFirst()
                next.resume()
            } else {
                isServeInFlight = false
            }
        }
        return try await operation()
    }

    private func withSwitchLock<T: Sendable>(_ operation: () async throws -> T) async throws -> T {
        if isSwitchInFlight {
            await withCheckedContinuation { continuation in
                switchWaiters.append(continuation)
            }
        }
        isSwitchInFlight = true
        defer {
            if !switchWaiters.isEmpty {
                let next = switchWaiters.removeFirst()
                next.resume()
            } else {
                isSwitchInFlight = false
            }
        }
        return try await operation()
    }

    private func resolveBinaryURL() -> URL? {
        if let cached = cachedBinaryURL {
            if FileManager.default.isExecutableFile(atPath: cached.path) {
                return cached
            }
            cachedBinaryURL = nil
        }
        let resolved = Self.findBinaryURL()
        cachedBinaryURL = resolved
        return resolved
    }

    nonisolated static func findBinaryURL() -> URL? {
        let fm = FileManager.default
        var candidates: [URL] = []

        if let execURL = Bundle.main.executableURL {
            candidates.append(execURL.deletingLastPathComponent().appendingPathComponent("gravity-switch"))
        }
        let homeBin = fm.homeDirectoryForCurrentUser.appendingPathComponent(".local/bin/gravity-switch")
        candidates.append(homeBin)
        let cargoBin = fm.homeDirectoryForCurrentUser.appendingPathComponent(".cargo/bin/gravity-switch")
        candidates.append(cargoBin)
        candidates.append(URL(fileURLWithPath: "/usr/local/bin/gravity-switch"))
        candidates.append(URL(fileURLWithPath: "/opt/homebrew/bin/gravity-switch"))

        return candidates.first { fm.isExecutableFile(atPath: $0.path) }
    }

    private func runJSON<T: Decodable & Sendable>(args: [String], trackAddProcess: Bool = false) async throws -> T {
        guard let binaryURL = resolveBinaryURL() else {
            throw EngineClientError.binaryNotFound
        }

        do {
            let (exitCode, stdoutData, stderrData) = try await executeProcess(
                executable: binaryURL,
                arguments: args,
                trackAddProcess: trackAddProcess
            )
            let decoder = JSONDecoder()

            if exitCode != 0 {
                if let errPayload = try? decoder.decode(EngineErrorPayload.self, from: stdoutData) {
                    throw EngineClientError.commandFailed(errPayload.error)
                }
                let stdoutStr = String(data: stdoutData, encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
                let stderrStr = String(data: stderrData, encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
                let msg = !stderrStr.isEmpty ? stderrStr : (!stdoutStr.isEmpty ? stdoutStr : "Exit code \(exitCode)")
                throw EngineClientError.commandFailed(msg)
            }

            do {
                return try decoder.decode(T.self, from: stdoutData)
            } catch {
                throw EngineClientError.invalidJSON(error.localizedDescription)
            }
        } catch let err as EngineClientError {
            throw err
        } catch {
            cachedBinaryURL = nil
            throw error
        }
    }

    private func executeProcess(
        executable: URL,
        arguments: [String],
        trackAddProcess: Bool = false
    ) async throws -> (Int32, Data, Data) {
        let process = Process()
        process.executableURL = executable
        process.arguments = arguments

        let stdoutPipe = Pipe()
        let stderrPipe = Pipe()
        process.standardOutput = stdoutPipe
        process.standardError = stderrPipe

        if trackAddProcess {
            registry.setAdd(process: process)
        }

        let reg = registry
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                process.terminationHandler = { proc in
                    if trackAddProcess {
                        reg.setAdd(process: nil)
                    }
                    let out = stdoutPipe.fileHandleForReading.readDataToEndOfFile()
                    let err = stderrPipe.fileHandleForReading.readDataToEndOfFile()
                    continuation.resume(returning: (proc.terminationStatus, out, err))
                }

                do {
                    try process.run()
                    if Task.isCancelled {
                        process.terminate()
                    }
                } catch {
                    if trackAddProcess {
                        reg.setAdd(process: nil)
                    }
                    continuation.resume(throwing: error)
                }
            }
        } onCancel: {
            if trackAddProcess {
                reg.terminateAdd()
            } else if process.isRunning {
                process.terminate()
            }
        }
    }
}
