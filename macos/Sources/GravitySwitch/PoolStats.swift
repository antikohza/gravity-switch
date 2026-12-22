import Foundation

struct PoolBucketStats: Equatable, Sendable {
    let title: String
    let remainingUnits: Double
    let capacityUnits: Int
    let pct: Double
    let fullCount: Int
    let partialCount: Int
    let lowCount: Int
    let soonestReset: String?
    let dollarsLeft: Double?
    let dollarsCap: Double?
    let hasEstimatedNonPro: Bool

    static func empty(title: String) -> PoolBucketStats {
        PoolBucketStats(
            title: title,
            remainingUnits: 0,
            capacityUnits: 0,
            pct: 0,
            fullCount: 0,
            partialCount: 0,
            lowCount: 0,
            soonestReset: nil,
            dollarsLeft: nil,
            dollarsCap: nil,
            hasEstimatedNonPro: false
        )
    }
}

struct DrainedAccountEntry: Identifiable, Equatable, Sendable {
    let id: String
    let email: String
    let lowestPct: Double
    let lowestReset: String?
}

struct BurnRateSummary: Equatable, Sendable {
    let caption: String
}

struct PoolStats: Equatable, Sendable {
    let totalAccounts: Int
    let readyCount: Int
    let blockedCount: Int
    let proCount: Int
    let ultraCount: Int
    let freeCount: Int
    let gemini5h: PoolBucketStats
    let geminiWeekly: PoolBucketStats
    let claude5h: PoolBucketStats
    let claudeWeekly: PoolBucketStats
    let bestGeminiAccount: AccountSummary?
    let bestClaudeAccount: AccountSummary?
    let drainedAccounts: [DrainedAccountEntry]
    let minPoolPct: Double
    let latestCheckedAtMs: Int64?

    static let empty = PoolStats(
        totalAccounts: 0,
        readyCount: 0,
        blockedCount: 0,
        proCount: 0,
        ultraCount: 0,
        freeCount: 0,
        gemini5h: .empty(title: "Gemini · 5-hour pool"),
        geminiWeekly: .empty(title: "Gemini · Weekly pool"),
        claude5h: .empty(title: "Claude · 5-hour pool"),
        claudeWeekly: .empty(title: "Claude · Weekly pool"),
        bestGeminiAccount: nil,
        bestClaudeAccount: nil,
        drainedAccounts: [],
        minPoolPct: 0,
        latestCheckedAtMs: nil
    )

    var tierSummaryLine: String {
        var parts = [
            "\(readyCount) ready",
            "\(blockedCount) blocked"
        ]
        var tierParts: [String] = []
        if ultraCount > 0 { tierParts.append("\(ultraCount) Ultra") }
        if proCount > 0 { tierParts.append("\(proCount) Pro") }
        if freeCount > 0 { tierParts.append("\(freeCount) Free") }
        if !tierParts.isEmpty {
            parts.append(tierParts.joined(separator: " · "))
        }
        return parts.joined(separator: " · ")
    }

    static func compute(from accounts: [AccountSummary], now: Date = Date()) -> PoolStats {
        let readyAccounts = accounts.filter { $0.status.isReady }
        let blockedCount = accounts.filter { $0.status.isBlocked }.count

        let proCount = accounts.filter { $0.tier == .pro }.count
        let ultraCount = accounts.filter { $0.tier == .ultra }.count
        let freeCount = accounts.filter { $0.tier == .free }.count

        let g5 = computeBucket(
            title: "Gemini · 5-hour pool",
            accounts: readyAccounts,
            now: now,
            proDollarBudget: 15.0,
            pctOf: { $0.gemini5h },
            resetOf: { $0.gemini5hReset }
        )
        let gw = computeBucket(
            title: "Gemini · Weekly pool",
            accounts: readyAccounts,
            now: now,
            proDollarBudget: 60.0,
            pctOf: { $0.geminiWeekly },
            resetOf: { $0.geminiWeeklyReset }
        )
        let c5 = computeBucket(
            title: "Claude · 5-hour pool",
            accounts: readyAccounts,
            now: now,
            proDollarBudget: nil,
            pctOf: { $0.claude5h },
            resetOf: { $0.claude5hReset }
        )
        let cw = computeBucket(
            title: "Claude · Weekly pool",
            accounts: readyAccounts,
            now: now,
            proDollarBudget: nil,
            pctOf: { $0.claudeWeekly },
            resetOf: { $0.claudeWeeklyReset }
        )

        let activePcts = [g5, gw, c5, cw].filter { $0.capacityUnits > 0 }.map { $0.pct }
        let minPoolPct = activePcts.min() ?? 0.0

        let bestGemini = readyAccounts.max { lhs, rhs in
            lhs.score(for: .gemini) < rhs.score(for: .gemini)
        }
        let bestClaude = readyAccounts.max { lhs, rhs in
            lhs.score(for: .claude) < rhs.score(for: .claude)
        }

        let drained: [DrainedAccountEntry] = accounts.compactMap { acc in
            let pairs: [(Double?, String?)] = [
                (acc.gemini5h, acc.gemini5hReset),
                (acc.geminiWeekly, acc.geminiWeeklyReset),
                (acc.claude5h, acc.claude5hReset),
                (acc.claudeWeekly, acc.claudeWeeklyReset),
            ]
            let valid = pairs.compactMap { pct, reset -> (Double, String?)? in
                guard let pct else { return nil }
                return (pct, reset)
            }
            guard let lowest = valid.min(by: { $0.0 < $1.0 }), lowest.0 < 80.0 else {
                return nil
            }
            return DrainedAccountEntry(
                id: acc.id,
                email: acc.email,
                lowestPct: lowest.0,
                lowestReset: lowest.1
            )
        }
        .sorted { $0.lowestPct < $1.lowestPct }

        let latestCheckedAtMs = accounts.compactMap(\.checkedAtMs).max()

        return PoolStats(
            totalAccounts: accounts.count,
            readyCount: readyAccounts.count,
            blockedCount: blockedCount,
            proCount: proCount,
            ultraCount: ultraCount,
            freeCount: freeCount,
            gemini5h: g5,
            geminiWeekly: gw,
            claude5h: c5,
            claudeWeekly: cw,
            bestGeminiAccount: bestGemini,
            bestClaudeAccount: bestClaude,
            drainedAccounts: drained,
            minPoolPct: minPoolPct,
            latestCheckedAtMs: latestCheckedAtMs
        )
    }

    private static func computeBucket(
        title: String,
        accounts: [AccountSummary],
        now: Date,
        proDollarBudget: Double?,
        pctOf: (AccountSummary) -> Double?,
        resetOf: (AccountSummary) -> String?
    ) -> PoolBucketStats {
        var remainingUnits = 0.0
        var capacityUnits = 0
        var fullCount = 0
        var partialCount = 0
        var lowCount = 0
        var drainedResets: [(Date, String)] = []
        var anyResets: [(Date, String)] = []
        var proLeft = 0.0
        var proCap = 0.0
        var proCountInBucket = 0
        var hasNonPro = false

        for acc in accounts {
            guard let rawPct = pctOf(acc) else { continue }
            let pct = min(max(rawPct, 0.0), 100.0)
            capacityUnits += 1
            remainingUnits += pct / 100.0

            if let budget = proDollarBudget {
                if acc.tier == .pro {
                    proCountInBucket += 1
                    proCap += budget
                    proLeft += budget * (pct / 100.0)
                } else {
                    hasNonPro = true
                }
            }

            if pct >= 95.0 {
                fullCount += 1
            } else if pct >= 25.0 {
                partialCount += 1
            } else {
                lowCount += 1
            }

            if let resetStr = resetOf(acc), let resetDate = Theme.parseISO8601(resetStr), resetDate > now {
                anyResets.append((resetDate, resetStr))
                if pct < 99.0 {
                    drainedResets.append((resetDate, resetStr))
                }
            }
        }

        let avgPct = capacityUnits > 0 ? (remainingUnits / Double(capacityUnits)) * 100.0 : 0.0
        let soonest = (drainedResets.min(by: { $0.0 < $1.0 }) ?? anyResets.min(by: { $0.0 < $1.0 }))?.1

        let dollarsLeft: Double? = (proDollarBudget != nil && proCountInBucket > 0) ? proLeft : nil
        let dollarsCap: Double? = (proDollarBudget != nil && proCountInBucket > 0) ? proCap : nil

        return PoolBucketStats(
            title: title,
            remainingUnits: remainingUnits,
            capacityUnits: capacityUnits,
            pct: avgPct,
            fullCount: fullCount,
            partialCount: partialCount,
            lowCount: lowCount,
            soonestReset: soonest,
            dollarsLeft: dollarsLeft,
            dollarsCap: dollarsCap,
            hasEstimatedNonPro: hasNonPro
        )
    }

    /// Reads `account_quota_history.json` off the main thread, falling back to in-memory samples.
    nonisolated static func computeBurnRateFromDisk(
        activeEmail: String?,
        active5hPct: Double?,
        poolRemaining5hUnits: Double,
        inMemorySamples: [(tsMs: Double, pct5h: Double)] = []
    ) -> BurnRateSummary? {
        guard let activeEmail else { return nil }
        var parsed = readDiskPoints(activeEmail: activeEmail)
        if parsed.count < 2 {
            parsed = inMemorySamples
        }
        guard parsed.count >= 2 else { return nil }

        let recent = Array(parsed.suffix(24))
        guard let first = recent.first, let last = recent.last else { return nil }
        let dtHours = (last.tsMs - first.tsMs) / 3_600_000.0
        guard dtHours > 0.01 else { return nil }

        let drop5h = first.pct5h - last.pct5h
        guard drop5h > 0.2 else { return nil }

        let ratePctPerHour = drop5h / dtHours
        let currentPct = active5hPct ?? last.pct5h
        var parts: [String] = []

        if currentPct > 0 {
            let activeHoursLeft = currentPct / ratePctPerHour
            if activeHoursLeft > 0 && activeHoursLeft < 240 {
                parts.append("5h runs out in \(formatDurationShortNonisolated(activeHoursLeft * 3600.0))")
            }
        }

        if poolRemaining5hUnits > 0 {
            let poolPctTotal = poolRemaining5hUnits * 100.0
            let poolHoursLeft = poolPctTotal / ratePctPerHour
            if poolHoursLeft > 0 && poolHoursLeft < 720 {
                parts.append("Pool lasts ~\(formatDurationShortNonisolated(poolHoursLeft * 3600.0))")
            }
        }

        guard !parts.isEmpty else { return nil }
        return BurnRateSummary(caption: "Active pace: " + parts.joined(separator: " · "))
    }

    nonisolated private static func readDiskPoints(activeEmail: String) -> [(tsMs: Double, pct5h: Double)] {
        let path = FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent(".gemini/antigravity/sidecar_data/usage-monitor/panel/data/account_quota_history.json")
        guard let data = try? Data(contentsOf: path),
              let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let accountsMap = root["accounts"] as? [String: Any],
              let entry = (accountsMap[activeEmail] as? [String: Any])
                ?? (accountsMap.first(where: { $0.key.caseInsensitiveCompare(activeEmail) == .orderedSame })?.value as? [String: Any]),
              let pools = entry["pools"] as? [String: Any],
              let gemini = pools["Gemini"] as? [String: Any],
              let points = gemini["points"] as? [[Any]] else {
            return []
        }

        return points.compactMap { row in
            guard row.count >= 2,
                  let ts = row[0] as? Double ?? (row[0] as? NSNumber)?.doubleValue,
                  let p5 = row[1] as? Double ?? (row[1] as? NSNumber)?.doubleValue else {
                return nil
            }
            return (ts, p5)
        }
    }

    nonisolated private static func formatDurationShortNonisolated(_ seconds: TimeInterval) -> String {
        let totalSecs = max(0, Int(seconds.rounded()))
        let mins = totalSecs / 60
        if mins >= 24 * 60 {
            let days = mins / (24 * 60)
            let hours = (mins % (24 * 60)) / 60
            return hours > 0 ? "\(days)d \(hours)h" : "\(days)d"
        } else if mins >= 60 {
            let hours = mins / 60
            let remMins = mins % 60
            return remMins > 0 ? "\(hours)h \(remMins)m" : "\(hours)h"
        } else {
            return "\(max(1, mins))m"
        }
    }
}
