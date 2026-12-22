import SwiftUI

struct SwitchHistoryView: View {
    @ObservedObject var state: AppState

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 24) {
                header
                Divider()

                if state.switchHistory.isEmpty {
                    Text("No switches recorded yet.")
                        .font(.system(size: 13))
                        .foregroundStyle(.secondary)
                } else {
                    TimelineView(.periodic(from: .now, by: 30)) { ctx in
                        VStack(spacing: 0) {
                            ForEach(state.switchHistory) { entry in
                                HistoryRow(entry: entry, now: ctx.date)
                                Divider()
                            }
                        }
                    }
                }
            }
            .padding(28)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .background(Theme.windowBackground)
    }

    private var header: some View {
        HStack(alignment: .top, spacing: 16) {
            VStack(alignment: .leading, spacing: 6) {
                Text("Switch History")
                    .font(.system(size: 22, weight: .semibold))
                    .foregroundStyle(.primary)

                Text("\(state.switchHistory.count) recent rotations")
                    .font(.system(size: 13).monospacedDigit())
                    .foregroundStyle(.secondary)
            }

            Spacer()

            if !state.switchHistory.isEmpty {
                Button("Clear") {
                    state.clearHistory()
                }
                .buttonStyle(.bordered)
                .controlSize(.regular)
            }
        }
    }
}

private struct HistoryRow: View {
    let entry: SwitchHistoryEntry
    let now: Date

    var body: some View {
        HStack(spacing: 12) {
            let fromText = entry.fromEmail.map { Theme.emailHandle($0) } ?? "—"
            let toText = Theme.emailHandle(entry.toEmail)

            Text("\(fromText) → \(toText)")
                .font(.system(size: 13, weight: .medium))
                .foregroundStyle(.primary)
                .lineLimit(1)

            Text("· \(entry.reason)")
                .font(.system(size: 12))
                .foregroundStyle(.secondary)

            if entry.resumed {
                Text("· resumed")
                    .font(.system(size: 11.5))
                    .foregroundStyle(.tertiary)
            }

            Spacer()

            Text("\(entry.elapsedMs)ms")
                .font(.system(size: 12).monospacedDigit())
                .foregroundStyle(.secondary)

            Text("· \(Theme.formatRelativeCheck(Int64(entry.timestamp.timeIntervalSince1970 * 1000), now: now))")
                .font(.system(size: 12).monospacedDigit())
                .foregroundStyle(.tertiary)
                .frame(width: 82, alignment: .trailing)
        }
        .padding(.vertical, 10)
    }
}
