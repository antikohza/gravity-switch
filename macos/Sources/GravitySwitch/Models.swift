import Foundation

enum AccountTier: String, Codable, Sendable {
    case pro
    case ultra
    case free
    case unknown

    var displayLabel: String {
        switch self {
        case .pro: return "Pro"
        case .ultra: return "Ultra"
        case .free: return "Free"
        case .unknown: return "Unknown"
        }
    }

    var isPaid: Bool {
        self == .pro || self == .ultra
    }

    init(from decoder: Decoder) throws {
        let raw = try decoder.singleValueContainer().decode(String.self).lowercased()
        self = AccountTier(rawValue: raw) ?? .unknown
    }
}

enum AccountStatus: String, Codable, Sendable {
    case ready = "READY"
    case validationRequired = "VALIDATION_REQUIRED"
    case rateLimited = "RATE_LIMITED"
    case expired = "EXPIRED"
    case forbidden = "FORBIDDEN"
    case unknown = "UNKNOWN"

    var isReady: Bool {
        self == .ready
    }

    var isBlocked: Bool {
        switch self {
        case .validationRequired, .rateLimited, .expired, .forbidden:
            return true
        case .ready, .unknown:
            return false
        }
    }

    var displayLabel: String {
        switch self {
        case .ready: return "Ready"
        case .validationRequired: return "Validation required"
        case .rateLimited: return "Rate limited"
        case .expired: return "Expired"
        case .forbidden: return "Forbidden"
        case .unknown: return "Unknown"
        }
    }

    init(from decoder: Decoder) throws {
        let raw = try decoder.singleValueContainer().decode(String.self).uppercased()
        self = AccountStatus(rawValue: raw) ?? .unknown
    }
}

enum WatchFamily: String, CaseIterable, Identifiable, Codable, Sendable {
    case both
    case gemini
    case claude

    var id: String { rawValue }

    var displayLabel: String {
        switch self {
        case .both: return "Both"
        case .gemini: return "Gemini"
        case .claude: return "Claude"
        }
    }
}

enum SwitchStrategy: String, CaseIterable, Identifiable, Codable, Sendable {
    case highestQuota = "highest-quota"
    case soonestReset = "soonest-reset"

    var id: String { rawValue }

    var displayLabel: String {
        switch self {
        case .highestQuota: return "Highest Quota"
        case .soonestReset: return "Soonest Reset"
        }
    }
}

struct AccountSummary: Codable, Identifiable, Hashable, Sendable {
    let id: String
    let email: String
    let tier: AccountTier
    let status: AccountStatus
    let statusReason: String?
    var isActive: Bool
    let gemini5h: Double?
    let geminiWeekly: Double?
    let claude5h: Double?
    let claudeWeekly: Double?
    let gemini5hReset: String?
    let geminiWeeklyReset: String?
    let claude5hReset: String?
    let claudeWeeklyReset: String?
    let projectId: String?
    let checkedAtMs: Int64?

    enum CodingKeys: String, CodingKey {
        case id
        case email
        case tier
        case status
        case statusReason = "status_reason"
        case isActive = "is_active"
        case gemini5h = "gemini_5h"
        case geminiWeekly = "gemini_weekly"
        case claude5h = "claude_5h"
        case claudeWeekly = "claude_weekly"
        case gemini5hReset = "gemini_5h_reset"
        case geminiWeeklyReset = "gemini_weekly_reset"
        case claude5hReset = "claude_5h_reset"
        case claudeWeeklyReset = "claude_weekly_reset"
        case projectId = "project_id"
        case checkedAtMs = "checked_at_ms"
    }

    func hasQuotaData(for family: WatchFamily) -> Bool {
        switch family {
        case .gemini:
            return gemini5h != nil || geminiWeekly != nil
        case .claude:
            return claude5h != nil || claudeWeekly != nil
        case .both:
            return gemini5h != nil || geminiWeekly != nil || claude5h != nil || claudeWeekly != nil
        }
    }

    func minQuota(for family: WatchFamily) -> Double {
        let values: [Double]
        switch family {
        case .gemini:
            values = [gemini5h, geminiWeekly].compactMap { $0 }
        case .claude:
            values = [claude5h, claudeWeekly].compactMap { $0 }
        case .both:
            values = [gemini5h, geminiWeekly, claude5h, claudeWeekly].compactMap { $0 }
        }
        return values.min() ?? 0.0
    }

    func score(for family: WatchFamily) -> Double {
        let minPct = minQuota(for: family)
        let tierBonus: Double = switch tier {
        case .ultra: 2000.0
        case .pro: 1000.0
        case .free, .unknown: 0.0
        }
        let values: [Double] = switch family {
        case .gemini: [gemini5h, geminiWeekly].compactMap { $0 }
        case .claude: [claude5h, claudeWeekly].compactMap { $0 }
        case .both: [gemini5h, geminiWeekly, claude5h, claudeWeekly].compactMap { $0 }
        }
        let avgPct = values.isEmpty ? minPct : values.reduce(0.0, +) / Double(values.count)
        return tierBonus + minPct * 2.0 + avgPct
    }

    func soonestWeeklyResetDate(for family: WatchFamily, now: Date = Date()) -> Date? {
        let rawResets: [String?] = switch family {
        case .gemini: [geminiWeeklyReset]
        case .claude: [claudeWeeklyReset]
        case .both: [geminiWeeklyReset, claudeWeeklyReset]
        }
        let dates = rawResets.compactMap { raw -> Date? in
            guard let raw, !raw.isEmpty,
                  let d = Theme.parseISO8601(raw),
                  d > now else {
                return nil
            }
            return d
        }
        return dates.min()
    }
}

struct StatusPayload: Codable, Sendable {
    let elapsedMs: UInt64
    let cached: Bool
    let activeOnly: Bool
    let dbPath: String
    let readyCount: Int
    let blockedCount: Int
    let accounts: [AccountSummary]
    let pinnedAccount: String?
    let strictPin: Bool

    enum CodingKeys: String, CodingKey {
        case elapsedMs = "elapsed_ms"
        case cached
        case activeOnly = "active_only"
        case dbPath = "db_path"
        case readyCount = "ready_count"
        case blockedCount = "blocked_count"
        case accounts
        case pinnedAccount = "pinned_account"
        case strictPin = "strict_pin"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        elapsedMs = try c.decode(UInt64.self, forKey: .elapsedMs)
        cached = try c.decode(Bool.self, forKey: .cached)
        activeOnly = try c.decode(Bool.self, forKey: .activeOnly)
        dbPath = try c.decode(String.self, forKey: .dbPath)
        readyCount = try c.decode(Int.self, forKey: .readyCount)
        blockedCount = try c.decode(Int.self, forKey: .blockedCount)
        accounts = try c.decode([AccountSummary].self, forKey: .accounts)
        pinnedAccount = try c.decodeIfPresent(String.self, forKey: .pinnedAccount)
        strictPin = try c.decodeIfPresent(Bool.self, forKey: .strictPin) ?? false
    }
}

struct SwitchPayload: Codable, Sendable {
    let switchedFrom: String?
    let switchedTo: String
    let family: String?
    let keychainUpdated: Bool
    let filesSynced: Bool
    let appStorageUpdated: Bool
    let restarted: Bool
    let resumedConversation: String?
    let elapsedMs: UInt64

    enum CodingKeys: String, CodingKey {
        case switchedFrom = "switched_from"
        case switchedTo = "switched_to"
        case family
        case keychainUpdated = "keychain_updated"
        case filesSynced = "files_synced"
        case appStorageUpdated = "app_storage_updated"
        case restarted
        case resumedConversation = "resumed_conversation"
        case elapsedMs = "elapsed_ms"
    }
}

struct SyncActivePayload: Codable, Sendable {
    let activeEmail: String
    let matched: Bool

    enum CodingKeys: String, CodingKey {
        case activeEmail = "active_email"
        case matched
    }
}

struct EngineErrorPayload: Codable, Sendable {
    let error: String
}

struct AddAccountPayload: Codable, Sendable {
    let added: Bool
    let updatedExisting: Bool
    let account: AccountSummary
    let elapsedMs: UInt64

    enum CodingKeys: String, CodingKey {
        case added
        case updatedExisting = "updated_existing"
        case account
        case elapsedMs = "elapsed_ms"
    }
}

struct RemoveAccountPayload: Codable, Sendable {
    let removed: Bool
    let email: String
}

struct VerifyUrlPayload: Codable, Sendable {
    let email: String
    let validationUrl: String?
    let wrappedUrl: String?
    let opened: Bool

    enum CodingKeys: String, CodingKey {
        case email
        case validationUrl = "validation_url"
        case wrappedUrl = "wrapped_url"
        case opened
    }
}

struct SwitchHistoryEntry: Codable, Identifiable, Equatable, Sendable {
    let id: UUID
    let timestamp: Date
    let fromEmail: String?
    let toEmail: String
    let reason: String
    let elapsedMs: UInt64
    let resumed: Bool
}
