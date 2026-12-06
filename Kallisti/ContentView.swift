import SwiftUI

struct MainTabView: View {
    @Environment(TabRouter.self) private var router
    @Environment(TalkStore.self) private var talkStore
    @Environment(ChatStore.self) private var chatStore
    @Environment(SettingsStore.self) private var settingsStore
    @State private var isSessionDrawerOpen = false

    /// A selection the tab set can honour.
    ///
    /// Build 270: the tab set is now unconditional, so this is a plain pass-through.
    /// It stays a binding because the previously conditional tab taught the lesson
    /// the hard way - a `TabView` whose selection names a tag it no longer contains
    /// traps the runtime - and keeping the indirection makes that a one-line change
    /// rather than an architectural one if a tab is ever conditional again.
    private var safeSelectedTab: Binding<AppTab> {
        Binding(
            get: { router.selectedTab },
            set: { router.selectedTab = $0 }
        )
    }

    var body: some View {
        @Bindable var router = router
        ZStack {
            // Build 128.81: system tab bar restored. The iPad top nav bar
            // size was right - it just needed Kallisti theming, not a
            // custom replacement. Notes rides as a tab with the handwriting
            // icon on both platforms.
            TabView(selection: safeSelectedTab) {
                // ── Chat Tab ──
                NavigationStack(path: router.binding(for: .chat)) {
                    ChatScreen(isSessionDrawerOpen: $isSessionDrawerOpen)
                        .navigationDestination(for: Route.self) { route in
                            routeDestination(route)
                        }
                }
                .tabItem { Label(AppTab.chat.title, systemImage: AppTab.chat.icon) }
                .tag(AppTab.chat)

                // ── Inbox Tab ──
                NavigationStack {
                    InboxScreen()
                }
                .tabItem { Label(AppTab.inbox.title, systemImage: AppTab.inbox.icon) }
                .tag(AppTab.inbox)

                // ── Talk Tab ──
                NavigationStack {
                    TalkModeScreen()
                }
                .tabItem { Label(AppTab.talk.title, systemImage: AppTab.talk.icon) }
                .tag(AppTab.talk)

                // ── Notes Tab (handwriting icon) ──
                // Build 270: always present.
                //
                // 265 made this conditional on available width so a collapsed
                // phone bar would not be crowded. That was a mistake on a
                // foldable: width changes at runtime, so the tab was inserted
                // and removed from a live `TabView` on every fold, unfold and
                // display switch. A container that appears and disappears
                // mid-transition - and carries its own `NavigationSplitView` -
                // is what produced the black window before the crash.
                //
                // It was never needed. `NotesWorkspaceView` is a
                // `NavigationSplitView`, which collapses to a single column by
                // itself at compact width, so the outer display degrades
                // gracefully with no conditional at all.
                NavigationStack {
                    NotesWorkspaceView()
                }
                .tabItem { Label(AppTab.notes.title, systemImage: AppTab.notes.icon) }
                .tag(AppTab.notes)

                // ── Settings Tab ──
                NavigationStack {
                    SettingsScreen()
                        .navigationDestination(for: Route.self) { route in
                            routeDestination(route)
                        }
                }
                .tabItem { Label(AppTab.settings.title, systemImage: AppTab.settings.icon) }
                .tag(AppTab.settings)
            }
            // Build 285: no adaptive sidebar for the tab bar. See the note on
            // `TabView` above - this is the line that stops the rotation-time
            // sidebar re-layout that was tripping the watchdog.
            .tabViewStyle(.tabBarOnly)
            .foldDiagnostics()
            .tint(Design.Brand.accent)
            // Kallisti theming for the system bar: obsidian material, platinum
            // tint. On iPad this is the top nav bar; on iPhone the bottom bar.
            .toolbarBackground(Design.Colors.background.opacity(0.92), for: .tabBar)
            .toolbarBackground(.visible, for: .tabBar)
            .toolbarColorScheme(.dark, for: .tabBar)
            .sheet(item: $router.activeSheet) { destination in
                sheetDestination(destination)
            }
            .fullScreenCover(isPresented: $router.isVoiceOverlayPresented) {
                VoiceOverlayScreen()
            }
            .onChange(of: talkStore.lastCompletedSession != nil) { _, hasSession in
                if hasSession, let session = talkStore.lastCompletedSession {
                    Task {
                        await chatStore.injectVoiceTranscript(
                            voiceSessionId: session.voiceSessionId,
                            duration: session.duration
                        )
                        talkStore.clearLastCompletedSession()
                    }
                }
            }

            // Session drawer overlay (swipe from left edge) - hidden entirely
            // in TUI mode: the terminal owns the whole chat surface.
            if settingsStore.settings.chatDisplayMode == .rich {
                iPhoneSessionDrawer(isOpen: $isSessionDrawerOpen)
            }
        }
    }

    @ViewBuilder
    private func routeDestination(_ route: Route) -> some View {
        switch route {
        case .permissions:
            PermissionsScreen()
        case .connectHost:
            ConnectKallistiHostScreen()
        case .gatewayStatus:
            GatewayStatusScreen()
        case .gatewayLogs:
            GatewayLogsScreen()
        case .configEditor:
            ConfigEditorScreen()
        case let .daemonGroup(group):
            DaemonGroupScreen(group: group)
        case .daemonSteward:
            DaemonGroupScreen(group: .automation, keys: DaemonSetting.stewardKeys)
        }
    }

    @ViewBuilder
    private func sheetDestination(_ destination: SheetDestination) -> some View {
        switch destination {
        case .settings:
            NavigationStack {
                SettingsScreen()
            }
            .presentationDetents([.large])
            .presentationDragIndicator(.visible)
        case .attachments:
            EmptyView()
        case .newChat:
            EmptyView()
        }
    }
}