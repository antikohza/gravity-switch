import AppKit
import Darwin
import Foundation
import SwiftUI
import UserNotifications

enum StatusFilter: String, CaseIterable, Identifiable, Hashable {
    case all = "All Accounts"
    case ready = "Ready"
    case blocked = "Needs Attention"

    var id: String { rawValue }

    var systemImage: String {
        switch self {
        case .all: return "person.2"
        case .ready: return "checkmark.circle"
        case .blocked: return "exclamationmark.triangle"
        }
    }
}

enum OverviewMode: Hashable {
    case none
    case pool
    case history
    case proxy
}

struct AppNotice: Equatable {
    let message: String
    let isError: Bool
    let timestamp: Date
}

@MainActor
final class AppState: ObservableObject {
    @Published var accounts: [AccountSummary] = []
    @Published private(set) var poolStats: PoolStats = .empty
    @Published private(set) var burnRate: BurnRateSummary?
    @Published var selectedAccountID: String?
    @Published var readyCount: Int = 0
    @Published var blockedCount: Int = 0
    @Published var lastPollMs: UInt64?
    @Published var isManualRefreshing: Bool = false
    private var isBackgroundPolling: Bool = false
    @Published var isSwitching: Bool = false
    @Published var isVerifying: Bool = false
    @Published var searchText: String = ""
    @Published var statusFilter: StatusFilter = .all
    @Published var overviewMode: OverviewMode = .none
    @Published var isAddingAccount: Bool = false
    @Published var addAccountError: String?
    @Published var pinnedProxyEmail: String?
    @Published var pinnedProxyStrict: Bool = false
    @Published var confirmingPinnedSwitchEmail: String?
    @Published var notice: AppNotice?
    @Published var switchHistory: [SwitchHistoryEntry] = []

    var onSetProxyPin: ((String?, Bool) -> Void)?

    // Persisted settings & per-account metadata
    @Published var watchFamily: WatchFamily {
        didSet { UserDefaults.standard.set(watchFamily.rawValue, forKey: Keys.watchFamily) }
    }
    @Published var switchStrategy: SwitchStrategy {
        didSet { UserDefaults.standard.set(switchStrategy.rawValue, forKey: Keys.switchStrategy) }
    }
    @Published var autoSwitch: Bool {
        didSet { UserDefaults.standard.set(autoSwitch, forKey: Keys.autoSwitch) }
    }
    @Published var showMenuBarPct: Bool {
        didSet { UserDefaults.standard.set(showMenuBarPct, forKey: Keys.showMenuBarPct) }
    }
    @Published var notificationsEnabled: Bool {
        didSet {
            UserDefaults.standard.set(notificationsEnabled, forKey: Keys.notificationsEnabled)
            if notificationsEnabled {
                requestNotificationPermissionIfBundled()
            }
        }
    }
    @Published var efficientMode: Bool {
        didSet {
            UserDefaults.standard.set(efficientMode, forKey: Keys.efficientMode)
            if efficientMode {
                reclaimMemory()
            }
        }
    }
    @Published var thresholdPct: Double {
        didSet { UserDefaults.standard.set(thresholdPct, forKey: Keys.thresholdPct) }
    }
    @Published var activePollSecs: Double {
        didSet {
            UserDefaults.standard.set(activePollSecs, forKey: Keys.activePollSecs)
            scheduleRestartPollingLoops()
        }
    }
    @Published var poolPollSecs: Double {
        didSet {
            UserDefaults.standard.set(poolPollSecs, forKey: Keys.poolPollSecs)
            scheduleRestartPollingLoops()
        }
    }
    @Published var excludedEmails: Set<String> {
        didSet {
            UserDefaults.standard.set(Array(excludedEmails).sorted(), forKey: Keys.excludedEmails)
        }
    }
    @Published var accountNotes: [String: String] {
        didSet {
            UserDefaults.standard.set(accountNotes, forKey: Keys.accountNotes)
        }
    }

    private enum Keys {
        static let watchFamily = "gs.watchFamily"
        static let switchStrategy = "gs.switchStrategy"
        static let autoSwitch = "gs.autoSwitch"
        static let showMenuBarPct = "gs.showMenuBarPct"
        static let notificationsEnabled = "gs.notificationsEnabled"
        static let efficientMode = "gs.efficientMode"
        static let thresholdPct = "gs.thresholdPct"
        static let activePollSecs = "gs.activePollSecs"
        static let poolPollSecs = "gs.poolPollSecs"
        static let excludedEmails = "gs.excludedEmails"
        static let accountNotes = "gs.accountNotes"
        static let switchHistory = "gs.switchHistory"
    }

    let client = EngineClient()
    private var hasStarted = false
    private var activePollTask: Task<Void, Never>?
    private var poolPollTask: Task<Void, Never>?
    private var restartDebounceTask: Task<Void, Never>?
    private var addAccountTask: Task<Void, Never>?
    private var inFlightPollTask: Task<Void, Never>?
    private var lastBurnRateRefresh: Date?
    private var lastStalePoolCheck: Date?
    private var switchEpoch: Int = 0
    private var active5hSamples: [String: [(tsMs: Double, pct5h: Double)]] = [:]
    private var failedCooldowns: [String: Date] = [:]
    private let failedCooldownSeconds: TimeInterval = 120
    private var drainedCooldowns: [String: Date] = [:]
    private let drainedCooldownSeconds: TimeInterval = 300

    init() {
        let defaults = UserDefaults.standard
        if let rawFamily = defaults.string(forKey: Keys.watchFamily),
           let parsed = WatchFamily(rawValue: rawFamily) {
            self.watchFamily = parsed
        } else {
            self.watchFamily = .both
        }
        if let rawStrategy = defaults.string(forKey: Keys.switchStrategy),
           let parsedStrategy = SwitchStrategy(rawValue: rawStrategy) {
            self.switchStrategy = parsedStrategy
        } else {
            self.switchStrategy = .highestQuota
        }
        self.autoSwitch = defaults.object(forKey: Keys.autoSwitch) as? Bool ?? true
        self.showMenuBarPct = defaults.object(forKey: Keys.showMenuBarPct) as? Bool ?? true
        self.notificationsEnabled = defaults.object(forKey: Keys.notificationsEnabled) as? Bool ?? true
        self.efficientMode = defaults.object(forKey: Keys.efficientMode) as? Bool ?? false

        let storedThreshold = defaults.object(forKey: Keys.thresholdPct) as? Double ?? 5.0
        self.thresholdPct = min(max(storedThreshold, 1.0), 30.0)
        let storedActive = defaults.object(forKey: Keys.activePollSecs) as? Double ?? 5.0
        self.activePollSecs = min(max(storedActive, 3.0), 30.0)
        let storedPool = defaults.object(forKey: Keys.poolPollSecs) as? Double ?? 60.0
        self.poolPollSecs = min(max(storedPool, 30.0), 300.0)

        let storedExcluded = defaults.stringArray(forKey: Keys.excludedEmails) ?? []
        self.excludedEmails = Set(storedExcluded.map { $0.lowercased() })

        let storedNotes = defaults.dictionary(forKey: Keys.accountNotes) as? [String: String] ?? [:]
        self.accountNotes = storedNotes

        if let histData = defaults.data(forKey: Keys.switchHistory),
           let decoded = try? JSONDecoder().decode([SwitchHistoryEntry].self, from: histData) {
            self.switchHistory = decoded
        }
    }

    var activeAccount: AccountSummary? {
        accounts.first(where: { $0.isActive })
    }

    var selectedAccount: AccountSummary? {
        if let selectedAccountID,
           let match = accounts.first(where: { $0.id == selectedAccountID }) {
            return match
        }
        return activeAccount ?? accounts.first
    }

    var filteredAccounts: [AccountSummary] {
        let query = searchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let filtered = accounts.filter { acc in
            let matchesQuery = query.isEmpty || acc.email.lowercased().contains(query)
            let matchesStatus: Bool = switch statusFilter {
            case .all: true
            case .ready: acc.status.isReady
            case .blocked: acc.status.isBlocked
            }
            return matchesQuery && matchesStatus
        }

        return filtered.sorted { lhs, rhs in
            if lhs.isActive != rhs.isActive {
                return lhs.isActive
            }
            return lhs.email.localizedCaseInsensitiveCompare(rhs.email) == .orderedAscending
        }
    }

    var topReadyCandidates: [AccountSummary] {
        let eligible = accounts.filter { acc in
            !acc.isActive
                && !isExcluded(acc.email)
                && !isReservedForProxy(acc.email)
                && acc.status.isReady
                && acc.hasQuotaData(for: watchFamily)
                && acc.minQuota(for: watchFamily) > thresholdPct
        }

        switch switchStrategy {
        case .highestQuota:
            return eligible.sorted { $0.score(for: watchFamily) > $1.score(for: watchFamily) }
        case .soonestReset:
            let now = Date()
            return eligible.sorted { lhs, rhs in
                let d1 = lhs.soonestWeeklyResetDate(for: watchFamily, now: now)
                let d2 = rhs.soonestWeeklyResetDate(for: watchFamily, now: now)
                switch (d1, d2) {
                case let (a?, b?):
                    if a != b { return a < b }
                    return lhs.score(for: watchFamily) > rhs.score(for: watchFamily)
                case (_?, nil):
                    return true
                case (nil, _?):
                    return false
                case (nil, nil):
                    return lhs.score(for: watchFamily) > rhs.score(for: watchFamily)
                }
            }
        }
    }

    func selectAccount(id: String) {
        selectedAccountID = id
        overviewMode = .none
    }

    func commitPollingIntervals() {
        restartDebounceTask?.cancel()
        restartDebounceTask = nil
        restartPollingLoops()
    }

    private func scheduleRestartPollingLoops() {
        restartDebounceTask?.cancel()
        restartDebounceTask = Task { [weak self] in
            try? await Task.sleep(nanoseconds: 300_000_000)
            if Task.isCancelled { return }
            self?.restartPollingLoops()
        }
    }

    func dismissNotice() {
        notice = nil
    }

    func reportNotice(_ message: String, isError: Bool) {
        setNotice(message, isError: isError)
    }

    nonisolated func shutdownEngineSync() {
        client.shutdownSync()
    }

    func shutdownEngine() {
        activePollTask?.cancel()
        poolPollTask?.cancel()
        inFlightPollTask?.cancel()
        client.shutdownSync()
    }

    func reclaimMemory() {
        URLCache.shared.removeAllCachedResponses()
        malloc_zone_pressure_relief(nil, 0)
    }

    func stopHeadlessDaemonIfRunning() {
        Task.detached(priority: .utility) {
            let proc = Process()
            proc.executableURL = URL(fileURLWithPath: "/usr/bin/pkill")
            proc.arguments = ["-TERM", "-f", "gravity-switch daemon"]
            proc.standardInput = FileHandle.nullDevice
            proc.standardOutput = FileHandle.nullDevice
            proc.standardError = FileHandle.nullDevice
            try? proc.run()
            proc.waitUntilExit()
        }
    }

    func launchHeadlessDaemonAndQuit() {
        guard !isSwitching else {
            setNotice("Switch in progress, try again in a moment", isError: true)
            return
        }
        guard let binaryURL = EngineClient.findBinaryURL() else {
            setNotice("gravity-switch binary not found", isError: true)
            return
        }

        let proc = Process()
        proc.executableURL = binaryURL
        var args = [
            "daemon",
            "--active-secs", "\(Int(activePollSecs))",
            "--pool-secs", "\(Int(poolPollSecs))",
            "--threshold", "\(Int(thresholdPct))",
            "--family", watchFamily.rawValue,
            "--strategy", switchStrategy.rawValue
        ]
        var combinedExcluded = excludedEmails
        if let pinned = pinnedProxyEmail {
            combinedExcluded.insert(pinned)
        }
        for email in combinedExcluded.sorted() {
            args.append("--exclude")
            args.append(email)
        }
        proc.arguments = args
        proc.standardInput = FileHandle.nullDevice
        proc.standardOutput = FileHandle.nullDevice
        proc.standardError = FileHandle.nullDevice

        do {
            try proc.run()
        } catch {
            setNotice("Failed to launch headless daemon: \(error.localizedDescription)", isError: true)
            return
        }

        Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: 300_000_000)
            if proc.isRunning {
                self?.shutdownEngineSync()
                NSApp.terminate(nil)
            } else {
                self?.setNotice("Headless daemon exited immediately (code \(proc.terminationStatus))", isError: true)
            }
        }
    }

    func count(for filter: StatusFilter) -> Int {
        switch filter {
        case .all: return accounts.count
        case .ready: return readyCount
        case .blocked: return blockedCount
        }
    }

    func isExcluded(_ email: String) -> Bool {
        excludedEmails.contains(email.lowercased())
    }

    func isReservedForProxy(_ email: String) -> Bool {
        guard let pinnedProxyEmail else { return false }
        return pinnedProxyEmail == email.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
    }

    func applyProxyPin(email: String?, strict: Bool) {
        let normalized = email?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let effective = (normalized?.isEmpty == false) ? normalized : nil
        if pinnedProxyEmail != effective {
            pinnedProxyEmail = effective
        }
        let effectiveStrict = effective != nil ? strict : false
        if pinnedProxyStrict != effectiveStrict {
            pinnedProxyStrict = effectiveStrict
        }
    }

    func requestSetProxyPin(email: String?, strict: Bool = false) {
        onSetProxyPin?(email, strict)
    }

    func toggleExcluded(_ email: String) {
        let key = email.lowercased()
        if excludedEmails.contains(key) {
            excludedEmails.remove(key)
            setNotice("Resumed auto-switch for \(email)", isError: false)
        } else {
            excludedEmails.insert(key)
            setNotice("Paused auto-switch for \(email)", isError: false)
        }
    }

    func note(for email: String) -> String? {
        let val = accountNotes[email.lowercased()]?.trimmingCharacters(in: .whitespacesAndNewlines)
        return (val?.isEmpty == false) ? val : nil
    }

    func setNote(_ text: String, for email: String) {
        let key = email.lowercased()
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty {
            accountNotes.removeValue(forKey: key)
        } else {
            accountNotes[key] = trimmed
        }
    }

    func clearHistory() {
        switchHistory = []
        UserDefaults.standard.removeObject(forKey: Keys.switchHistory)
    }

    func start() {
        guard !hasStarted else { return }
        hasStarted = true
        if notificationsEnabled {
            requestNotificationPermissionIfBundled()
        }

        Task {
            await loadCachedStartup()
            await pollFullPool(persistToDB: false, isManual: false)
            restartPollingLoops()
        }
    }

    func refreshAll() {
        guard !isManualRefreshing else { return }
        Task {
            await pollFullPool(persistToDB: true, isManual: true)
        }
    }

    func switchTo(email: String, force: Bool = false) {
        guard !isSwitching else { return }
        if !force && isReservedForProxy(email) {
            confirmingPinnedSwitchEmail = email
            return
        }
        Task {
            await performSwitch(email: email, reason: "Manual")
        }
    }

    func confirmPinnedSwitch() {
        guard let email = confirmingPinnedSwitchEmail else { return }
        confirmingPinnedSwitchEmail = nil
        switchTo(email: email, force: true)
    }

    func switchSelected() {
        guard let selected = selectedAccount, !selected.isActive else { return }
        switchTo(email: selected.email)
    }

    func switchNextBest() {
        guard !isSwitching else { return }
        Task {
            await performNextBestSwitch()
        }
    }

    func copyEmail(_ email: String) {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(email, forType: .string)
        setNotice("Copied \(email)", isError: false)
    }

    func verifyAccount(email: String, open: Bool) {
        guard !isVerifying else { return }
        isVerifying = true

        Task { [weak self] in
            guard let self else { return }
            defer { isVerifying = false }
            do {
                let res = try await client.verifyUrl(email: email, open: open)
                if let wrapped = res.wrappedUrl, !wrapped.isEmpty {
                    if !open {
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(wrapped, forType: .string)
                        setNotice("Copied verification link for \(email)", isError: false)
                    } else {
                        setNotice("Opened verification link for \(email)", isError: false)
                    }
                } else {
                    setNotice("\(email) does not currently require verification", isError: false)
                }
            } catch {
                setNotice("Verify failed: \(error.localizedDescription)", isError: true)
            }
        }
    }

    func removeAccount(email: String) {
        let removedWasActive = accounts.first(where: { $0.email.caseInsensitiveCompare(email) == .orderedSame })?.isActive == true
        Task { [weak self] in
            guard let self else { return }
            do {
                let res = try await client.removeAccount(email: email)
                if res.removed {
                    accounts.removeAll { $0.email.caseInsensitiveCompare(email) == .orderedSame }
                    excludedEmails.remove(email.lowercased())
                    accountNotes.removeValue(forKey: email.lowercased())
                    active5hSamples.removeValue(forKey: email.lowercased())
                    failedCooldowns.removeValue(forKey: email)
                    drainedCooldowns.removeValue(forKey: email.lowercased())
                    if isReservedForProxy(email) {
                        applyProxyPin(email: nil, strict: false)
                    }
                    poolStats = PoolStats.compute(from: accounts)
                    readyCount = poolStats.readyCount
                    blockedCount = poolStats.blockedCount
                    if let selID = selectedAccountID, !accounts.contains(where: { $0.id == selID }) {
                        selectedAccountID = activeAccount?.id ?? accounts.first?.id
                    }
                    let suffix = removedWasActive ? " (Antigravity is still signed into this deleted account)" : ""
                    setNotice("Removed \(res.email)\(suffix)", isError: false)
                }
            } catch {
                setNotice("Remove failed: \(error.localizedDescription)", isError: true)
            }
        }
    }

    func startAddAccount() {
        guard !isAddingAccount else { return }
        isAddingAccount = true
        addAccountError = nil

        addAccountTask = Task { [weak self] in
            guard let self else { return }
            do {
                let res = try await client.addAccount(timeoutSecs: 180)
                if Task.isCancelled { return }
                if let idx = accounts.firstIndex(where: { $0.id == res.account.id || $0.email.caseInsensitiveCompare(res.account.email) == .orderedSame }) {
                    accounts[idx] = res.account
                } else {
                    accounts.append(res.account)
                }
                poolStats = PoolStats.compute(from: accounts)
                readyCount = poolStats.readyCount
                blockedCount = poolStats.blockedCount
                overviewMode = .none
                selectedAccountID = res.account.id
                let msg = res.updatedExisting
                    ? "Updated \(res.account.email)"
                    : "Added \(res.account.email) (\(res.account.tier.displayLabel))"
                setNotice(msg, isError: false)
                isAddingAccount = false
            } catch {
                if Task.isCancelled || !isAddingAccount { return }
                addAccountError = error.localizedDescription
                setNotice(error.localizedDescription, isError: true)
                isAddingAccount = false
            }
        }
    }

    func cancelAddAccount() {
        addAccountTask?.cancel()
        addAccountTask = nil
        isAddingAccount = false
        Task {
            await client.cancelAddAccount()
        }
    }

    func syncActiveAccount() {
        Task {
            do {
                let res = try await client.syncActive()
                if res.matched {
                    if accounts.contains(where: { $0.email.caseInsensitiveCompare(res.activeEmail) == .orderedSame }) {
                        markActiveLocally(email: res.activeEmail)
                        setNotice("Synced active account to \(res.activeEmail)", isError: false)
                    } else {
                        setNotice("Active email \(res.activeEmail) not found in DB", isError: true)
                    }
                } else {
                    setNotice("Active email \(res.activeEmail) not found in DB", isError: true)
                }
            } catch {
                setNotice(error.localizedDescription, isError: true)
            }
        }
    }

    private func loadCachedStartup() async {
        do {
            let payload = try await client.fetchStatus(cached: true, activeOnly: false)
            applyStatusPayload(payload, notifyTransitions: false)
        } catch {
            setNotice(error.localizedDescription, isError: true)
        }
    }

    private func restartPollingLoops() {
        activePollTask?.cancel()
        poolPollTask?.cancel()

        let activeInterval = UInt64(max(3.0, activePollSecs) * 1_000_000_000)
        let poolInterval = UInt64(max(30.0, poolPollSecs) * 1_000_000_000)

        activePollTask = Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: activeInterval)
                if Task.isCancelled { break }
                await self?.pollActiveOnly()
            }
        }

        poolPollTask = Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: poolInterval)
                if Task.isCancelled { break }
                await self?.pollFullPool(persistToDB: true, isManual: false)
            }
        }
    }

    private func pollActiveOnly(waitForInFlight: Bool = false) async {
        if waitForInFlight, let existing = inFlightPollTask {
            await existing.value
        }
        guard inFlightPollTask == nil && !isSwitching else { return }
        let epoch = switchEpoch
        let task = Task { [weak self] in
            guard let self else { return }
            self.isBackgroundPolling = true
            defer {
                self.isBackgroundPolling = false
                self.inFlightPollTask = nil
            }
            do {
                let payload = try await self.client.fetchStatus(cached: false, activeOnly: true)
                self.applyStatusPayload(payload, notifyTransitions: true, expectedSwitchEpoch: epoch)
                if self.notice?.isError == true {
                    self.notice = nil
                }
                self.refreshBurnRateAsync(force: false)
                await self.evaluateAutoSwitch()
            } catch {
                self.setNotice(error.localizedDescription, isError: true)
            }
        }
        inFlightPollTask = task
        await task.value
    }

    private func pollFullPool(persistToDB: Bool, isManual: Bool) async {
        if let existing = inFlightPollTask {
            await existing.value
        }
        guard inFlightPollTask == nil && !isSwitching else { return }
        let epoch = switchEpoch

        let task = Task { [weak self] in
            guard let self else { return }
            if isManual {
                self.isManualRefreshing = true
            } else {
                self.isBackgroundPolling = true
            }
            defer {
                if isManual {
                    self.isManualRefreshing = false
                } else {
                    self.isBackgroundPolling = false
                }
                self.inFlightPollTask = nil
            }

            do {
                let payload = persistToDB
                    ? try await self.client.refreshPool()
                    : try await self.client.fetchStatus(cached: false, activeOnly: false)
                self.applyStatusPayload(payload, notifyTransitions: true, expectedSwitchEpoch: epoch)
                self.refreshBurnRateAsync(force: true)
                if isManual {
                    self.setNotice("Refreshed \(payload.accounts.count) accounts in \(payload.elapsedMs)ms", isError: false)
                } else if self.notice?.isError == true {
                    self.notice = nil
                }
                await self.evaluateAutoSwitch()
            } catch {
                self.setNotice(error.localizedDescription, isError: true)
            }
        }
        inFlightPollTask = task
        await task.value
    }

    private func applyStatusPayload(
        _ payload: StatusPayload,
        notifyTransitions: Bool,
        expectedSwitchEpoch: Int? = nil
    ) {
        if notifyTransitions && !accounts.isEmpty {
            let oldByEmail = Dictionary(uniqueKeysWithValues: accounts.map { ($0.email.lowercased(), $0.status) })
            for acc in payload.accounts {
                if acc.status == .validationRequired,
                   let prev = oldByEmail[acc.email.lowercased()],
                   prev != .validationRequired {
                    sendNotificationIfAllowed(
                        title: "Account needs verification",
                        body: "\(acc.email) now requires Google validation."
                    )
                }
            }
        }

        var nextAccounts = payload.accounts
        if let expectedSwitchEpoch, expectedSwitchEpoch != switchEpoch {
            let localActiveEmail = activeAccount?.email
            if let localActiveEmail,
               nextAccounts.contains(where: { $0.email.caseInsensitiveCompare(localActiveEmail) == .orderedSame }) {
                for idx in nextAccounts.indices {
                    nextAccounts[idx].isActive = nextAccounts[idx].email.caseInsensitiveCompare(localActiveEmail) == .orderedSame
                }
            }
        }

        if accounts != nextAccounts {
            accounts = nextAccounts
            poolStats = PoolStats.compute(from: nextAccounts)
        }
        applyProxyPin(email: payload.pinnedAccount, strict: payload.strictPin)
        if let active = nextAccounts.first(where: { $0.isActive }), let g5 = active.gemini5h {
            let key = active.email.lowercased()
            var list = active5hSamples[key] ?? []
            let nowMs = Date().timeIntervalSince1970 * 1000.0
            if list.last.map({ nowMs - $0.tsMs >= 4000 }) ?? true {
                list.append((tsMs: nowMs, pct5h: g5))
                if list.count > 40 {
                    list = Array(list.suffix(40))
                }
                active5hSamples[key] = list
            }
        }
        if readyCount != payload.readyCount {
            readyCount = payload.readyCount
        }
        if blockedCount != payload.blockedCount {
            blockedCount = payload.blockedCount
        }
        if lastPollMs != payload.elapsedMs {
            lastPollMs = payload.elapsedMs
        }
        if selectedAccountID == nil {
            selectedAccountID = nextAccounts.first(where: { $0.isActive })?.id ?? nextAccounts.first?.id
        }
    }

    private func refreshBurnRateAsync(force: Bool) {
        let now = Date()
        if !force, let last = lastBurnRateRefresh, now.timeIntervalSince(last) < 15 {
            return
        }
        lastBurnRateRefresh = now

        let activeEmail = activeAccount?.email
        let active5hPct = activeAccount?.gemini5h
        let poolUnits = poolStats.gemini5h.remainingUnits
        let samples = activeEmail.flatMap { active5hSamples[$0.lowercased()] } ?? []

        Task.detached(priority: .utility) { [weak self] in
            let summary = PoolStats.computeBurnRateFromDisk(
                activeEmail: activeEmail,
                active5hPct: active5hPct,
                poolRemaining5hUnits: poolUnits,
                inMemorySamples: samples
            )
            await self?.applyBurnRate(summary)
        }
    }

    private func applyBurnRate(_ summary: BurnRateSummary?) {
        if burnRate != summary {
            burnRate = summary
        }
    }

    private func evaluateAutoSwitch() async {
        guard autoSwitch, !isSwitching, let active = activeAccount else { return }
        guard active.status.isBlocked || active.hasQuotaData(for: watchFamily) else { return }
        let minPct = active.minQuota(for: watchFamily)
        let needsSwitch = active.status.isBlocked || minPct <= thresholdPct
        guard needsSwitch else { return }

        let now = Date()
        failedCooldowns = failedCooldowns.filter { now.timeIntervalSince($0.value) < failedCooldownSeconds }
        drainedCooldowns = drainedCooldowns.filter { now.timeIntervalSince($0.value) < drainedCooldownSeconds }

        let activeKey = active.email.lowercased()
        var excludedSet = excludedEmails
            .union(failedCooldowns.keys.map { $0.lowercased() })
            .union(drainedCooldowns.keys.map { $0.lowercased() })
            .union([activeKey])
        if let pinned = pinnedProxyEmail {
            excludedSet.insert(pinned)
        }
        let activeExcluded = Array(excludedSet)

        let hasCandidate = accounts.contains { acc in
            let key = acc.email.lowercased()
            return !acc.isActive
                && !activeExcluded.contains(key)
                && acc.status.isReady
                && acc.hasQuotaData(for: watchFamily)
                && acc.minQuota(for: watchFamily) > thresholdPct
        }

        guard hasCandidate else {
            if lastStalePoolCheck.map({ now.timeIntervalSince($0) >= 60 }) ?? true {
                lastStalePoolCheck = now
                Task { [weak self] in
                    await self?.pollFullPool(persistToDB: true, isManual: false)
                }
            }
            setNotice("Auto-switch needed for \(active.email), no ready candidate above \(Int(thresholdPct))%", isError: true)
            return
        }

        let reason = active.status.isBlocked ? active.status.displayLabel : "Low quota (\(Int(minPct.rounded()))%)"
        await performVerifiedAutoSwitch(
            fromEmail: active.email,
            reason: "Auto · \(reason)",
            excludedEmails: activeExcluded
        )
    }

    private func performVerifiedAutoSwitch(fromEmail: String, reason: String, excludedEmails: [String]) async {
        isSwitching = true
        switchEpoch += 1
        defer { isSwitching = false }

        do {
            let res = try await client.switchNext(
                family: watchFamily,
                strategy: switchStrategy,
                excludedEmails: excludedEmails,
                autoResume: true
            )
            switchEpoch += 1
            failedCooldowns.removeValue(forKey: res.switchedTo)
            drainedCooldowns.removeValue(forKey: res.switchedTo.lowercased())
            drainedCooldowns[fromEmail.lowercased()] = Date()
            markActiveLocally(email: res.switchedTo)
            recordSwitch(
                from: res.switchedFrom ?? fromEmail,
                to: res.switchedTo,
                reason: reason,
                elapsedMs: res.elapsedMs,
                resumed: res.resumedConversation != nil
            )
            setNotice("Auto-switched to \(res.switchedTo) in \(res.elapsedMs)ms", isError: false)
            sendNotificationIfAllowed(
                title: "Switched account",
                body: "Rotated to \(res.switchedTo) (\(reason))."
            )
            Task { await pollActiveOnly(waitForInFlight: true) }
        } catch {
            setNotice("Auto-switch failed: \(error.localizedDescription)", isError: true)
        }
    }

    private func performSwitch(email: String, reason: String, isAuto: Bool = false) async {
        isSwitching = true
        switchEpoch += 1
        defer { isSwitching = false }

        do {
            let res = try await client.switchAccount(email: email, autoResume: true)
            switchEpoch += 1
            failedCooldowns.removeValue(forKey: email)
            markActiveLocally(email: res.switchedTo)
            recordSwitch(
                from: res.switchedFrom,
                to: res.switchedTo,
                reason: reason,
                elapsedMs: res.elapsedMs,
                resumed: res.resumedConversation != nil
            )
            let prefix = isAuto ? "Auto-switched to" : "Switched to"
            setNotice("\(prefix) \(res.switchedTo) in \(res.elapsedMs)ms", isError: false)
            if isAuto {
                sendNotificationIfAllowed(
                    title: "Switched account",
                    body: "Rotated to \(res.switchedTo) (\(reason))."
                )
            }
            Task { await pollActiveOnly(waitForInFlight: true) }
        } catch {
            failedCooldowns[email] = Date()
            setNotice("Switch to \(email) failed: \(error.localizedDescription)", isError: true)
        }
    }

    private func performNextBestSwitch() async {
        isSwitching = true
        switchEpoch += 1
        defer { isSwitching = false }

        do {
            var nextExcluded = excludedEmails
            if let pinned = pinnedProxyEmail {
                nextExcluded.insert(pinned)
            }
            let res = try await client.switchNext(
                family: watchFamily,
                strategy: switchStrategy,
                excludedEmails: Array(nextExcluded),
                autoResume: true
            )
            switchEpoch += 1
            markActiveLocally(email: res.switchedTo)
            recordSwitch(
                from: res.switchedFrom,
                to: res.switchedTo,
                reason: "Next best",
                elapsedMs: res.elapsedMs,
                resumed: res.resumedConversation != nil
            )
            setNotice("Switched to \(res.switchedTo) in \(res.elapsedMs)ms", isError: false)
            Task { await pollActiveOnly(waitForInFlight: true) }
        } catch {
            setNotice("Next-best switch failed: \(error.localizedDescription)", isError: true)
        }
    }

    private func recordSwitch(from: String?, to: String, reason: String, elapsedMs: UInt64, resumed: Bool) {
        let entry = SwitchHistoryEntry(
            id: UUID(),
            timestamp: Date(),
            fromEmail: from,
            toEmail: to,
            reason: reason,
            elapsedMs: elapsedMs,
            resumed: resumed
        )
        switchHistory.insert(entry, at: 0)
        if switchHistory.count > 30 {
            switchHistory = Array(switchHistory.prefix(30))
        }
        if let encoded = try? JSONEncoder().encode(switchHistory) {
            UserDefaults.standard.set(encoded, forKey: Keys.switchHistory)
        }
    }

    private func markActiveLocally(email: String) {
        var updated = accounts
        var changed = false
        for idx in updated.indices {
            let active = updated[idx].email.caseInsensitiveCompare(email) == .orderedSame
            if updated[idx].isActive != active {
                updated[idx].isActive = active
                changed = true
            }
        }
        if changed {
            accounts = updated
            poolStats = PoolStats.compute(from: updated)
        }
    }

    private func setNotice(_ message: String, isError: Bool) {
        notice = AppNotice(message: message, isError: isError, timestamp: Date())
    }

    private func requestNotificationPermissionIfBundled() {
        guard Bundle.main.bundleIdentifier != nil else { return }
        UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound]) { _, _ in }
    }

    private func sendNotificationIfAllowed(title: String, body: String) {
        guard notificationsEnabled, Bundle.main.bundleIdentifier != nil else { return }
        let content = UNMutableNotificationContent()
        content.title = title
        content.body = body
        content.sound = .default
        let request = UNNotificationRequest(
            identifier: UUID().uuidString,
            content: content,
            trigger: nil
        )
        UNUserNotificationCenter.current().add(request) { _ in }
    }
}
