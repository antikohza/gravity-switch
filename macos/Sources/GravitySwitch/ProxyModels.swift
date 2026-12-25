import Foundation

struct ProxyLogEntry: Identifiable, Codable, Equatable, Sendable {
    let id: Int
    let tsMs: Int64
    let method: String
    let path: String
    let format: String
    let requestedModel: String
    let resolvedModel: String
    let accountEmail: String?
    let status: Int
    let latencyMs: Int
    let stream: Bool
    let inputTokens: Int
    let outputTokens: Int
    let cachedTokens: Int
    let error: String?

    enum CodingKeys: String, CodingKey {
        case id
        case tsMs = "ts_ms"
        case method
        case path
        case format
        case requestedModel = "requested_model"
        case resolvedModel = "resolved_model"
        case accountEmail = "account_email"
        case status
        case latencyMs = "latency_ms"
        case stream
        case inputTokens = "input_tokens"
        case outputTokens = "output_tokens"
        case cachedTokens = "cached_tokens"
        case error
    }
}

struct ProxyCooldownEntry: Identifiable, Codable, Equatable, Sendable {
    let email: String
    let reason: String
    let remainingSecs: Int
    let failures: Int

    var id: String { email }

    enum CodingKeys: String, CodingKey {
        case email
        case reason
        case remainingSecs = "remaining_secs"
        case failures
    }
}

struct ProxyStatusPayload: Codable, Equatable, Sendable {
    let running: Bool
    let bindAddr: String
    let port: Int
    let lanAccess: Bool
    let apiKeySet: Bool
    let totalRequests: Int
    let totalErrors: Int
    let totalRetries: Int
    let inputTokens: Int
    let outputTokens: Int
    let cachedTokens: Int
    let cooldownCount: Int
    let uptimeSecs: Int
    let modelAliases: [String: String]
    let recentLogs: [ProxyLogEntry]
    let eligibleAccounts: Int
    let availableModels: [String]
    let idleTimeoutSecs: Int
    let idleRemainingSecs: Int?
    let cooldowns: [ProxyCooldownEntry]
    let pinnedAccount: String?
    let strictPin: Bool
    let revision: Int
    let unchanged: Bool

    static let stoppedDefault = ProxyStatusPayload(
        running: false,
        bindAddr: "127.0.0.1:8045",
        port: 8045,
        lanAccess: false,
        apiKeySet: false,
        totalRequests: 0,
        totalErrors: 0,
        totalRetries: 0,
        inputTokens: 0,
        outputTokens: 0,
        cachedTokens: 0,
        cooldownCount: 0,
        uptimeSecs: 0,
        modelAliases: [:],
        recentLogs: [],
        eligibleAccounts: 0,
        availableModels: [],
        idleTimeoutSecs: 1800,
        idleRemainingSecs: nil,
        cooldowns: [],
        pinnedAccount: nil,
        strictPin: false,
        revision: 0,
        unchanged: false
    )

    enum CodingKeys: String, CodingKey {
        case running
        case bindAddr = "bind_addr"
        case port
        case lanAccess = "lan_access"
        case apiKeySet = "api_key_set"
        case totalRequests = "total_requests"
        case totalErrors = "total_errors"
        case totalRetries = "total_retries"
        case inputTokens = "input_tokens"
        case outputTokens = "output_tokens"
        case cachedTokens = "cached_tokens"
        case cooldownCount = "cooldown_count"
        case uptimeSecs = "uptime_secs"
        case modelAliases = "model_aliases"
        case recentLogs = "recent_logs"
        case eligibleAccounts = "eligible_accounts"
        case availableModels = "available_models"
        case idleTimeoutSecs = "idle_timeout_secs"
        case idleRemainingSecs = "idle_remaining_secs"
        case cooldowns
        case pinnedAccount = "pinned_account"
        case strictPin = "strict_pin"
        case revision
        case unchanged
    }

    init(
        running: Bool,
        bindAddr: String,
        port: Int,
        lanAccess: Bool,
        apiKeySet: Bool,
        totalRequests: Int,
        totalErrors: Int,
        totalRetries: Int,
        inputTokens: Int,
        outputTokens: Int,
        cachedTokens: Int,
        cooldownCount: Int,
        uptimeSecs: Int,
        modelAliases: [String: String],
        recentLogs: [ProxyLogEntry],
        eligibleAccounts: Int,
        availableModels: [String],
        idleTimeoutSecs: Int,
        idleRemainingSecs: Int?,
        cooldowns: [ProxyCooldownEntry],
        pinnedAccount: String? = nil,
        strictPin: Bool = false,
        revision: Int = 0,
        unchanged: Bool = false
    ) {
        self.running = running
        self.bindAddr = bindAddr
        self.port = port
        self.lanAccess = lanAccess
        self.apiKeySet = apiKeySet
        self.totalRequests = totalRequests
        self.totalErrors = totalErrors
        self.totalRetries = totalRetries
        self.inputTokens = inputTokens
        self.outputTokens = outputTokens
        self.cachedTokens = cachedTokens
        self.cooldownCount = cooldownCount
        self.uptimeSecs = uptimeSecs
        self.modelAliases = modelAliases
        self.recentLogs = recentLogs
        self.eligibleAccounts = eligibleAccounts
        self.availableModels = availableModels
        self.idleTimeoutSecs = idleTimeoutSecs
        self.idleRemainingSecs = idleRemainingSecs
        self.cooldowns = cooldowns
        self.pinnedAccount = pinnedAccount
        self.strictPin = strictPin
        self.revision = revision
        self.unchanged = unchanged
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        running = try c.decodeIfPresent(Bool.self, forKey: .running) ?? false
        bindAddr = try c.decodeIfPresent(String.self, forKey: .bindAddr) ?? "127.0.0.1:8045"
        port = try c.decodeIfPresent(Int.self, forKey: .port) ?? 8045
        lanAccess = try c.decodeIfPresent(Bool.self, forKey: .lanAccess) ?? false
        apiKeySet = try c.decodeIfPresent(Bool.self, forKey: .apiKeySet) ?? false
        totalRequests = try c.decodeIfPresent(Int.self, forKey: .totalRequests) ?? 0
        totalErrors = try c.decodeIfPresent(Int.self, forKey: .totalErrors) ?? 0
        totalRetries = try c.decodeIfPresent(Int.self, forKey: .totalRetries) ?? 0
        inputTokens = try c.decodeIfPresent(Int.self, forKey: .inputTokens) ?? 0
        outputTokens = try c.decodeIfPresent(Int.self, forKey: .outputTokens) ?? 0
        cachedTokens = try c.decodeIfPresent(Int.self, forKey: .cachedTokens) ?? 0
        cooldownCount = try c.decodeIfPresent(Int.self, forKey: .cooldownCount) ?? 0
        uptimeSecs = try c.decodeIfPresent(Int.self, forKey: .uptimeSecs) ?? 0
        modelAliases = try c.decodeIfPresent([String: String].self, forKey: .modelAliases) ?? [:]
        recentLogs = try c.decodeIfPresent([ProxyLogEntry].self, forKey: .recentLogs) ?? []
        eligibleAccounts = try c.decodeIfPresent(Int.self, forKey: .eligibleAccounts) ?? 0
        availableModels = try c.decodeIfPresent([String].self, forKey: .availableModels) ?? []
        idleTimeoutSecs = try c.decodeIfPresent(Int.self, forKey: .idleTimeoutSecs) ?? 0
        idleRemainingSecs = try c.decodeIfPresent(Int.self, forKey: .idleRemainingSecs)
        cooldowns = try c.decodeIfPresent([ProxyCooldownEntry].self, forKey: .cooldowns) ?? []
        pinnedAccount = try c.decodeIfPresent(String.self, forKey: .pinnedAccount)
        strictPin = try c.decodeIfPresent(Bool.self, forKey: .strictPin) ?? false
        revision = try c.decodeIfPresent(Int.self, forKey: .revision) ?? 0
        unchanged = try c.decodeIfPresent(Bool.self, forKey: .unchanged) ?? false
    }
}

struct ProxyTestStep: Identifiable, Equatable, Sendable {
    let id = UUID()
    let name: String
    let ok: Bool
    let status: Int?
    let latencyMs: Int
    let detail: String
}

enum ProxySnippetFormat: String, CaseIterable, Identifiable {
    case curl = "cURL"
    case python = "Python"
    case claudeCode = "Claude Code"
    case openai = "OpenAI SDK"
    case gemini = "Gemini"

    var id: String { rawValue }
}

enum ProxyLiveFormat: String, CaseIterable, Identifiable {
    case openai = "OpenAI"
    case anthropic = "Anthropic"
    case gemini = "Gemini"

    var id: String { rawValue }
}

enum ProxyLogFilter: String, CaseIterable, Identifiable {
    case all = "All"
    case errors = "Errors"
    case streaming = "Streaming"

    var id: String { rawValue }
}
