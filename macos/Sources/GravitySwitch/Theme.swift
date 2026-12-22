import AppKit
import SwiftUI

enum Theme {
    // Native macOS semantic colors (adapts automatically to Light & Dark mode)
    static let windowBackground = Color(nsColor: .windowBackgroundColor)
    static let separator = Color(nsColor: .separatorColor)

    // Muted semantic status colors (used sparingly for low quota / blocked state)
    static let statusReady = Color(nsColor: .systemGreen).opacity(0.85)
    static let statusWarn = Color(nsColor: .systemOrange).opacity(0.90)
    static let statusDanger = Color(nsColor: .systemRed).opacity(0.90)

    private static let formatterLock = NSLock()

    private static let isoFractionalFormatter: ISO8601DateFormatter = {
        let f = ISO8601DateFormatter()
        f.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        return f
    }()

    private static let isoStandardFormatter: ISO8601DateFormatter = {
        let f = ISO8601DateFormatter()
        f.formatOptions = [.withInternetDateTime]
        return f
    }()

    private static let decimalFormatter: NumberFormatter = {
        let f = NumberFormatter()
        f.numberStyle = .decimal
        f.groupingSeparator = ","
        return f
    }()

    static func barColor(for pct: Double?) -> Color {
        guard let pct else { return .secondary }
        if pct < 15.0 { return statusDanger }
        if pct < 35.0 { return statusWarn }
        return .accentColor
    }

    static func quotaColor(for pct: Double?) -> Color {
        barColor(for: pct)
    }

    static func listMetricColor(for pct: Double?) -> Color {
        guard let pct else { return .secondary }
        if pct < 10.0 { return statusDanger }
        if pct < 25.0 { return statusWarn }
        return .secondary
    }

    static func statusColor(for status: AccountStatus) -> Color {
        switch status {
        case .ready:
            return statusReady
        case .rateLimited:
            return statusWarn
        case .validationRequired, .expired, .forbidden:
            return statusDanger
        case .unknown:
            return .secondary
        }
    }

    static func emailHandle(_ email: String) -> String {
        if let at = email.firstIndex(of: "@") {
            return String(email[..<at])
        }
        return email
    }

    static func formatPct(_ pct: Double?) -> String {
        guard let pct else { return "—" }
        return String(format: "%.0f%%", pct.rounded())
    }

    static func formatDollars(_ amount: Double) -> String {
        let rounded = Int(amount.rounded())
        formatterLock.lock()
        let numStr = decimalFormatter.string(from: NSNumber(value: rounded)) ?? "\(rounded)"
        formatterLock.unlock()
        return "$\(numStr)"
    }

    static func formatDurationShort(_ seconds: TimeInterval) -> String {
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

    static func formatResetCountdown(_ isoString: String?, now: Date = Date()) -> String {
        guard let isoString, !isoString.isEmpty else { return "—" }
        guard let targetDate = parseISO8601(isoString) else { return "—" }
        let seconds = Int(targetDate.timeIntervalSince(now))
        if seconds <= 0 { return "now" }
        let minutes = seconds / 60
        if minutes >= 24 * 60 {
            let days = minutes / (24 * 60)
            let hours = (minutes % (24 * 60)) / 60
            return "\(days)d \(hours)h"
        } else if minutes >= 60 {
            let hours = minutes / 60
            let remMins = minutes % 60
            return "\(hours)h \(remMins)m"
        } else {
            return "\(minutes)m"
        }
    }

    static func formatRelativeCheck(_ checkedAtMs: Int64?, now: Date = Date()) -> String {
        guard let checkedAtMs else { return "—" }
        let date = Date(timeIntervalSince1970: TimeInterval(checkedAtMs) / 1000.0)
        let seconds = max(0, Int(now.timeIntervalSince(date)))
        if seconds < 5 { return "Just now" }
        if seconds < 60 { return "\(seconds)s ago" }
        let minutes = seconds / 60
        if minutes < 60 { return "\(minutes)m ago" }
        let hours = minutes / 60
        return "\(hours)h ago"
    }

    static func parseISO8601(_ string: String) -> Date? {
        formatterLock.lock()
        defer { formatterLock.unlock() }
        if let d = isoFractionalFormatter.date(from: string) {
            return d
        }
        return isoStandardFormatter.date(from: string)
    }
}
