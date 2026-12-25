import SwiftUI

private final class MainWindowDialogState: ObservableObject {
    @Published var editingNoteEmail: String?
    @Published var editingNoteDraft: String = ""
    @Published var removingEmail: String?
}

struct MainWindowView: View {
    @ObservedObject var state: AppState
    @ObservedObject var proxyState: ProxyState
    @StateObject private var dialogs = MainWindowDialogState()

    var body: some View {
        NavigationSplitView {
            sidebar
        } detail: {
            if state.overviewMode == .none {
                HSplitView {
                    accountList
                        .frame(minWidth: 260, idealWidth: 320, maxWidth: 420)
                    detailPane
                        .frame(minWidth: 380, maxWidth: .infinity, maxHeight: .infinity)
                }
            } else {
                detailPane
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .searchable(text: $state.searchText, placement: .toolbar, prompt: "Filter accounts")
        .toolbar {
            ToolbarItem(placement: .automatic) {
                Button {
                    state.startAddAccount()
                } label: {
                    Label("Add Account", systemImage: "plus")
                }
                .disabled(state.isAddingAccount || state.isSwitching)
                .keyboardShortcut("a", modifiers: [.command, .shift])
                .help("Add Google Account (Cmd-Shift-A)")
            }

            ToolbarItem(placement: .automatic) {
                Button {
                    state.refreshAll()
                } label: {
                    Label("Refresh", systemImage: "arrow.clockwise")
                }
                .disabled(state.isManualRefreshing || state.isSwitching)
                .keyboardShortcut("r", modifiers: .command)
                .help("Refresh all accounts (Cmd-R)")
            }

            ToolbarItem(placement: .primaryAction) {
                Button {
                    state.switchNextBest()
                } label: {
                    Label("Next Best", systemImage: "arrow.left.arrow.right")
                }
                .disabled(state.isSwitching || state.topReadyCandidates.isEmpty)
                .keyboardShortcut("n", modifiers: .command)
                .help("Switch to next best account (Cmd-N)")
            }
        }
        .frame(minWidth: 860, minHeight: 520)
        .sheet(
            isPresented: Binding(
                get: { state.isAddingAccount },
                set: { if !$0 { state.cancelAddAccount() } }
            )
        ) {
            VStack(spacing: 14) {
                ProgressView()
                    .controlSize(.small)

                Text("Add Google Account")
                    .font(.system(size: 15, weight: .semibold))

                Text("Complete sign-in in your browser to add the account and fetch its quota.")
                    .font(.system(size: 12.5))
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
                    .frame(maxWidth: 300)

                Button("Cancel") {
                    state.cancelAddAccount()
                }
                .keyboardShortcut(.cancelAction)
                .padding(.top, 4)
            }
            .padding(24)
            .frame(width: 360)
        }
        .sheet(
            isPresented: Binding(
                get: { dialogs.editingNoteEmail != nil },
                set: { if !$0 { dialogs.editingNoteEmail = nil } }
            )
        ) {
            VStack(alignment: .leading, spacing: 14) {
                Text("Account Note")
                    .font(.system(size: 15, weight: .semibold))

                if let email = dialogs.editingNoteEmail {
                    Text(email)
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                }

                TextField("Add a short note...", text: $dialogs.editingNoteDraft)
                    .textFieldStyle(.roundedBorder)

                HStack {
                    Spacer()
                    Button("Cancel") {
                        dialogs.editingNoteEmail = nil
                    }
                    .keyboardShortcut(.cancelAction)

                    Button("Save") {
                        if let email = dialogs.editingNoteEmail {
                            state.setNote(dialogs.editingNoteDraft, for: email)
                        }
                        dialogs.editingNoteEmail = nil
                    }
                    .buttonStyle(.borderedProminent)
                    .keyboardShortcut(.defaultAction)
                }
            }
            .padding(20)
            .frame(width: 360)
        }
        .confirmationDialog(
            "Remove Account?",
            isPresented: Binding(
                get: { dialogs.removingEmail != nil },
                set: { if !$0 { dialogs.removingEmail = nil } }
            ),
            presenting: dialogs.removingEmail
        ) { email in
            Button("Remove \(Theme.emailHandle(email))", role: .destructive) {
                state.removeAccount(email: email)
                dialogs.removingEmail = nil
            }
            Button("Cancel", role: .cancel) {
                dialogs.removingEmail = nil
            }
        } message: { email in
            Text("This removes \(email) from GravitySwitch's local account database.")
        }
        .confirmationDialog(
            "Switch to Proxy Account?",
            isPresented: Binding(
                get: { state.confirmingPinnedSwitchEmail != nil },
                set: { if !$0 { state.confirmingPinnedSwitchEmail = nil } }
            ),
            presenting: state.confirmingPinnedSwitchEmail
        ) { _ in
            Button("Switch Anyway") {
                state.confirmPinnedSwitch()
            }
            Button("Cancel", role: .cancel) {
                state.confirmingPinnedSwitchEmail = nil
            }
        } message: { email in
            Text("\(email) is reserved for local Reverse Proxy use. Switching Antigravity desktop to it will share its quota.")
        }
        .onAppear {
            state.start()
        }
    }

    // MARK: - Column 1: Sidebar

    private enum SidebarItem: Hashable {
        case pool
        case proxy
        case history
        case filter(StatusFilter)
    }

    private var sidebarSelection: Binding<SidebarItem?> {
        Binding(
            get: {
                switch state.overviewMode {
                case .pool: return .pool
                case .proxy: return .proxy
                case .history: return .history
                case .none: return .filter(state.statusFilter)
                }
            },
            set: { item in
                guard let item else { return }
                switch item {
                case .pool:
                    state.overviewMode = .pool
                case .proxy:
                    state.overviewMode = .proxy
                case .history:
                    state.overviewMode = .history
                case .filter(let f):
                    state.statusFilter = f
                    state.overviewMode = .none
                }
            }
        )
    }

    private var accountSelection: Binding<String?> {
        Binding(
            get: { state.selectedAccountID },
            set: { id in
                state.selectedAccountID = id
                if id != nil {
                    state.overviewMode = .none
                }
            }
        )
    }

    private var sidebar: some View {
        List(selection: sidebarSelection) {
            Section("Overview") {
                HStack(spacing: 8) {
                    Image(systemName: "chart.bar")
                        .symbolRenderingMode(.hierarchical)
                        .foregroundStyle(.secondary)
                        .frame(width: 16)
                    Text("Pool")
                        .font(.system(size: 13))
                    Spacer()
                    Text(Theme.formatPct(state.poolStats.readyCount > 0 ? state.poolStats.minPoolPct : nil))
                        .font(.system(size: 11.5).monospacedDigit())
                        .foregroundStyle(.secondary)
                }
                .tag(SidebarItem.pool)

                HStack(spacing: 8) {
                    Image(systemName: "clock.arrow.circlepath")
                        .symbolRenderingMode(.hierarchical)
                        .foregroundStyle(.secondary)
                        .frame(width: 16)
                    Text("History")
                        .font(.system(size: 13))
                    Spacer()
                    if !state.switchHistory.isEmpty {
                        Text("\(state.switchHistory.count)")
                            .font(.system(size: 11.5).monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
                }
                .tag(SidebarItem.history)

                HStack(spacing: 8) {
                    Image(systemName: "arrow.triangle.branch")
                        .symbolRenderingMode(.hierarchical)
                        .foregroundStyle(.secondary)
                        .frame(width: 16)
                    Text("Proxy")
                        .font(.system(size: 13))
                    Spacer()
                    Circle()
                        .fill(proxyState.status.running ? Theme.statusReady : .secondary.opacity(0.4))
                        .frame(width: 6, height: 6)
                }
                .tag(SidebarItem.proxy)
            }

            Section("Accounts") {
                ForEach(StatusFilter.allCases) { filter in
                    HStack(spacing: 8) {
                        Image(systemName: filter.systemImage)
                            .symbolRenderingMode(.hierarchical)
                            .foregroundStyle(.secondary)
                            .frame(width: 16)
                        Text(filter.rawValue)
                            .font(.system(size: 13))
                        Spacer()
                        Text("\(state.count(for: filter))")
                            .font(.system(size: 11.5).monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
                    .tag(SidebarItem.filter(filter))
                }
            }

            Section("Watch") {
                ForEach(WatchFamily.allCases) { family in
                    Button {
                        state.watchFamily = family
                    } label: {
                        HStack {
                            Text(family.displayLabel)
                                .font(.system(size: 13))
                                .foregroundStyle(.primary)
                            Spacer()
                            if state.watchFamily == family {
                                Image(systemName: "checkmark")
                                    .font(.system(size: 11, weight: .semibold))
                                    .foregroundStyle(.secondary)
                            }
                        }
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                }
            }
        }
        .listStyle(.sidebar)
        .safeAreaInset(edge: .bottom, spacing: 0) {
            VStack(alignment: .leading, spacing: 10) {
                Divider()

                Toggle("Auto-switch", isOn: $state.autoSwitch)
                    .toggleStyle(.switch)
                    .controlSize(.mini)
                    .font(.system(size: 12))

                let pollText = state.lastPollMs.map { "\($0)ms" } ?? "—"
                Text("\(Int(state.activePollSecs))s poll · \(pollText)")
                    .font(.system(size: 11).monospacedDigit())
                    .foregroundStyle(.tertiary)
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 12)
        }
        .navigationSplitViewColumnWidth(min: 185, ideal: 210, max: 250)
    }

    // MARK: - Column 2: Account List

    private var accountList: some View {
        Group {
            if state.filteredAccounts.isEmpty {
                ContentUnavailableView(
                    "No matching accounts",
                    systemImage: "person.slash",
                    description: Text("Try clearing the search query or switching filters.")
                )
            } else {
                List(state.filteredAccounts, selection: accountSelection) { account in
                    AccountListRow(
                        account: account,
                        isExcluded: state.isExcluded(account.email),
                        isPinnedProxy: state.isReservedForProxy(account.email)
                    )
                    .tag(account.id)
                    .contextMenu {
                        Button("Switch to Account") {
                            state.switchTo(email: account.email)
                        }
                        .disabled(account.isActive || state.isSwitching)

                        Button("Copy Email") {
                            state.copyEmail(account.email)
                        }

                        Divider()

                        Button(state.isExcluded(account.email) ? "Resume Auto-Switch" : "Pause Auto-Switch") {
                            state.toggleExcluded(account.email)
                        }

                        if state.isReservedForProxy(account.email) {
                            Button("Release Proxy Account") {
                                state.requestSetProxyPin(email: nil, strict: false)
                            }
                        } else {
                            Button("Use as Proxy Account") {
                                state.requestSetProxyPin(email: account.email, strict: state.pinnedProxyStrict)
                            }
                        }

                        Button("Edit Note…") {
                            dialogs.editingNoteDraft = state.note(for: account.email) ?? ""
                            dialogs.editingNoteEmail = account.email
                        }

                        Divider()

                        Button("Refresh All") {
                            state.refreshAll()
                        }
                        .disabled(state.isManualRefreshing)

                        Button("Remove Account…", role: .destructive) {
                            dialogs.removingEmail = account.email
                        }
                    }
                    .onTapGesture(count: 2) {
                        if !account.isActive && !state.isSwitching {
                            state.switchTo(email: account.email)
                        }
                    }
                }
                .listStyle(.inset)
            }
        }
    }

    // MARK: - Column 3: Detail Pane

    private var detailPane: some View {
        Group {
            switch state.overviewMode {
            case .pool:
                PoolOverviewView(state: state)
            case .proxy:
                ProxyView(proxy: proxyState, availableEmails: state.accounts.map(\.email))
            case .history:
                SwitchHistoryView(state: state)
            case .none:
                if let account = state.selectedAccount {
                    ScrollView {
                        VStack(alignment: .leading, spacing: 24) {
                            detailHeader(account)
                            Divider()
                            quotaWindowsSection(account)
                            Divider()
                            detailsGrid(account)
                        }
                        .padding(28)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    }
                } else {
                    ContentUnavailableView("Select an account", systemImage: "person.crop.circle")
                }
            }
        }
        .safeAreaInset(edge: .bottom, spacing: 0) {
            if let notice = state.notice {
                VStack(spacing: 0) {
                    Divider()
                    HStack(spacing: 8) {
                        Text(notice.message)
                            .font(.system(size: 12).monospacedDigit())
                            .foregroundStyle(notice.isError ? Theme.statusDanger : .secondary)
                            .lineLimit(1)
                            .help(notice.message)
                        Spacer()
                        Button {
                            state.dismissNotice()
                        } label: {
                            Image(systemName: "xmark")
                                .font(.system(size: 10, weight: .medium))
                                .foregroundStyle(.secondary)
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel("Dismiss notice")
                    }
                    .padding(.horizontal, 28)
                    .padding(.vertical, 8)
                    .background(Theme.windowBackground)
                }
            }
        }
        .background(Theme.windowBackground)
        .navigationSplitViewColumnWidth(min: 340, ideal: 440)
    }

    private func detailHeader(_ account: AccountSummary) -> some View {
        HStack(alignment: .top, spacing: 16) {
            VStack(alignment: .leading, spacing: 6) {
                Text(Theme.emailHandle(account.email))
                    .font(.system(size: 22, weight: .semibold))
                    .foregroundStyle(.primary)

                HStack(spacing: 6) {
                    Text(account.email)
                        .font(.system(size: 13))
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)

                    Button {
                        state.copyEmail(account.email)
                    } label: {
                        Image(systemName: "doc.on.doc")
                            .font(.system(size: 11))
                            .foregroundStyle(.secondary)
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Copy email")
                    .help("Copy email")
                }

                if let note = state.note(for: account.email) {
                    Text(note)
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                }

                HStack(spacing: 8) {
                    Circle()
                        .fill(Theme.statusColor(for: account.status))
                        .frame(width: 7, height: 7)
                    Text(account.status.displayLabel)
                        .font(.system(size: 12))
                        .foregroundStyle(account.status.isReady ? .secondary : Theme.statusColor(for: account.status))
                    Text("·")
                        .foregroundStyle(.tertiary)
                    Text(account.tier.displayLabel)
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                    if state.isExcluded(account.email) {
                        Text("· Paused")
                            .font(.system(size: 12))
                            .foregroundStyle(Theme.statusWarn)
                    }
                }
                .padding(.top, 2)
            }

            Spacer()

            if account.status == .validationRequired {
                HStack(spacing: 8) {
                    Button("Copy Link") {
                        state.verifyAccount(email: account.email, open: false)
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.regular)
                    .disabled(state.isVerifying)

                    Button(state.isVerifying ? "Opening..." : "Verify Account") {
                        state.verifyAccount(email: account.email, open: true)
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.regular)
                    .disabled(state.isVerifying)
                }
            } else if account.isActive {
                Button("Active") {}
                    .buttonStyle(.borderedProminent)
                    .controlSize(.regular)
                    .disabled(true)
            } else {
                Button(state.isSwitching ? "Switching..." : "Switch to Account") {
                    state.switchTo(email: account.email)
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.regular)
                .disabled(state.isSwitching)
                .keyboardShortcut(.return, modifiers: .command)
            }
        }
    }

    private func quotaWindowsSection(_ account: AccountSummary) -> some View {
        VStack(alignment: .leading, spacing: 16) {
            Text("Quota Windows")
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(.primary)

            TimelineView(.periodic(from: .now, by: 30)) { ctx in
                VStack(spacing: 14) {
                    QuotaWindowRow(
                        title: "Gemini · 5-hour window",
                        pct: account.gemini5h,
                        reset: account.gemini5hReset,
                        now: ctx.date
                    )
                    QuotaWindowRow(
                        title: "Gemini · Weekly window",
                        pct: account.geminiWeekly,
                        reset: account.geminiWeeklyReset,
                        now: ctx.date
                    )
                    QuotaWindowRow(
                        title: "Claude · 5-hour window",
                        pct: account.claude5h,
                        reset: account.claude5hReset,
                        now: ctx.date
                    )
                    QuotaWindowRow(
                        title: "Claude · Weekly window",
                        pct: account.claudeWeekly,
                        reset: account.claudeWeeklyReset,
                        now: ctx.date
                    )
                }
            }
        }
    }

    private func detailsGrid(_ account: AccountSummary) -> some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Details")
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(.primary)

            Grid(alignment: .leading, horizontalSpacing: 24, verticalSpacing: 10) {
                GridRow {
                    Text("Status")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(account.status.displayLabel)
                            .font(.system(size: 12))
                            .foregroundStyle(.primary)
                        if let reason = account.statusReason, !reason.isEmpty {
                            Text(reason)
                                .font(.system(size: 11.5))
                                .foregroundStyle(Theme.statusColor(for: account.status))
                                .textSelection(.enabled)
                        }
                    }
                }

                GridRow {
                    Text("Tier")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                    Text(account.tier.displayLabel)
                        .font(.system(size: 12))
                        .foregroundStyle(.primary)
                }

                GridRow {
                    Text("Project ID")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                    Text(account.projectId ?? "—")
                        .font(.system(size: 12).monospaced())
                        .foregroundStyle(.primary)
                        .textSelection(.enabled)
                }

                GridRow {
                    Text("Last Checked")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                    Text(Theme.formatRelativeCheck(account.checkedAtMs))
                        .font(.system(size: 12).monospacedDigit())
                        .foregroundStyle(.primary)
                }

                GridRow {
                    Text("Auto-Switch")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                    HStack(spacing: 12) {
                        Text(state.isExcluded(account.email) ? "Paused" : "Included")
                            .font(.system(size: 12))
                            .foregroundStyle(.primary)
                        Button(state.isExcluded(account.email) ? "Resume" : "Pause") {
                            state.toggleExcluded(account.email)
                        }
                        .buttonStyle(.link)
                        .font(.system(size: 12))
                    }
                }

                GridRow {
                    Text("Proxy Role")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                    HStack(spacing: 12) {
                        Text(state.isReservedForProxy(account.email) ? "Dedicated Proxy" : "Standard Pool")
                            .font(.system(size: 12))
                            .foregroundStyle(.primary)
                        if state.isReservedForProxy(account.email) {
                            Button("Release Proxy Account") {
                                state.requestSetProxyPin(email: nil, strict: false)
                            }
                            .buttonStyle(.link)
                            .font(.system(size: 12))
                        } else {
                            Button("Use as Proxy Account") {
                                state.requestSetProxyPin(email: account.email, strict: state.pinnedProxyStrict)
                            }
                            .buttonStyle(.link)
                            .font(.system(size: 12))
                        }
                    }
                }

                GridRow {
                    Text("Note")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                    HStack(spacing: 12) {
                        Text(state.note(for: account.email) ?? "—")
                            .font(.system(size: 12))
                            .foregroundStyle(state.note(for: account.email) != nil ? .primary : .secondary)
                        Button("Edit…") {
                            dialogs.editingNoteDraft = state.note(for: account.email) ?? ""
                            dialogs.editingNoteEmail = account.email
                        }
                        .buttonStyle(.link)
                        .font(.system(size: 12))
                    }
                }
            }

            HStack {
                Spacer()
                Button("Remove Account…", role: .destructive) {
                    dialogs.removingEmail = account.email
                }
                .buttonStyle(.borderless)
                .font(.system(size: 12))
                .foregroundStyle(Theme.statusDanger)
            }
            .padding(.top, 4)
        }
    }
}

// MARK: - Supporting Views

private struct AccountListRow: View {
    let account: AccountSummary
    let isExcluded: Bool
    let isPinnedProxy: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 8) {
                Text(Theme.emailHandle(account.email))
                    .font(.system(size: 13, weight: account.isActive ? .medium : .regular))
                    .foregroundStyle(.primary)
                    .lineLimit(1)

                Spacer()

                if isPinnedProxy {
                    Text("Proxy")
                        .font(.system(size: 11))
                        .foregroundStyle(.secondary)
                }

                if isExcluded {
                    Text("Paused")
                        .font(.system(size: 11))
                        .foregroundStyle(.secondary)
                }

                if account.isActive {
                    HStack(spacing: 4) {
                        Circle()
                            .fill(Color.accentColor)
                            .frame(width: 6, height: 6)
                        Text("Active")
                            .font(.system(size: 11, weight: .medium))
                            .foregroundStyle(Color.accentColor)
                    }
                }
            }

            HStack(spacing: 12) {
                metricGroup(
                    prefix: "G",
                    first: account.gemini5h,
                    second: account.geminiWeekly
                )
                metricGroup(
                    prefix: "C",
                    first: account.claude5h,
                    second: account.claudeWeekly
                )
                if account.status.isBlocked {
                    Text(account.status.displayLabel)
                        .font(.system(size: 11))
                        .foregroundStyle(Theme.statusColor(for: account.status))
                        .lineLimit(1)
                }
            }
            .font(.system(size: 11.5).monospacedDigit())
        }
        .padding(.vertical, 6)
    }

    private func metricGroup(prefix: String, first: Double?, second: Double?) -> some View {
        HStack(spacing: 4) {
            Text(prefix)
                .foregroundStyle(.tertiary)
            Text(Theme.formatPct(first))
                .foregroundStyle(account.status.isBlocked ? Theme.statusDanger : Theme.listMetricColor(for: first))
            Text("·")
                .foregroundStyle(.tertiary)
            Text(Theme.formatPct(second))
                .foregroundStyle(account.status.isBlocked ? Theme.statusDanger : Theme.listMetricColor(for: second))
        }
    }
}

private struct QuotaWindowRow: View {
    let title: String
    let pct: Double?
    let reset: String?
    let now: Date

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text(title)
                    .font(.system(size: 12.5))
                    .foregroundStyle(.primary)
                Spacer()
                Text(Theme.formatPct(pct))
                    .font(.system(size: 12.5, weight: .medium).monospacedDigit())
                    .foregroundStyle(.primary)
                Text("· Resets in \(Theme.formatResetCountdown(reset, now: now))")
                    .font(.system(size: 11.5).monospacedDigit())
                    .foregroundStyle(.secondary)
            }

            GeometryReader { geo in
                let fraction = max(0, min(1, (pct ?? 0) / 100.0))
                ZStack(alignment: .leading) {
                    RoundedRectangle(cornerRadius: 3)
                        .fill(Color.primary.opacity(0.08))
                    if pct != nil {
                        RoundedRectangle(cornerRadius: 3)
                            .fill(Theme.barColor(for: pct))
                            .frame(width: geo.size.width * fraction)
                    }
                }
            }
            .frame(height: 6)
        }
    }
}
