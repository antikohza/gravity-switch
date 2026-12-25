import AppKit
import Combine
import SwiftUI

final class WindowLifecycleState: ObservableObject {
    @Published var isMainWindowOpen: Bool = true
}

final class AppDelegate: NSObject, NSApplicationDelegate {
    var hotKeyManager: HotKeyManager?
    var onTerminate: (() -> Void)?
    var onWillCloseMainWindow: (() -> Void)?
    var onShouldReopenMainWindow: (() -> Void)?
    var efficientModeCancellable: AnyCancellable?
    private var closeObserver: NSObjectProtocol?
    private var openObserver: NSObjectProtocol?

    func applicationDidFinishLaunching(_ notification: Notification) {
        signal(SIGPIPE, SIG_IGN)
        NSApp.setActivationPolicy(.regular)
        NSApp.activate(ignoringOtherApps: true)

        closeObserver = NotificationCenter.default.addObserver(
            forName: NSWindow.willCloseNotification,
            object: nil,
            queue: .main
        ) { [weak self] note in
            guard let window = note.object as? NSWindow else { return }
            let isMainWindow = window.title == "GravitySwitch" || window.identifier?.rawValue == "main"
            if isMainWindow {
                self?.onWillCloseMainWindow?()
            }
        }

        openObserver = NotificationCenter.default.addObserver(
            forName: NSWindow.didBecomeKeyNotification,
            object: nil,
            queue: .main
        ) { [weak self] note in
            guard let window = note.object as? NSWindow else { return }
            let isMainWindow = window.title == "GravitySwitch" || window.identifier?.rawValue == "main"
            if isMainWindow {
                self?.onShouldReopenMainWindow?()
            }
        }
    }

    func applicationWillTerminate(_ notification: Notification) {
        if let closeObserver {
            NotificationCenter.default.removeObserver(closeObserver)
            self.closeObserver = nil
        }
        if let openObserver {
            NotificationCenter.default.removeObserver(openObserver)
            self.openObserver = nil
        }
        efficientModeCancellable?.cancel()
        efficientModeCancellable = nil
        hotKeyManager?.unregister()
        onTerminate?()
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        onShouldReopenMainWindow?()
        if !flag {
            for window in sender.windows {
                if window.canBecomeMain {
                    window.makeKeyAndOrderFront(nil)
                    break
                }
            }
        }
        sender.activate(ignoringOtherApps: true)
        return true
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        false
    }
}

@main
struct GravitySwitchApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var appDelegate
    @StateObject private var appState: AppState
    @StateObject private var proxyState: ProxyState
    @StateObject private var windowLifecycle = WindowLifecycleState()

    init() {
        let app = AppState()
        let proxy = ProxyState(client: app.client)
        proxy.efficientMode = app.efficientMode
        proxy.onNotice = { [weak app] msg, isErr in
            app?.reportNotice(msg, isError: isErr)
        }
        proxy.onPinChanged = { [weak app] email, strict in
            app?.applyProxyPin(email: email, strict: strict)
        }
        app.onSetProxyPin = { [weak proxy] email, strict in
            proxy?.setPinnedAccount(email, strict: strict)
        }
        _appState = StateObject(wrappedValue: app)
        _proxyState = StateObject(wrappedValue: proxy)
    }

    var body: some Scene {
        Window("GravitySwitch", id: "main") {
            Group {
                if windowLifecycle.isMainWindowOpen {
                    MainWindowView(state: appState, proxyState: proxyState)
                } else {
                    EmptyView()
                }
            }
            .onAppear {
                appState.stopHeadlessDaemonIfRunning()
                proxyState.efficientMode = appState.efficientMode
                proxyState.startIfConfigured()
                wireDelegateCallbacks()
            }
        }
        .windowToolbarStyle(.unified)
        .defaultSize(width: 1040, height: 660)
        .commands {
            SidebarCommands()

            CommandMenu("Account") {
                Button("Add Google Account…") {
                    appState.startAddAccount()
                }
                .keyboardShortcut("a", modifiers: [.command, .shift])
                .disabled(appState.isAddingAccount || appState.isSwitching)

                Divider()

                Button("Switch to Next Best") {
                    appState.switchNextBest()
                }
                .keyboardShortcut("n", modifiers: .command)
                .disabled(appState.isSwitching || appState.topReadyCandidates.isEmpty)

                Button("Switch to Selected") {
                    appState.switchSelected()
                }
                .keyboardShortcut(.return, modifiers: .command)
                .disabled(appState.isSwitching || appState.selectedAccount == nil || appState.selectedAccount?.isActive == true)

                Divider()

                Button("Refresh Quotas") {
                    appState.refreshAll()
                }
                .keyboardShortcut("r", modifiers: .command)
                .disabled(appState.isManualRefreshing || appState.isSwitching)

                Button("Sync Active from Antigravity") {
                    appState.syncActiveAccount()
                }

                Divider()

                Button("Copy Email") {
                    if let email = appState.selectedAccount?.email {
                        appState.copyEmail(email)
                    }
                }
                .disabled(appState.selectedAccount == nil)
            }

            CommandGroup(after: .sidebar) {
                Divider()

                Button("Pool Overview") {
                    appState.overviewMode = .pool
                }
                .keyboardShortcut("0", modifiers: .command)

                Button("Switch History") {
                    appState.overviewMode = .history
                }
                .keyboardShortcut("9", modifiers: .command)

                Button("Reverse Proxy") {
                    appState.overviewMode = .proxy
                }
                .keyboardShortcut("8", modifiers: .command)

                Divider()

                Button("All Accounts") {
                    appState.statusFilter = .all
                    appState.overviewMode = .none
                }
                .keyboardShortcut("1", modifiers: .command)

                Button("Ready") {
                    appState.statusFilter = .ready
                    appState.overviewMode = .none
                }
                .keyboardShortcut("2", modifiers: .command)

                Button("Needs Attention") {
                    appState.statusFilter = .blocked
                    appState.overviewMode = .none
                }
                .keyboardShortcut("3", modifiers: .command)

                Divider()

                Toggle("Efficient Mode", isOn: $appState.efficientMode)
                    .keyboardShortcut("e", modifiers: [.command, .shift])
            }
        }

        Settings {
            SettingsView(state: appState)
        }

        MenuBarExtra {
            MenuBarView(state: appState, proxyState: proxyState) {
                NSApp.setActivationPolicy(.regular)
                windowLifecycle.isMainWindowOpen = true
            }
        } label: {
            HStack(spacing: 4) {
                Image(systemName: "gauge.medium")
                if appState.showMenuBarPct,
                   let active = appState.activeAccount,
                   active.hasQuotaData(for: appState.watchFamily) {
                    Text(Theme.formatPct(active.minQuota(for: appState.watchFamily)))
                        .monospacedDigit()
                }
            }
        }
        .menuBarExtraStyle(.window)
    }

    private func wireDelegateCallbacks() {
        if appDelegate.hotKeyManager == nil {
            let stateRef = appState
            let manager = HotKeyManager { [weak stateRef] in
                stateRef?.switchNextBest()
            }
            manager.registerNextBestHotKey()
            appDelegate.hotKeyManager = manager
        }
        if appDelegate.onTerminate == nil {
            let stateRef = appState
            let proxyRef = proxyState
            appDelegate.onTerminate = {
                proxyRef.shutdown()
                stateRef.shutdownEngineSync()
            }
        }
        if appDelegate.onWillCloseMainWindow == nil {
            let stateRef = appState
            let lifecycleRef = windowLifecycle
            appDelegate.onWillCloseMainWindow = {
                guard stateRef.efficientMode else { return }
                for window in NSApp.windows where window.title == "GravitySwitch" || window.identifier?.rawValue == "main" {
                    window.isReleasedWhenClosed = true
                }
                lifecycleRef.isMainWindowOpen = false
                NSApp.setActivationPolicy(.accessory)
                stateRef.reclaimMemory()
            }
        }
        if appDelegate.onShouldReopenMainWindow == nil {
            let lifecycleRef = windowLifecycle
            appDelegate.onShouldReopenMainWindow = {
                NSApp.setActivationPolicy(.regular)
                lifecycleRef.isMainWindowOpen = true
            }
        }
        if appDelegate.efficientModeCancellable == nil {
            let stateRef = appState
            let proxyRef = proxyState
            let lifecycleRef = windowLifecycle
            appDelegate.efficientModeCancellable = appState.$efficientMode
                .dropFirst()
                .receive(on: DispatchQueue.main)
                .sink { newValue in
                    proxyRef.efficientMode = newValue
                    if !newValue {
                        NSApp.setActivationPolicy(.regular)
                        lifecycleRef.isMainWindowOpen = true
                        for window in NSApp.windows where window.canBecomeMain {
                            window.makeKeyAndOrderFront(nil)
                            break
                        }
                        NSApp.activate(ignoringOtherApps: true)
                    }
                    let _ = stateRef
                }
        }
    }
}
