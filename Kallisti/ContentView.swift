import SwiftUI
import UIKit

struct MainTabView: View {
    @Environment(TabRouter.self) private var router
    @Environment(TalkStore.self) private var talkStore
    @Environment(ChatStore.self) private var chatStore
    @Environment(SettingsStore.self) private var settingsStore
    @State private var isSessionDrawerOpen = false

    /// Tabs whose screen has been mounted at least once.
    ///
    /// Build 299: a tab's `NavigationStack` used to build its screen immediately,
    /// so five navigation controllers - and five navigation bars - were live and
    /// re-laid out on every fold. Only the selected tab is visible; the others now
    /// mount when first visited and then stay mounted, so switching back is
    /// instant and state is not lost.
    @State private var visitedTabs: Set<AppTab> = [.chat]

    /// A selection the tab set can honour.
    ///
    /// Build 270: the tab set is now unconditional, so this is a plain pass-through.
    /// It stays a binding because the previously conditional tab taught the lesson
    /// the hard way - a `TabView` whose selection names a tag it no longer contains
    /// traps the runtime - and keeping the indirection makes that a one-line change
    /// rather than an architectural one if a tab is ever conditional again.
    /// Apply the tab bar's look a single time.
    ///
    /// `UITabBarAppearance` survives re-layout, so this does not need to run from
    /// the view body. Setting it here removes the three `toolbarBackground` /
    /// `toolbarColorScheme` modifiers that forced UIKit to re-resolve bar
    /// appearance on every layout pass during a fold.
    private static func installTabBarAppearance() {
        let appearance = UITabBarAppearance()
        appearance.configureWithOpaqueBackground()
        appearance.backgroundColor = UIColor(Design.Colors.background).withAlphaComponent(0.92)

        let item = appearance.stackedLayoutAppearance
        item.normal.iconColor = UIColor(Design.Colors.secondaryForeground)
        item.normal.titleTextAttributes = [.foregroundColor: UIColor(Design.Colors.secondaryForeground)]
        item.selected.iconColor = UIColor(Design.Brand.accent)
        item.selected.titleTextAttributes = [.foregroundColor: UIColor(Design.Brand.accent)]

        // `inline` and `compactInline` are what a landscape phone uses.
        appearance.inlineLayoutAppearance = item
        appearance.compactInlineLayoutAppearance = item

        UITabBar.appearance().standardAppearance = appearance
        UITabBar.appearance().scrollEdgeAppearance = appearance
    }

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
                // Build 299: mount on first selection.
                //
                // All five `NavigationStack`s were alive at once, so a fold laid
                // out five `UINavigationController`s plus their bars - and the
                // crash stack shows `_UITabBarControllerAdaptiveVisualStyle`
                // driving every one of them through
                // `_updateContentLayoutForSidebarAppearanceIfNeeded`. Only the
                // selected tab is visible, so only it needs a live stack.
                NavigationStack {
                    if visitedTabs.contains(.inbox) { InboxScreen() }
                }
                .tabItem { Label(AppTab.inbox.title, systemImage: AppTab.inbox.icon) }
                .tag(AppTab.inbox)

                // ── Quorum Tab ──
                NavigationStack {
                    if visitedTabs.contains(.quorum) { QuorumScreen() }
                }
                .tabItem { Label(AppTab.quorum.title, systemImage: AppTab.quorum.icon) }
                .tag(AppTab.quorum)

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
                    if visitedTabs.contains(.notes) { NotesWorkspaceView() }
                }
                .tabItem { Label(AppTab.notes.title, systemImage: AppTab.notes.icon) }
                .tag(AppTab.notes)

                // ── Settings Tab ──
                NavigationStack {
                    if visitedTabs.contains(.settings) {
                        SettingsScreen()
                            .navigationDestination(for: Route.self) { route in
                                routeDestination(route)
                            }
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
            // Build 298: install the bar appearance once, not per body pass.
            .onAppear {
                Self.installTabBarAppearance()
                // Build 314: census from a plain onAppear, which is proven to run here
                // (the appearance install has been working since 298). The background
                // GeometryReader and the .task in FoldDiagnosticsProbe both stayed
                // silent, so the diagnostic had never produced a number.
                FoldDiagnostics.census("launch")
                FoldDiagnostics.census("after-appearance")
            }
            .tint(Design.Brand.accent)
            // Build 298: tab bar theming moved out of the view body.
            //
            // These three modifiers re-asserted the bar's appearance on every
            // pass, and the crash stack names what that costs:
            //
            //   _UITabBarControllerAdaptiveVisualStyle
            //     _updateContentLayoutForSidebarAppearanceIfNeeded
            //     -> UITabBarController _updateLayoutForStatusBarAndInterfaceOrientation
            //       -> UINavigationController _positionNavigationBarHidden
            //         -> UINavigationBar layoutSubviews
            //           -> _UISceneIsNativeV68 -> FBSSettings lookup
            //
            // Five tabs means five navigation controllers, so every pass walked
            // five nav bars, and each one asked FrontBoard for scene bar-position
            // settings. 11.48s of CPU at 38%, killed by the scene-update watchdog.
            //
            // A `UITabBarAppearance` is applied ONCE, so the appearance is a
            // property of the bar rather than something the body re-asserts while
            // the tree is being laid out.
            .sheet(item: $router.activeSheet) { destination in
                sheetDestination(destination)
            }
            .fullScreenCover(isPresented: $router.isVoiceOverlayPresented) {
                VoiceOverlayScreen()
            }
            .onChange(of: router.selectedTab, initial: true) { _, tab in
                visitedTabs.insert(tab)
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
        // A meeting keeps recording while the operator uses any other tab. This strip says so
        // and takes them back.
        .overlay(alignment: .top) {
            QuorumRecordingBanner()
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