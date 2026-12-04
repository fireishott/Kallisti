import SwiftUI

/// Root view that adapts to device class:
/// - iPad: Two-column NavigationSplitView (sidebar + content) with optional trailing inspector
/// - iPhone (both orientations): TabView with slide-out session drawer
struct AdaptiveRootView: View {
    @Environment(TabRouter.self) private var router
    @Environment(SettingsStore.self) private var settingsStore
    /// Kept in sync with the content column so the inspector's width maths can
    /// see the real pane.
    @Environment(\.horizontalSizeClass) private var horizontalSizeClass
    @State private var selectedSection: SidebarSection = .chat
    @State private var isRightPanelOpen = false
    @State private var rightPanelTab: RightPanelTab = .logs
    @State private var rightPanelWidth: CGFloat = 320
    /// Build 128.67: sidebar visibility. Tied to the Auto-Close Sidebar
    /// setting - when enabled, selecting a conversation collapses the
    /// sidebar to the detail column.
    @State private var columnVisibility: NavigationSplitViewVisibility = .all

    private let minInspectorWidth: CGFloat = 280
    private let maxInspectorWidth: CGFloat = 480
    private let minChatWidth: CGFloat = 420

    /// Build 265: the inspector only has room to exist when the content column
    /// is wide. Inside a Duo's split pane that is a property of the pane, which
    /// never exceeds what `minChatWidth + minInspectorWidth` needs; clamping
    /// here stops the inspector from shoving the transcript under the fold.
    private var inspectorFitsThePane: Bool {
        DeviceClass.hasWideRoom(horizontalSizeClass)
    }

    private var useIPadLayout: Bool {
        DeviceClass.isPad
    }

    var body: some View {
        // Build 128.77: unified navigation. iPads get the same bottom
        // TabView as iPhones - no separate split-view sidebar. Cron and
        // Skills live under Settings on both platforms.
        MainTabView()
            .onAppear { installRouterBinding() }
            .onDisappear { removeRouterBinding() }
    }

    // MARK: - iPad Layout (Two-column split + optional inspector)

    private var iPadLayout: some View {
        GeometryReader { geometry in
            let availableWidth = geometry.size.width
            let clampedInspectorWidth = clampInspectorWidth(
                available: availableWidth
            )

            HStack(spacing: 0) {
                // True two-column split: sidebar + content (detail)
                NavigationSplitView(columnVisibility: $columnVisibility) {
                    iPadSidebarView(
                        selectedSection: $selectedSection,
                        isRightPanelOpen: $isRightPanelOpen,
                        onConversationSelected: {
                            if settingsStore.settings.autoCloseSidebarOnSelection {
                                withAnimation(Design.Motion.standard) {
                                    columnVisibility = .detailOnly
                                }
                            }
                        }
                    )
                } detail: {
                    contentColumn
                }
                .navigationSplitViewColumnWidth(
                    min: 280, ideal: 360, max: 400
                )
                .gesture(
                    DragGesture(minimumDistance: 20)
                        .onEnded { value in
                            if value.translation.width < -50 && !isRightPanelOpen {
                                withAnimation(Design.Motion.standard) {
                                    isRightPanelOpen = true
                                }
                            } else if value.translation.width > 50 && isRightPanelOpen {
                                withAnimation(Design.Motion.standard) {
                                    isRightPanelOpen = false
                                }
                            }
                        }
                )

                // Inspector: genuinely inserted/removed from layout
                //
                // Build 265: also gated on the pane. On a Duo in a split or on
                // the outer display, `clampedInspectorWidth` bottoms out at the
                // 280pt minimum and would squeeze the transcript past
                // `minChatWidth` into the fold. Closing it rather than
                // over-shrinking the chat matches what the width clamp is
                // trying to protect.
                if isRightPanelOpen && inspectorFitsThePane {
                    inspectorDivider(clampedWidth: clampedInspectorWidth)

                    iPadRightPanelView(
                        isOpen: $isRightPanelOpen,
                        selectedTab: $rightPanelTab
                    )
                    .frame(width: clampedInspectorWidth)
                    .background(Design.Colors.surface)
                    .transition(.move(edge: .trailing).combined(with: .opacity))
                }
            }
            .animation(Design.Motion.standard, value: isRightPanelOpen)
        }
    }

    /// Clamp inspector width so chat never drops below the readable minimum.
    private func clampInspectorWidth(available: CGFloat) -> CGFloat {
        let sidebarBudget: CGFloat = 360
        let maxAllowed = available - sidebarBudget - minChatWidth
        let clamped = min(rightPanelWidth, max(maxAllowed, minInspectorWidth))
        return min(clamped, maxInspectorWidth)
    }

    /// Drag handle between content and inspector for resizing.
    private func inspectorDivider(clampedWidth: CGFloat) -> some View {
        Rectangle()
            .fill(Design.Colors.divider)
            .frame(width: 1)
            .contentShape(Rectangle())
            .frame(width: 8)
            .gesture(
                DragGesture(minimumDistance: 0)
                    .onChanged { value in
                        let newWidth = clampedWidth - value.translation.width
                        rightPanelWidth = max(
                            minInspectorWidth,
                            min(newWidth, maxInspectorWidth)
                        )
                    }
            )
            .resizeCursor()
    }

    @ViewBuilder
    private var contentColumn: some View {
        switch selectedSection {
        case .chat:
            ChatScreen(isSessionDrawerOpen: .constant(false))
                .toolbar {
                    ToolbarItem(placement: .topBarTrailing) {
                        rightPanelToggle
                    }
                }
        case .inbox:
            InboxScreen()
                .toolbar {
                    ToolbarItem(placement: .topBarTrailing) {
                        rightPanelToggle
                    }
                }
        case .talk:
            TalkModeScreen()
        case .notes:
            NotesWorkspaceView()
        case .settings:
            NavigationStack(path: router.pathBinding()) {
                SettingsScreen()
                    .navigationDestination(for: Route.self) { route in
                        routeDestination(route)
                    }
            }
        }
    }

    private var rightPanelToggle: some View {
        Button {
            withAnimation(Design.Motion.standard) {
                isRightPanelOpen.toggle()
            }
        } label: {
            Image(systemName: "sidebar.right")
                .font(.system(size: 16, weight: .medium))
                .foregroundStyle(
                    isRightPanelOpen ? Design.Brand.accent : Design.Colors.secondaryForeground
                )
        }
        .buttonStyle(.plain)
        .accessibilityLabel(isRightPanelOpen ? "Close inspector" : "Open inspector")
        // Build 265: hide rather than offer a panel the pane cannot hold. A
        // disabled-but-visible control would be a tap that does nothing.
        .opacity(inspectorFitsThePane ? 1 : 0)
        .disabled(!inspectorFitsThePane)
        .accessibilityHidden(!inspectorFitsThePane)
    }

    // MARK: - Navigation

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

    // MARK: - Router Synchronization

    private func installRouterBinding() {
        router.oniPadSectionSwitch = { [self] section in
            withAnimation {
                selectedSection = section
            }
        }
        syncRouterToSection()
    }

    private func removeRouterBinding() {
        router.oniPadSectionSwitch = nil
    }

    private func syncRouterToSection() {
        switch router.selectedTab {
        case .chat: selectedSection = .chat
        case .inbox: selectedSection = .inbox
        case .talk: selectedSection = .talk
        case .notes: selectedSection = .notes
        case .settings: selectedSection = .settings
        }
    }
}

// MARK: - Cursor helper (no-op on iOS/iPadOS — drag handle still works via gesture)

#if canImport(AppKit)
import AppKit

extension View {
    func resizeCursor() -> some View {
        self.onHover { inside in
            if inside { NSCursor.resizeLeftRight.push() } else { NSCursor.pop() }
        }
    }
}
#else
extension View {
    func resizeCursor() -> some View { self }
}
#endif
