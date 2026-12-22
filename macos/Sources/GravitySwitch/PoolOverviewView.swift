import SwiftUI

struct PoolOverviewView: View {
    @ObservedObject var state: AppState

    var body: some View {
        let stats = state.poolStats

        ScrollView {
            TimelineView(.periodic(from: .now, by: 30)) { ctx in
                VStack(alignment: .leading, spacing: 24) {
                    header(stats)
                    Divider()
                    capacityMetersSection(stats, now: ctx.date)
                    Divider()
                    summaryGrid(stats)
                    Divider()
                    drainedSection(stats, now: ctx.date)
                }
                .padding(28)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .background(Theme.windowBackground)
    }

    private func header(_ stats: PoolStats) -> some View {
        HStack(alignment: .top, spacing: 16) {
            VStack(alignment: .leading, spacing: 6) {
                Text("Pool Overview")
                    .font(.system(size: 22, weight: .semibold))
                    .foregroundStyle(.primary)

                Text(stats.tierSummaryLine)
                    .font(.system(size: 13).monospacedDigit())
                    .foregroundStyle(.secondary)
            }

            Spacer()

            Button(state.isManualRefreshing ? "Refreshing..." : "Refresh") {
                state.refreshAll()
            }
            .buttonStyle(.bordered)
            .controlSize(.regular)
            .disabled(state.isManualRefreshing || state.isSwitching)
        }
    }

    private func capacityMetersSection(_ stats: PoolStats, now: Date) -> some View {
        let columns = [
            GridItem(.flexible(), spacing: 24),
            GridItem(.flexible(), spacing: 24)
        ]

        return VStack(alignment: .leading, spacing: 18) {
            Text("Capacity")
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(.primary)

            LazyVGrid(columns: columns, spacing: 28) {
                PoolRingGauge(shortTitle: "Gemini 5h", bucket: stats.gemini5h, now: now)
                PoolRingGauge(shortTitle: "Gemini Weekly", bucket: stats.geminiWeekly, now: now)
                PoolRingGauge(shortTitle: "Claude 5h", bucket: stats.claude5h, now: now)
                PoolRingGauge(shortTitle: "Claude Weekly", bucket: stats.claudeWeekly, now: now)
            }
            .frame(maxWidth: .infinity)

            if let burn = state.burnRate {
                Text(burn.caption)
                    .font(.system(size: 11.5).monospacedDigit())
                    .foregroundStyle(.secondary)
                    .padding(.top, 2)
            }
        }
    }

    private func summaryGrid(_ stats: PoolStats) -> some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Summary")
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(.primary)

            Grid(alignment: .leading, horizontalSpacing: 24, verticalSpacing: 10) {
                GridRow {
                    Text("Ready Accounts")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                    Text("\(stats.readyCount) of \(stats.totalAccounts)")
                        .font(.system(size: 12).monospacedDigit())
                        .foregroundStyle(.primary)
                }

                GridRow {
                    Text("Needs Attention")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                    Text("\(stats.blockedCount)")
                        .font(.system(size: 12).monospacedDigit())
                        .foregroundStyle(stats.blockedCount > 0 ? Theme.statusDanger : .primary)
                }

                GridRow {
                    Text("Best Gemini")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                    if let best = stats.bestGeminiAccount {
                        Button {
                            state.selectAccount(id: best.id)
                        } label: {
                            HStack(spacing: 6) {
                                Text(Theme.emailHandle(best.email))
                                    .foregroundStyle(Color.accentColor)
                                Text(Theme.formatPct(best.minQuota(for: .gemini)))
                                    .foregroundStyle(.secondary)
                            }
                            .font(.system(size: 12).monospacedDigit())
                        }
                        .buttonStyle(.plain)
                    } else {
                        Text("—")
                            .font(.system(size: 12))
                            .foregroundStyle(.secondary)
                    }
                }

                GridRow {
                    Text("Best Claude")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                    if let best = stats.bestClaudeAccount {
                        Button {
                            state.selectAccount(id: best.id)
                        } label: {
                            HStack(spacing: 6) {
                                Text(Theme.emailHandle(best.email))
                                    .foregroundStyle(Color.accentColor)
                                Text(Theme.formatPct(best.minQuota(for: .claude)))
                                    .foregroundStyle(.secondary)
                            }
                            .font(.system(size: 12).monospacedDigit())
                        }
                        .buttonStyle(.plain)
                    } else {
                        Text("—")
                            .font(.system(size: 12))
                            .foregroundStyle(.secondary)
                    }
                }

                GridRow {
                    Text("Last Poll")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                    let rel = Theme.formatRelativeCheck(stats.latestCheckedAtMs)
                    let msText = state.lastPollMs.map { " · \($0)ms" } ?? ""
                    Text("\(rel)\(msText)")
                        .font(.system(size: 12).monospacedDigit())
                        .foregroundStyle(.primary)
                }
            }
        }
    }

    private func drainedSection(_ stats: PoolStats, now: Date) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Below 80%")
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(.primary)

            if stats.drainedAccounts.isEmpty {
                Text("All ready accounts are at or above 80%.")
                    .font(.system(size: 12))
                    .foregroundStyle(.secondary)
            } else {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(stats.drainedAccounts) { entry in
                        Button {
                            state.selectAccount(id: entry.id)
                        } label: {
                            HStack(spacing: 12) {
                                Text(Theme.emailHandle(entry.email))
                                    .font(.system(size: 12.5))
                                    .foregroundStyle(.primary)
                                    .lineLimit(1)
                                Spacer()
                                Text(Theme.formatPct(entry.lowestPct))
                                    .font(.system(size: 12, weight: .medium).monospacedDigit())
                                    .foregroundStyle(Theme.listMetricColor(for: entry.lowestPct))
                                Text("· resets in \(Theme.formatResetCountdown(entry.lowestReset, now: now))")
                                    .font(.system(size: 11.5).monospacedDigit())
                                    .foregroundStyle(.secondary)
                                    .frame(width: 120, alignment: .trailing)
                            }
                            .padding(.vertical, 4)
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                    }
                }
            }
        }
    }
}

private struct PoolRingGauge: View {
    let shortTitle: String
    let bucket: PoolBucketStats
    let now: Date
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        let hasData = bucket.capacityUnits > 0
        let fraction = hasData ? max(0, min(1, bucket.pct / 100.0)) : 0
        let remainingInt = Int(bucket.pct.rounded())
        let emptyInt = max(0, 100 - remainingInt)
        let subLabel = !hasData ? "—" : (bucket.pct >= 99.5 ? "full" : "\(emptyInt)% empty")

        VStack(spacing: 10) {
            ZStack {
                Circle()
                    .stroke(Color.secondary.opacity(0.20), style: StrokeStyle(lineWidth: 8, lineCap: .round))

                if hasData {
                    Circle()
                        .trim(from: 0, to: fraction)
                        .stroke(
                            Theme.quotaColor(for: bucket.pct),
                            style: StrokeStyle(lineWidth: 8, lineCap: .round)
                        )
                        .rotationEffect(.degrees(-90))
                        .animation(reduceMotion ? nil : .easeOut(duration: 0.25), value: bucket.pct)
                }

                VStack(spacing: 1) {
                    Text(Theme.formatPct(hasData ? bucket.pct : nil))
                        .font(.system(size: 20, weight: .semibold).monospacedDigit())
                        .foregroundStyle(.primary)
                    Text(subLabel)
                        .font(.system(size: 11).monospacedDigit())
                        .foregroundStyle(.secondary)
                }
            }
            .frame(width: 96, height: 96)

            VStack(spacing: 3) {
                Text(shortTitle)
                    .font(.system(size: 13, weight: .medium))
                    .foregroundStyle(.primary)

                if let left = bucket.dollarsLeft, let cap = bucket.dollarsCap {
                    let prefix = bucket.hasEstimatedNonPro ? "Pro: " : ""
                    Text("\(prefix)\(Theme.formatDollars(left)) / \(Theme.formatDollars(cap)) left")
                        .font(.system(size: 11.5, weight: .medium).monospacedDigit())
                        .foregroundStyle(.secondary)
                }

                Text(String(format: "%.1f / %d acct", bucket.remainingUnits, bucket.capacityUnits))
                    .font(.system(size: 11.5).monospacedDigit())
                    .foregroundStyle(.secondary)

                Text(detailCaption(now: now))
                    .font(.system(size: 11).monospacedDigit())
                    .foregroundStyle(.tertiary)
                    .lineLimit(1)
            }
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(bucket.title)
        .accessibilityValue(
            hasData
                ? "\(remainingInt) percent remaining, \(emptyInt) percent empty"
                : "No data"
        )
    }

    private func detailCaption(now: Date) -> String {
        var parts: [String] = []
        if bucket.fullCount > 0 { parts.append("\(bucket.fullCount) full") }
        if bucket.partialCount > 0 { parts.append("\(bucket.partialCount) partial") }
        if bucket.lowCount > 0 { parts.append("\(bucket.lowCount) low") }
        if parts.isEmpty { parts.append("0 ready") }
        if let reset = bucket.soonestReset {
            parts.append("resets \(Theme.formatResetCountdown(reset, now: now))")
        }
        return parts.joined(separator: " · ")
    }
}
