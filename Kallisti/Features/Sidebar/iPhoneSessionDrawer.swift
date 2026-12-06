import SwiftUI
import UIKit

/// A slide-out session browser drawer for iPhone.
/// Uses a drag gesture to reveal/hide from the leading edge.
struct iPhoneSessionDrawer: View {
    @Environment(SessionListStore.self) private var sessionStore
    @Environment(TabRouter.self) private var router
    @Environment(AppContainer.self) private var container
    @Environment(SettingsStore.self) private var settingsStore
    @Binding var isOpen: Bool
    @State private var dragOffset: CGFloat = 0
    @State private var renamingSession: SessionSummary?
    @State private var renameText = ""

    var body: some View {
        GeometryReader { geometry in
            let drawerWidth = min(geometry.size.width * 0.82, 340)
            drawerBody(drawerWidth: drawerWidth)
        }
    }

    @ViewBuilder
    private func drawerBody(drawerWidth: CGFloat) -> some View {
        ZStack(alignment: .leading) {
            // Backdrop
            if isOpen {
                Color.black.opacity(0.35)
                    .ignoresSafeArea()
                    .onTapGesture { close() }
            }

            // Drawer content
            HStack(spacing: 0) {
                VStack(spacing: 0) {
                    drawerHeader
                    Divider()
                        .background(Design.Colors.divider)
                    sessionList
                }
                .frame(width: drawerWidth)
                .background(Design.Colors.background)
                .clipShape(
                    UnevenRoundedRectangle(
                        bottomTrailingRadius: Design.CornerRadius.lg,
                        topTrailingRadius: Design.CornerRadius.lg
                    )
                )

                Spacer()
            }
            // Build 284: closed is a hard guarantee, not arithmetic.
            //
            // 282 clamped this with `min(-drawerWidth, ...)`, which only guards
            // the case where the sum lands SHORT of hidden. A stale POSITIVE
            // drag leftover when closed still exposed the drawer, because
            // `-drawerWidth + dragOffset` is greater than `-drawerWidth` for any
            // positive offset. Screenshots in landscape show the strip.
            //
            // The offset is now derived from a single rule: when closed the
            // drawer's leading edge must be at or left of its own width, and
            // `dragOffset` may only ever move it FURTHER out, never back in.
            // `min(-drawerWidth, ...)` is kept as the outer bound and the drag
            // term is itself clamped to be non-positive while closed.
            .offset(x: isOpen
                    ? min(0, dragOffset)
                    : -drawerWidth + min(0, dragOffset))
            // Build 286: when fully closed, draw nothing at all.
            //
            // Every offset formula so far has been arithmetic that *should* hide
            // the drawer, and took two attempts to still leave a strip in
            // landscape. Geometry cannot leak a view that is not rendered, so the
            // closed state is now an explicit opacity of zero rather than a
            // position that happens to be off-screen. The 24pt edge-catcher below
            // is a separate view, so swipe-to-open is unaffected.
            .opacity(isOpen || dragOffset != 0 ? 1 : 0)
            .animation(Design.Motion.standard, value: isOpen)
            .animation(.interactiveSpring, value: dragOffset)

            // Always-on-screen edge-catcher: the drawer HStack above is offset
            // off-screen when closed, so its own gesture is unreachable by touch.
            // This invisible strip along the leading edge stays in place and
            // carries the same drag gesture so swipe-to-open actually works.
            if !isOpen {
                Color.clear
                    .frame(width: 24)
                    .contentShape(Rectangle())
                    .frame(maxHeight: .infinity)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .onChange(of: isOpen) { _, open in
            if open {
                dismissKeyboard()
            }
        }
        // Build 284: a rotation changes `drawerWidth` while a drag value may still
        // be in flight. Clearing it here means the closed offset is computed from
        // the new width alone, with no leftover to expose the drawer.
        .onChange(of: drawerWidth) { _, _ in
            dragOffset = 0
        }
        .gesture(
            DragGesture()
                .onChanged { value in
                    if isOpen {
                        // Only allow dragging closed (negative)
                        dragOffset = min(0, value.translation.width)
                    } else if value.startLocation.x < 24, value.translation.width > 10 {
                        // Only from the left edge: a drag that starts anywhere
                        // else belongs to the screen underneath - a navigation pop,
                        // a carousel, a swipe-to-delete.
                        // Allow peeking open from edge
                        dragOffset = value.translation.width
                    }
                }
                .onEnded { value in
                    let threshold = drawerWidth * 0.3
                    if isOpen {
                        if value.translation.width < -threshold {
                            close()
                        } else {
                            snapOpen()
                        }
                    } else {
                        if value.translation.width > threshold {
                            open()
                        } else {
                            snapClosed()
                        }
                    }
                }
        )
        .task {
            await sessionStore.loadSessions()
            sessionStore.startAutoRefresh()
        }
        .alert("Error", isPresented: Binding(
            get: { sessionStore.errorMessage != nil },
            set: { if !$0 { sessionStore.errorMessage = nil } }
        )) {
            Button("OK", role: .cancel) { sessionStore.errorMessage = nil }
        } message: {
            Text(sessionStore.errorMessage ?? "")
        }
        .alert("Rename Session", isPresented: .init(
            get: { renamingSession != nil },
            set: { if !$0 { renamingSession = nil } }
        )) {
            TextField("Title", text: $renameText)
            Button("Rename") {
                if let session = renamingSession {
                    Task { await sessionStore.renameSession(session, newTitle: renameText) }
                }
                renamingSession = nil
            }
            Button("Cancel", role: .cancel) { renamingSession = nil }
        }
        .onDisappear {
            sessionStore.stopAutoRefresh()
        }
    }

    // MARK: - Header

    private var drawerHeader: some View {
        HStack {
            // Build 118: "Kallisti" by default, customizable in Settings
            // (appDisplayName) so users can name it after their agent.
            Text(settingsStore.settings.appDisplayName)
                .font(Design.Typography.screenTitle)
                .foregroundStyle(Design.Colors.foreground)
            Spacer()
            VStack(spacing: 2) {
                Button {
                    Task {
                        HapticEngine.newChat()
                        await sessionStore.createNewSession()
                        if sessionStore.errorMessage == nil {
                            withAnimation(Design.Motion.standard) { isOpen = false }
                        }
                    }
                } label: {
                    // Build 118: bigger + chat bubble vector for discoverability.
                    Image(systemName: "bubble.left.and.bubble.right.fill")
                        .font(.system(size: Design.Size.iconMedium, weight: .semibold))
                        .foregroundStyle(Design.Brand.accent)
                        .frame(width: 40, height: 40)
                        .background(Design.Brand.accent.opacity(0.12))
                        .clipShape(Circle())
                }
                .buttonStyle(.plain)
                // Build 120: small caption under the icon.
                Text("New Chat")
                    .font(.system(size: 10, weight: .medium))
                    .foregroundStyle(Design.Colors.secondaryForeground)
            }
        }
        .padding(.horizontal, Design.Spacing.md)
        .padding(.vertical, Design.Spacing.md)
    }

    // MARK: - Session List

    private var sessionList: some View {
        List {
            // Filter chips
            filterChipsRow

            // Cross-device toggle
            allDevicesToggleRow

            // Search results or filtered sessions
            if let results = sessionStore.searchResults {
                searchResultsSection(results)
            } else if sessionStore.filteredSessions.isEmpty {
                emptyStateSection
            } else {
                ForEach(sessionStore.sessionSections) { section in
                    Section(section.title.uppercased()) {
                        ForEach(section.sessions) { session in
                            sessionRow(session, showPin: session.isPinned)
                        }
                    }
                }
            }

            // Load more
            if sessionStore.hasMore {
                loadMoreSection
            }
        }
        .listStyle(.plain)
        .scrollContentBackground(.hidden)
        .background(Design.Colors.background)
        .refreshable {
            await sessionStore.loadSessions(forceRefresh: true)
        }
    }

    // MARK: - Filter Chips

    private var filterChipsRow: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: Design.Spacing.xs) {
                ForEach(SessionFilter.allCases) { filter in
                    Button {
                        withAnimation(Design.Motion.standard) {
                            sessionStore.activeFilter = filter
                        }
                    } label: {
                        HStack(spacing: 4) {
                            Image(systemName: filter.icon)
                                .font(.system(size: 10))
                            Text(filter.rawValue)
                                .font(.system(size: 12, weight: .medium))
                        }
                        .padding(.horizontal, 10)
                        .padding(.vertical, 5)
                        .foregroundStyle(
                            sessionStore.activeFilter == filter
                                ? Design.Brand.accent
                                : Design.Colors.secondaryForeground
                        )
                        .background(
                            sessionStore.activeFilter == filter
                                ? Design.Brand.accent.opacity(0.12)
                                : Color.clear
                        )
                        .clipShape(Capsule())
                        .overlay(
                            Capsule().stroke(
                                sessionStore.activeFilter == filter
                                    ? Design.Brand.accent.opacity(0.3)
                                    : Design.Colors.secondaryForeground.opacity(0.2),
                                lineWidth: 1
                            )
                        )
                    }
                    .buttonStyle(.plain)
                }
            }
            .padding(.horizontal, Design.Spacing.md)
            .padding(.vertical, Design.Spacing.xs)
        }
        .listRowInsets(EdgeInsets())
        .listRowBackground(Color.clear)
    }

    // MARK: - All Devices Toggle

    private var allDevicesToggleRow: some View {
        // Build 53: the toggle now works in native mode too. The gateway has
        // no server-side per-device filter, so the app filters client-side:
        // OFF shows only sessions this device created (source ios/tui), ON
        // shows every session on the shared host. Same semantic as the old
        // relay toggle, just enforced locally.
        return AnyView(
            Toggle("All Devices", isOn: Bindable(sessionStore).showAllDevices)
                .font(.caption)
                .tint(Design.Brand.accent)
                .padding(.horizontal, Design.Spacing.md)
                .listRowBackground(Color.clear)
        )
    }

    // MARK: - Search Results

    private func searchResultsSection(_ results: [SessionSummary]) -> some View {
        Section("SEARCH RESULTS") {
            if results.isEmpty {
                Text("No results")
                    .font(Design.Typography.callout)
                    .foregroundStyle(Design.Colors.secondaryForeground)
            } else {
                ForEach(results) { session in
                    sessionRow(session)
                }
            }
        }
    }

    // MARK: - Session Row

    private func sessionRow(_ session: SessionSummary, showPin: Bool = false) -> some View {
        Button {
            close()
            Task { await sessionStore.switchToSession(session) }
        } label: {
            HStack(spacing: Design.Spacing.sm) {
                Image(systemName: session.sourceIcon)
                    .font(.system(size: Design.Size.iconSmall))
                    .foregroundStyle(
                        sessionStore.activeSessionID == session.id
                            ? Design.Brand.accent
                            : Design.Colors.secondaryForeground
                    )
                    .frame(width: 20)

                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: 4) {
                        Text(session.title)
                            .font(Design.Typography.body)
                            .foregroundStyle(
                                sessionStore.activeSessionID == session.id
                                    ? Design.Brand.accent
                                    : Design.Colors.foreground
                            )
                            .lineLimit(1)
                        if session.hasActivity {
                            Circle()
                                .fill(Color.blue)
                                .frame(width: 7, height: 7)
                                .accessibilityLabel("Active turn in progress")
                        }
                        if showPin {
                            Image(systemName: "pin.fill")
                                .font(.system(size: 8))
                                .foregroundStyle(Design.Brand.accent)
                                .rotationEffect(.degrees(45))
                        }
                    }
                    Text(session.previewText)
                        .font(Design.Typography.caption)
                        .foregroundStyle(Design.Colors.secondaryForeground)
                        .lineLimit(1)
                }

                Spacer()

                Text(session.relativeTimeString)
                    .font(Design.Typography.caption2)
                    .foregroundStyle(Design.Colors.secondaryForeground)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .listRowBackground(
            sessionStore.activeSessionID == session.id
                ? Design.Brand.accent.opacity(0.12)
                : Color.clear
        )
        .swipeActions(edge: .leading, allowsFullSwipe: true) {
            Button {
                Task { await sessionStore.togglePin(session) }
            } label: {
                Label(session.isPinned ? "Unpin" : "Pin",
                      systemImage: session.isPinned ? "pin.slash" : "pin")
            }
            .tint(Design.Brand.accent)
        }
        .swipeActions(edge: .trailing, allowsFullSwipe: true) {
            Button {
                Task { await sessionStore.archiveSession(session) }
            } label: {
                Label("Archive", systemImage: "archivebox")
            }
            .tint(.orange)
            Button(role: .destructive) {
                Task { await sessionStore.deleteSession(session) }
            } label: {
                Label("Delete", systemImage: "trash")
            }
        }
        .contextMenu {
            Button {
                Task { await sessionStore.togglePin(session) }
            } label: {
                Label(session.isPinned ? "Unpin" : "Pin",
                      systemImage: session.isPinned ? "pin.slash" : "pin")
            }
            Button {
                renameText = session.title
                // Brief delay so context-menu dismissal doesn't race the alert
                Task {
                    try? await Task.sleep(for: .milliseconds(300))
                    renamingSession = session
                }
            } label: {
                Label("Rename", systemImage: "pencil")
            }
            Button {
                Task { await sessionStore.archiveSession(session) }
            } label: {
                Label("Archive", systemImage: "archivebox")
            }
            // Build 128.41: copy the REAL Kallisti session id (state.db id,
            // e.g. 20260815_194256_f67d9a) for paste into hermes -r or an
            // @session link. Falls back to the app-facing UUID when the
            // connector hasn't populated sessionKey yet.
            Button {
                UIPasteboard.general.string = session.sessionKey ?? session.id.uuidString
            } label: {
                Label("Copy Session ID", systemImage: "doc.on.doc")
            }
            Button(role: .destructive) {
                Task { await sessionStore.deleteSession(session) }
            } label: {
                Label("Delete", systemImage: "trash")
            }
        }
    }

    // MARK: - Empty State

    private var emptyStateSection: some View {
        VStack(spacing: Design.Spacing.md) {
            Spacer().frame(height: 32)
            Image(systemName: sessionStore.activeFilter == .archived ? "archivebox" : "bubble.left.and.bubble.right")
                .font(.system(size: 28))
                .foregroundStyle(Design.Colors.secondaryForeground.opacity(0.5))
            Text(sessionStore.activeFilter == .archived ? "No Archived Sessions" : "No Sessions Yet")
                .font(Design.Typography.callout)
                .foregroundStyle(Design.Colors.secondaryForeground)
            Text(sessionStore.activeFilter == .archived
                 ? "Archived sessions will appear here."
                 : "Start a conversation to create your first session.")
                .font(Design.Typography.caption)
                .foregroundStyle(Design.Colors.secondaryForeground.opacity(0.7))
                .multilineTextAlignment(.center)
        }
        .frame(maxWidth: .infinity)
        .listRowBackground(Color.clear)
    }

    // MARK: - Load More

    private var loadMoreSection: some View {
        Button {
            Task { await sessionStore.loadMore() }
        } label: {
            HStack {
                Spacer()
                if sessionStore.isLoading {
                    ProgressView()
                        .tint(Design.Colors.secondaryForeground)
                } else {
                    Text("Load more")
                        .font(Design.Typography.callout)
                        .foregroundStyle(Design.Brand.accent)
                }
                Spacer()
            }
            .padding(.vertical, Design.Spacing.sm)
        }
        .buttonStyle(.plain)
    }

    // MARK: - Actions

    private func open()   { setDrawer(open: true) }
    private func close()  { setDrawer(open: false) }
    private func snapOpen()   { withAnimation(Design.Motion.standard) { dragOffset = 0; isOpen = true } }
    private func snapClosed() { withAnimation(Design.Motion.standard) { dragOffset = 0; isOpen = false } }

    private func setDrawer(open: Bool) {
        withAnimation(Design.Motion.standard) {
            isOpen = open
            dragOffset = 0
        }
        if open {
            dismissKeyboard()
        }
    }

    /// Drops the keyboard when the drawer opens so the drawer reads as a
    /// full-screen surface instead of sitting next to a focused composer.
    private func dismissKeyboard() {
        UIApplication.shared.sendAction(
            #selector(UIResponder.resignFirstResponder),
            to: nil, from: nil, for: nil
        )
    }
}
