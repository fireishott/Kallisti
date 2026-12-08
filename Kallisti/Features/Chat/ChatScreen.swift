import SwiftUI
import UIKit

/// Inline marquee for the compact model pill. Auto-scrolls the full model
/// name horizontally when it overflows its container, and falls back to a
/// static (truncated) label when Reduce Motion is enabled or the text fits.
///
/// Inlined into ChatScreen.swift because only the model pill uses it; creating
/// a new file would require registering it in the .pbxproj and that churn is
// Build 294: MarqueeText removed. It had no call sites left, and its body was
// a GeometryReader whose onGeometryChange wrote `containerWidth`, which then fed
// its own `frame(height:)` - a self-referential measurement of exactly the kind
// that produced the SwiftUI `CoreViewSetGeometry` recursion in the watchdog
// reports. Dead code that can loop is still a loop waiting to be reached.


struct ChatScreen: View {
    @Environment(ChatStore.self) private var chatStore
    @Environment(ModelStore.self) private var modelStore
    @Environment(ProfileStore.self) private var profileStore
    @Environment(KallistiHostStore.self) private var hostStore
    @Environment(PairingStore.self) private var pairingStore
    @Environment(AppSessionStore.self) private var sessionStore
    @Environment(SettingsStore.self) private var settingsStore
    @Environment(ThemeManager.self) private var themeManager
    @Environment(\.scenePhase) private var scenePhase
    // Build 315: read by the TOOLBAR only. A size-class read invalidates the view that
    // declares it, which is why 301 removed the transcript's copy - it was re-truncating
    // a label here and re-laying out the whole screen. The toolbar needs it, and the
    // toolbar is not the transcript.
    @Environment(\.horizontalSizeClass) private var horizontalSizeClass
    @Environment(TabRouter.self) private var router
    @Environment(HeraldCanvasStore.self) private var canvasStore
    @Environment(SessionListStore.self) private var sessionListStore
    @Environment(AppContainer.self) private var container
    @Binding var isSessionDrawerOpen: Bool

    @State private var pendingAttachments: [PendingAttachment] = []
    /// Build 170: approvals the daemon is holding.

    /// Build 274: every sheet this screen can present, as one identity.
    ///
    /// There used to be SEVEN stacked `.sheet(isPresented:)` modifiers on this
    /// view's chain. SwiftUI installs one presentation host per chain, so stacked
    /// sheets collide: a later one can be silently dropped, and it only comes
    /// back when the view is rebuilt - which is why rotating the screen made the
    /// model picker appear. One `.sheet(item:)` cannot collide with itself.
    enum ChatSheet: String, Identifiable {
        case approvals
        case attachments
        case modelPicker
        case queue
        case subagents
        case harnessMonitor
        case canvas
        var id: String { rawValue }
    }

    /// The sheet currently presented, if any.
    @State private var activeChatSheet: ChatSheet?

    /// Build 280: the status bubble as a popover anchored to the wide chip -
    /// the arrangement the iPad uses and the screenshots show working.
    @State private var showWideContextPopover = false
    /// Build 281: the compact chip owns a popover too, so whichever chip
    /// `ViewThatFits` selects presents the same bubble the same way.
    @State private var showCompactContextPopover = false

    /// Build 283: laptop-mode pointer, normalised 0...1 over the display half.

    /// Whether this scene is actually foreground-active.
    ///
    /// Used to suppress overlays that can only be valid while a fetch is in flight.
    @State private var isForegroundActive = true

    /// Build 316: laptop-mode pointer, normalised 0...1 over the display half.
    @State private var laptopPointer = CGPoint(x: 0.5, y: 0.5)
    @State private var laptopPointerVisible = false
    /// Whether the fold has handed input to the deck, which hides the inline composer.
    @State private var laptopDeckEngaged = false

    /// Whether an explicit compress is in flight.
    @State private var isCompressing = false
    /// What the daemon said about the last explicit compress, when it refused.
    @State private var compressionNotice: String?

    /// Backed by ChatStore so the draft survives view recreation during reconnects.
    private var messageTextBinding: Binding<String> {
        Binding(
            get: { chatStore.loadDraft(for: chatStore.conversation?.id ?? UUID()) },
            set: { chatStore.saveDraft($0, for: chatStore.conversation?.id ?? UUID()) }
        )
    }
    @State private var showClearConfirmation = false
    @State private var showStatusCard = false
    @State private var scrollProxy: ScrollViewProxy?
    // Build 111: plain @State, not @FocusState. The composer is a UIKit-backed
    // UITextView (no .focused() anchor), so FocusState gets zeroed by the focus
    // engine on every re-render and the keyboard dropped after each keystroke.
    @State private var isComposerFocused = false
    // Build 128.1: visible catch-up button spinner state.
    @State private var isCatchingUp = false

    // Scroll debounce during streaming — coalesces multiple scrollToBottom()
    // triggers from different onChange handlers into one per ~100ms, preventing
    // the "chats fly off screen" effect when delta flushes and stream-end both
    // fire scroll requests in the same run loop.
    @State private var autoScrollTask: Task<Void, Never>?
    @State private var isUserScrolling = false
    @State private var userScrollTimer: Timer?
    @State private var lastKnownContentLength: Int = 0
    private static let scrollDebounceInterval: Duration = .milliseconds(100)

    /// The daemon's harness runs. The banner above the composer and the sheet
    /// it opens read the same model, so one two-second poll feeds both.
    @State private var harnessMonitor = HarnessMonitorModel()
    /// Build 128.52: queue manager sheet - view/edit/delete queued messages.
    /// Build 118: breathing animation state for the chat-switch overlay coin.
    @State private var switchCoinBreathes = false

    // Scroll-to-bottom arrow: only show when the user has actually scrolled
    // away from the bottom, not on every drag gesture. Uses onScrollGeometryChange
    // (iOS 18+) to detect proximity to the content bottom.
    @State private var isNearBottom = true

    /// Build 265: the transcript pane's height, measured rather than assumed
    /// from the screen. On iPhone Duo the chat column can be one half of a fold,
    /// and the large reasoning viewport sizes itself against this so it cannot
    /// grow past the space it actually has.
    @State private var transcriptPaneHeight: CGFloat = 0
    // Build 31: show Jump to Latest whenever the user is scrolled away from
    // the bottom, independently of the old 3s drag timer window.  The previous
    // condition (isUserScrolling && !isNearBottom) hid the arrow after the
    // timer expired even though the user was still reading history.
    private var showScrollArrow: Bool {
        !isNearBottom
    }

    var body: some View {
        scrollAnchored {
            ZStack {
            if settingsStore.settings.chatDisplayMode == .rich {
                // Build 318: the wallpaper is drawn for every style again.
                //
                // 308 short-circuited `.default` to a flat colour while chasing the
                // fold crash, and 315 proved that crash was `ViewThatFits` in the
                // toolbar - so this shortcut was collateral damage. It is also the
                // reason the default chat background went black: the artwork is
                // `KallistiWallpaper`, and nothing was drawing it.
                //
                // `ChatWallpaperBackground` is cheap now: it measures nothing, it holds
                // one cached image, and `defaultBackground` gives that image a definite
                // size with `Color.clear.overlay` plus a clip.
                ChatWallpaperBackground(
                    wallpaper: settingsStore.settings.chatWallpaper,
                    tint: themeManager.preset.accent
                )
                .ignoresSafeArea()

                // Scrim: Herald messages render as plain text with no bubble background,
                // and user bubbles use a near-transparent surface tint (Design.Colors.surface),
                // so busy wallpapers (gradients/textures/photos) need dimming here to keep
                // text legible. `.default` is already a near-flat system background, so it's
                // left unscrimmed.
                if wallpaperScrimOpacity > 0 {
                    Design.Colors.background
                        .opacity(wallpaperScrimOpacity)
                        .ignoresSafeArea()
                }
            }

            VStack(spacing: 0) {
                if pairingStore.isPaired, hostStore.connectionState != .online {
                    connectionBanner
                }
                // D4: contextWarningBanner removed — the percentage was
                // fabricated from cumulative billing tokens / 256K fallback.
                // The context ring in the model pill already shows real data.
                // D3: Belt-and-braces — require an actual in-flight stream
                // before showing the banner, so a latched .reconnecting can't
                // survive even if the store fix is bypassed.
                // Build 64: also show whenever the store has a live stall
                // snapshot, so the banner appears the moment a stall is
                // declared (the snapshot is set in `markStalled` from the
                // same call sites that flip streamingPhase). Inside the
                // view, the TimelineView body returns an empty view when
                // no snapshot is present, so the outer `if` is purely
                // for layout cost avoidance.
                if chatStore.isStreaming, chatStore.stallSnapshot != nil || chatStore.streamingPhase == .stalled || chatStore.streamingPhase == .reconnecting {
                    streamingPhaseBanner
                }
                // Where the turn actually is. A long turn used to show a
                // spinner and nothing else, which the operator cannot tell
                // apart from a daemon that stopped working.
                if chatStore.liveRound.isVisible {
                    liveRoundBar
                }
                // Build 33: a gateway restart supersedes transport banners —
                // the stream was suspended on purpose, so explain why.
                if chatStore.restartInProgress {
                    restartBanner
                }
                if settingsStore.settings.chatDisplayMode == .terminal {
                    // Build 128.82: REAL embedded terminal. The connector's
                    // /v1/terminal WS bridge spawns `hermes --tui` in a PTY
                    // on the host; SwiftTerm renders the actual CLI. Input,
                    // resize, ESC all ride the socket. No themed skin.
                    TUITerminalScreen()
                } else {
                    // Build 317: laptop mode wraps the TRANSCRIPT, not the composer.
                    //
                    // The split measures the pane it is placed in, and requires 200pt on
                    // both halves. Around a composer that was impossible - the feature
                    // could never engage, which is why the toggle changed nothing. Here
                    // the measured pane is the transcript's, which really is the display
                    // half, and the deck sits below it in place of the composer.
                    // Build 322: always mounted, no setting.
                    //
                    // The split is a no-op when there is no fold - the deck sits at zero
                    // height - so the only thing the toggle ever controlled was whether a
                    // half-folded Duo showed a deck. Removing it means laptop mode is
                    // simply how a folded Duo behaves, which is what the toggle was
                    // already doing in practice.
                    DuoLaptopSplit(
                        display: { messageList },
                        deck: {
                            DuoLaptopDeck(
                                text: messageTextBinding,
                                onSend: { sendMessage() },
                                pointer: $laptopPointer,
                                pointerVisible: $laptopPointerVisible,
                                onTap: { scrollToBottom() }
                            )
                        },
                        // The deck being present is not the same as it being in use: it
                        // lives in the tree at zero height so a fold never rebuilds the
                        // view tree. Only suppress the inline composer while the deck is
                        // actually showing, or an unfolded Duo loses its input field.
                        onPoseChange: { engaged in
                            laptopDeckEngaged = engaged
                        }
                    )
                    .duoLaptopKeyboardCommands(
                        onSend: { sendMessage() },
                        onEscape: { laptopPointerVisible = false },
                        onScrollUp: { scrollToTop() },
                        onScrollDown: { scrollToBottom() }
                    )
                }
                // Build 128.50: queue status bar - shows held/queued state and
                // a Hold/Release toggle so queued messages don't silently fire
                // after the active turn (Electron parity).
                if chatStore.queuedCountForCurrentConversation > 0 || chatStore.isQueueHeld {
                    queueStatusBar
                        // The banner is drawn exactly when a queue exists, which is the
                        // one moment a stalled queue is visible. Ask the store to
                        // advance it: a real running turn makes this a no-op, and
                        // nothing running means the message the operator is staring at
                        // finally goes. Without it the only recovery was leaving the
                        // chat and coming back, because nothing else retried the chain.
                        .task(id: chatStore.queuedCountForCurrentConversation) {
                            guard chatStore.queuedCountForCurrentConversation > 0 else { return }
                            await chatStore.drainQueueIfIdle()
                        }
                }
                if chatStore.activeSubagentCount > 0 {
                    subagentWaitBar
                }
                if harnessMonitor.runningCount > 0 {
                    harnessMonitorBar
                }
                // Build 128.78: in TUI mode the terminal view owns input - the iOS
                // composer is hidden entirely.
                if settingsStore.settings.chatDisplayMode == .rich {
                    // Build 316: laptop mode, opt-in.
                    //
                    // 312 removed this and the crash persisted; 315 fixed the crash by
                    // removing ViewThatFits from the toolbar. So this was never the
                    // cause - it was blamed for thirty builds on correlation.
                    //
                    // It is behind a setting defaulting OFF so it can be tried on
                    // hardware without risking another cycle: if the fold is stable with
                    // it on, it can become the default.
                    // Build 317: laptop mode does NOT wrap the composer.
                    //
                    // 316 wrapped only this composer, and DuoLaptopSplit measures its
                    // own content to find the fold. A composer is 60-120pt tall, while
                    // `isLaptopPose` requires 200pt on both halves - so the feature was
                    // mathematically incapable of ever engaging, which is exactly the
                    // reported "no difference with the toggle on or off".
                    //
                    // It wraps the whole chat surface instead, at `body`, where the
                    // measured pane really is the display.
                    // With the deck active the composer lives there instead, so the
                    // inline one is not drawn twice.
                    if !laptopDeckEngaged {
                        composerField
                    }
                } // end rich-mode ChatInputBar gate (Build 128.78)

                // Build 128.76: clarify card. When the agent parks the turn
                // on a clarify question, show an answerable card above the
                // composer instead of letting the turn hang for the full
                // clarify_timeout. Rendered in BOTH rich and terminal modes.
                if let pending = chatStore.pendingClarify {
                    ClarifyCardView(
                        clarify: pending,
                        onSubmit: { answer in
                            chatStore.submitClarifyAnswer(answer)
                        },
                        onDismiss: {
                            chatStore.pendingClarify = nil
                        }
                    )
                }

                // Build 118: frosted chat-switch overlay. Shown while the
                // target conversation loads from the host so switching chats
                // never looks like a frozen old thread.
                // Build 305: never let the switch overlay outlive a suspension.
                //
                // `switchToSession` sets this flag and clears it in a `defer`. A
                // `defer` does not run when the process is suspended and killed
                // mid-await, so backgrounding during a conversation switch could
                // leave the flag true across a relaunch - and the overlay renders
                // forever, with a material background and the `KallistiSeal` asset.
                // The backgrounding crash report is exactly that: repeated
                // `CUICatalog imageWithName` -> `NSCache objectForKey` lookups under
                // seven nested `AG::Graph::UpdateStack::update`, 18.40s of CPU.
                //
                // A switch cannot still be in flight on a fresh foreground: the
                // fetch died with the process. Clearing it here makes that state
                // unreachable rather than merely unlikely.
                if chatStore.isSwitchingConversation, isForegroundActive {
                    chatSwitchOverlay
                }
            }
        }
        .navigationBarTitleDisplayMode(.inline)
        .toolbar { toolbarContent }
        // A picked file starts uploading immediately, so its chip can show a
        // spinner while the operator is still looking at the composer.
        .onChange(of: pendingAttachments.map(\.id)) { _, _ in
            for attachment in pendingAttachments where chatStore.uploadPhases[attachment.id] == nil {
                Task {
                    await chatStore.uploadPicked(
                        attachment,
                        conversationID: chatStore.conversation?.id
                    )
                }
            }
        }
        .toolbarBackground(.hidden, for: .navigationBar)
        }


        .confirmationDialog(
            "Clear Conversation",
            isPresented: $showClearConfirmation,
            titleVisibility: .visible
        ) {
            Button("Clear", role: .destructive) {
                Task { await performClear() }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("This will archive the current conversation and start a new session. This cannot be undone.")
        }
        // Build 274: ONE sheet, chosen by identity.
        //
        // Seven stacked `.sheet(isPresented:)` modifiers used to live here. They
        // collide - SwiftUI keeps one presentation host per modifier chain - and
        // a dropped presentation only returned when the view was rebuilt, which
        // is exactly the "rotate to make the model picker appear" report. An
        // item-driven sheet has no sibling to contend with.
        // Build 275: the ONE status popover, anchored at the screen root.
        // Build 279: the status bubble rides this one sheet, so there is no
        // root-anchored popover to misplace its content at regular width.
        .sheet(item: $activeChatSheet) { sheet in
            switch sheet {
            case .approvals:
                ErisApprovalsSheet()
            case .attachments:
                // Build 31: adaptive picker; the sheet owns its own detents.
                AttachmentPickerSheet { result in
                    handleAttachmentResult(result)
                }
            case .modelPicker:
                HeraldSelectorSheet(initialTab: heraldHubInitialTab)
                    .environment(modelStore)
                    .environment(chatStore)
                    .environment(profileStore)
                    .environment(hostStore)
                    .presentationDetents([.large, .medium])
                    .presentationDragIndicator(.visible)
            case .queue:
                QueueManagerSheet(
                    queued: chatStore.queuedMessagesForCurrentConversation,
                    onEdit: { id, newText in chatStore.editQueuedMessage(id, newText: newText) },
                    onDelete: { id in chatStore.removeQueuedItem(id) }
                )
                .presentationDetents([.medium, .large])
                .presentationDragIndicator(.visible)
            case .subagents:
                SubagentPreviewSheet(onDismiss: { activeChatSheet = nil })
                    .presentationDetents([.medium, .large])
            case .harnessMonitor:
                HarnessMonitorSheet(onDismiss: { activeChatSheet = nil })
                    .environment(harnessMonitor)
                    .presentationDetents([.medium, .large])
                    .presentationDragIndicator(.visible)
            case .canvas:
                CanvasView(store: canvasStore, onDismiss: { activeChatSheet = nil })
                    .presentationDetents([.medium, .large])
                    .presentationDragIndicator(.visible)
                    // Build 78: pipe live tool activities from the streaming
                    // message so the canvas Live tab stays current.
                    .onAppear {
                        if let sID = chatStore.streamingMessageID,
                           let msg = chatStore.conversation?.messages.first(where: { $0.id == sID }) {
                            canvasStore.liveToolActivities = msg.toolActivities
                        } else {
                            canvasStore.liveToolActivities = []
                        }
                    }
                    .onDisappear {
                        canvasStore.liveToolActivities = []
                        canvasStore.activeTab = .artifact
                    }
            }
        }
        // Build 78: keep canvasStore.liveToolActivities in sync with the
        // streaming message's tool activity list. When the canvas is
        // presented, changes to tool activities push through here so
        // the Live tab list stays live.
        .onChange(of: chatStore.streamingMessageID) { _, sid in
            guard activeChatSheet == .canvas else { return }
            if let sid = sid,
               let msg = chatStore.conversation?.messages.first(where: { $0.id == sid }) {
                canvasStore.liveToolActivities = msg.toolActivities
            } else {
                canvasStore.liveToolActivities = []
            }
        }
        .onChange(of: chatStore.conversation?.messages.count) { _, _ in
            guard activeChatSheet == .canvas,
                  let sid = chatStore.streamingMessageID,
                  let msg = chatStore.conversation?.messages.first(where: { $0.id == sid }) else { return }
            // Cheap re-pull on message updates; onChange(of: toolActivities)
            // would be more targeted but Message is a value type whose
            // mutations don't propagate as array-element changes.
            canvasStore.liveToolActivities = msg.toolActivities
        }
    }

    /// Scroll anchoring: load/poll lifecycle plus scroll-ownership onChange handlers,
    /// extracted from `body` so the SwiftUI type-checker stays under its
    /// complexity ceiling. Build 103 added a conversation-identity onChange that
    /// pushed the monolithic body expression past "unable to type-check in
    /// reasonable time" — moving the whole anchor group here splits the expression.
    /// Height of the active window scene.
    ///
    /// Not a child's height: this is the one measurement that cannot be affected
    /// by what the chat renders inside it, which is what makes it safe to feed
    /// back into the transcript. `UIScreen` is wrong on a foldable because the
    /// screen is both panels while the active scene may be one.
    static var activeSceneHeight: CGFloat {
        UIApplication.shared.connectedScenes
            .compactMap { $0 as? UIWindowScene }
            .first { $0.activationState == .foregroundActive }?
            .coordinateSpace.bounds.height
            ?? UIApplication.shared.connectedScenes
                .compactMap { $0 as? UIWindowScene }
                .first?.coordinateSpace.bounds.height
            ?? 0
    }

    private func scrollAnchored<Content: View>(@ViewBuilder _ content: () -> Content) -> some View {
        content()
            .task {
                chatStore.setPollingEnabled(true)
                async let hostRefresh: Void = hostStore.refresh()
                async let conversationLoad: Void = chatStore.loadConversationIfNeeded()
                chatStore.startProgressMirror()
                chatStore.startSubagentWatch()
                // Build 124: when the thread is already cached (typical on
                // appear), loadConversationIfNeeded no-ops and the user sees
                // whatever the last fetch returned — stale if another device
                // advanced the thread while this view was not on screen.
                // One quiet refresh catches the thread up and surfaces the
                // "N new messages" pill when rows landed that this device
                // never rendered.
                async let catchUp: Void = chatStore.performForegroundCatchUp()
                // The active profile belongs to the connector, not the local chat
                // session cache. Refresh it whenever Chat becomes active so a
                // stale pre-pairing value such as ".hermes" is never retained in
                // the composer after the host reconnects or changes profile.
                async let profileLoad: Void = profileStore.loadProfiles(force: true)
                async let modelLoad: Void = modelStore.loadModels()
                // A switch is made in a chat, so it belongs to that chat. The
                // daemon records the model per conversation and the picker reads
                // it from there; without this the global moved and the chat's own
                // record did not, which is how the chip and the turn disagreed.
                modelStore.onModelSwitched = { model in
                    chatStore.noteModelSwitched(model)
                }
                // Build 33 WSB: reconcile the durable outbox - settle accepted
                // jobs against the relay, resubmit items whose backoff elapsed,
                // and submit queued items for this conversation.
                async let outboxRecovery: Void = chatStore.recoverOutbox()
                await conversationLoad
                // Scroll to most recent messages after loading.
                // Build 103: force so a stale isUserScrolling flag from a prior
                // conversation cannot suppress landing on the latest message.
                try? await Task.sleep(for: .milliseconds(150))
                isUserScrolling = false
                scrollToBottom(animate: false, force: true)
                _ = await (hostRefresh, profileLoad, modelLoad, outboxRecovery, catchUp)
                // A force-quit kills the app, not the turn: the host keeps
                // working and the outbox record written when the job was
                // accepted is still there, with the row and the socket both
                // gone. Now that the transcript and the outbox are restored,
                // reattach to that turn once so its answer lands here instead
                // of only on a later visit.
                await chatStore.reattachRestoredTurnIfNeeded()
            }
            // Build 305: clear a conversation switch that died with the process.
            //
            // `switchToSession` sets `isSwitchingConversation` and clears it in a
            // `defer`. A `defer` does not run when the process is suspended and
            // killed mid-await, so backgrounding during a switch left the flag set
            // across a relaunch. The shield overlay then renders forever - a
            // material background plus the `KallistiSeal` asset - which is exactly
            // the backgrounding crash report: repeated
            // `CUICatalog imageWithName` -> `NSCache objectForKey` lookups under
            // seven nested `AG::Graph::UpdateStack::update`, 18.40s of CPU.
            .onChange(of: scenePhase, initial: true) { _, phase in
                isForegroundActive = (phase == .active)
                if phase == .active, chatStore.isSwitchingConversation {
                    // Nothing can still be loading: the fetch that set this flag
                    // ended when the process was suspended.
                    chatStore.isSwitchingConversation = false
                    chatStore.switchStatus = nil
                }
            }
            .task {
                while !Task.isCancelled {
                    try? await Task.sleep(for: .seconds(10))
                    guard !Task.isCancelled else { break }
                    await hostStore.refresh()
                }
            }
            .task {
                // The harness banner only exists while something is running, so
                // the count has to be polled even before the sheet is opened.
                // The sheet joins this same loop while it is on screen.
                harnessMonitor.startListPolling(
                    daemon: .current(
                        settingsStore: settingsStore,
                        pairingStore: pairingStore,
                        sessionStore: sessionStore
                    ),
                    for: .chat
                )
            }
            .onDisappear {
                chatStore.setPollingEnabled(false)
                harnessMonitor.stopListPolling(for: .chat)
            }
            .onChange(of: chatStore.conversation?.id.uuidString ?? "") { _, _ in
                // Build 103: entering a different thread must clear scroll ownership
                // and land on the latest message, not inherit a stale "user scrolled
                // up" flag from the previous conversation.
                isUserScrolling = false
                isNearBottom = true
                scrollToBottom(animate: false, force: true)
            }
            .onChange(of: chatStore.conversation?.messages.count ?? 0) {
                guard chatStore.streamingMessageID == nil else { return }
                scrollToBottom()
            }
            .onChange(of: streamingContentLength) {
                // Keep the view anchored to the bottom as streaming content grows.
                // Without this, the ScrollView drifts — the message count is stable
                // during streaming so the count observer above skips.
                // Uses the same throttled scrollToBottom path (not a raw scrollTo)
                // so the 500ms throttle and user-scroll deferral apply.
                guard chatStore.streamingMessageID != nil else { return }
                lastKnownContentLength = streamingContentLength
                scrollToBottom()
            }
            // Build 31: the 300ms polling timer was removed.  The content-length
            // onChange observer above is sufficient for text-streaming scroll; late
            // tool cards, image layout, and thought disclosure invalidate geometry
            // naturally through SwiftUI's layout cycle, and the debounced
            // scrollToBottom coalesces them into one post-layout scroll.
            .onChange(of: chatStore.pendingMessageSentAt) {
                // User sent a message — resume auto-scroll.
                // Removed the guard !isComposerFocused: this suppressed the
                // scroll when the keyboard was up during send, causing the new
                // user bubble to render below the thinking placeholder.
                isUserScrolling = false
                Task { @MainActor in
                    try? await Task.sleep(for: .milliseconds(100))
                    scrollToBottom(animate: true, force: true)
                }
            }
            .onChange(of: chatStore.streamingMessageID) { old, new in
                if old == nil && new != nil {
                    // Streaming just STARTED (thinking bubble appears below
                    // the user's message). Bring it into view immediately -
                    // the placeholder is inserted before any content grows,
                    // so streamingContentLength alone may not fire a scroll
                    // until the first delta lands.
                    isUserScrolling = false
                    Task { @MainActor in
                        try? await Task.sleep(for: .milliseconds(80))
                        scrollToBottom(animate: true, force: true)
                    }
                } else if old != nil && new == nil {
                    // Streaming just ended. Scroll to the last stable (non-streaming)
                    // message to avoid the mutable streamingCompositeID race that
                    // caused thinking dots to render above the next sent reply.
                    isUserScrolling = false
                    userScrollTimer?.invalidate()
                    Task { @MainActor in
                        try? await Task.sleep(for: .milliseconds(150))
                        let stableTarget = chatStore.conversation?.messages
                            .last(where: { !$0.isStreaming })?.id
                            ?? chatStore.conversation?.messages.last?.id
                        if let lastID = stableTarget {
                            scrollProxy?.scrollTo(lastID, anchor: .bottom)
                        }
                    }
                }
            }
    }

    // MARK: - Wallpaper

    /// Dimming applied between the wallpaper and the chat content for legibility.
    /// `.default` renders as a near-flat system background already, so it's left
    /// unscrimmed; every other style (gradients, textures, solid tint, custom photo)
    /// gets a theme-aware scrim since message content has little to no opaque backing.
    private var wallpaperScrimOpacity: Double {
        switch settingsStore.settings.chatWallpaper {
        case .default:
            0
        case .custom:
            0.65
        default:
            0.35
        }
    }

    // MARK: - Toolbar

    /// The daemon holds commands until a person decides. This is the way in.
    private var approvalsButton: some View {
        Button {
            activeChatSheet = .approvals
        } label: {
            Image(systemName: "checkmark.shield")
                .font(.system(size: 15, weight: .medium))
                .foregroundStyle(Design.Colors.foreground)
        }
        .buttonStyle(.plain)
        .accessibilityLabel("Approvals")
    }


    @ToolbarContentBuilder
    private var toolbarContent: some ToolbarContent {
        // Build 282: ONE toolbar. The layout adapts inside a single
        // `ViewThatFits`; the toolbar itself is never replaced.
        //
        // 280 swapped between `iPhoneToolbarContent` and `adaptiveToolbarContent`
        // on `horizontalSizeClass` so a Duo would get the iPad bar. That is a
        // structural replacement of the entire toolbar tree, and it happens
        // *during* the rotation that changes the size class - which is the
        // freeze and the crash reported from 280/281. My own comment in 272 said
        // exactly this and then 280 did it anyway.
        //
        // The requirement it was serving is still right: a wide pane must look
        // like the iPad. So the full arrangement - profile, model, timer - lives
        // FIRST in one `ViewThatFits`, which drops to narrower arrangements as
        // room shrinks. Nothing is inserted or removed; the same subtree is
        // measured against the space it has.
        //
        // Leading and trailing slots are identical for every device, so those are
        // unconditional now too.
        if settingsStore.settings.chatDisplayMode == .rich {
            ToolbarItem(placement: .topBarLeading) {
                Button {
                    withAnimation(Design.Motion.standard) {
                        isSessionDrawerOpen.toggle()
                    }
                } label: {
                    Image(systemName: "line.3.horizontal")
                        .font(.system(size: 16, weight: .medium))
                        .foregroundStyle(Design.Colors.foreground)
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Open session drawer")
            }
        }

        if settingsStore.settings.chatDisplayMode == .rich {
            ToolbarItem(placement: .principal) {
                principalStatus
                    .contentShape(Rectangle())
                    .onTapGesture(count: 2) {
                        UIImpactFeedbackGenerator(style: .medium).impactOccurred()
                        scrollToTop()
                    }
                    .accessibilityAction(named: "Scroll to top") {
                        scrollToTop()
                    }
            }
        }

        // Build 321: one toolbar item per control, not four in one.
        //
        // All four lived in a single `.topBarTrailing` item. The bar sizes its glass per
        // ITEM, so one item holding four controls got a single capsule stretched behind
        // the whole row - which is the rounded background that appeared behind the
        // refresh control and did not line up with it - and when the row was wider than
        // the bar had room for, the last control (the settings gear) was clipped at the
        // screen edge.
        //
        // A separate item per control lets the bar size each one, keeps every control
        // inside the screen, and gives each its own glass. Settings stays reachable from
        // the tab bar, so it is not offered here on a compact width.
        ToolbarItem(placement: .topBarTrailing) { catchUpButton }
        ToolbarItem(placement: .topBarTrailing) { canvasButton }
        ToolbarItem(placement: .topBarTrailing) { approvalsButton }

    }

    /// The status area, adaptive in one place.
    ///
    /// Ordered widest-first. `ViewThatFits` renders the first alternative that
    /// fits, so a Duo with the inner display open lands on the same full
    /// arrangement an iPad does - without either toolbar being rebuilt.
    private var principalStatus: some View {
        // Build 315: chosen by available width, not by `ViewThatFits`.
        //
        // A `ViewThatFits` MEASURES every alternative on every layout pass. That is
        // the recursion in the fold report:
        //
        //   SwiftUICore 0x9cc94 <-> 0x778f4   (repeating)
        //   SwiftUICore CoreViewSetGeometry
        //
        // - SwiftUI re-entering geometry resolution while the window changes size, which
        // is why it only happens folding outside-to-inside. Settings uses no
        // `ViewThatFits` at all and has never crashed; Chat had nine.
        //
        // A width comparison picks the same arrangement without measuring anything.
        Group {
            if horizontalSizeClass == .regular {
                HStack(spacing: Design.Spacing.sm) {
                    profileChip
                    modelStatusChip
                    sessionTimerChip
                }
            } else {
                compactStatusControl
            }
        }
    }

    // iPhone: hamburger on leading; bounded status chip as principal; Canvas on trailing

    /// Width-adaptive toolbar for iPad/Mac.
    /// When the chat column is wide enough, shows the full profile/model/timer
    /// arrangement. Under width pressure, collapses to the compact status chip
    /// so SwiftUI never synthesizes a `…` overflow menu.

    /// Canvas action button — shared across all toolbar compositions.
    ///
    /// While children are working the same button carries their count, and a
    /// count that opens an empty canvas is a lie: it opens the subagent list
    /// instead. Canvas keeps its own door the moment there is nothing to show
    /// there.
    private var canvasButton: some View {
        Button {
            if chatStore.activeSubagentCount > 0 {
                activeChatSheet = .subagents
            } else {
                activeChatSheet = .canvas
            }
        } label: {
            Image(systemName: "rectangle.on.rectangle")
                .font(.system(size: 16, weight: .medium))
                .foregroundStyle(canvasStore.activeArtifact != nil
                    ? Design.Brand.accent
                    : Design.Colors.secondaryForeground)
        }
        .buttonStyle(.plain)
        .overlay(alignment: .topTrailing) {
            if chatStore.activeSubagentCount > 0 {
                Text("\(min(chatStore.activeSubagentCount, 99))")
                    .font(.system(size: 9, weight: .bold, design: .rounded))
                    .foregroundStyle(Design.Colors.background)
                    .frame(minWidth: 14, minHeight: 14)
                    .padding(1)
                    .background(Circle().fill(Design.Brand.accent))
                    .offset(x: 7, y: -7)
                    .accessibilityLabel("\(chatStore.activeSubagentCount) subagents running")
            }
        }
        .accessibilityLabel(chatStore.activeSubagentCount > 0 ? "Show subagents" : "Open canvas")
    }

    /// Build 128.1: visible catch-up affordance. Pull-to-refresh exists
    /// (.refreshable) but is undiscoverable until you scroll to the very
    /// top; this button gives the same performForegroundCatchUp path a
    /// one-tap surface in the toolbar. Spins while a refresh is in flight.
    private var catchUpButton: some View {
        Button {
            UIImpactFeedbackGenerator(style: .light).impactOccurred()
            Task {
                guard !isCatchingUp else { return }
                isCatchingUp = true
                await chatStore.performForegroundCatchUp()
                isCatchingUp = false
            }
        } label: {
            if isCatchingUp {
                ProgressView()
                    .controlSize(.small)
                    .frame(width: Design.Size.iconSmall, height: Design.Size.iconSmall)
            } else {
                Image(systemName: "arrow.clockwise")
                    .font(.system(size: Design.Size.iconSmall, weight: .medium))
                    .foregroundStyle(Design.Colors.secondaryForeground)
            }
        }
        .buttonStyle(.plain)
        // Build 320: no fixed frame.
        //
        // This declared a 40x40 square inside a toolbar item, and the system draws its
        // own glass capsule behind a toolbar control. Two shapes were laid out over each
        // other and did not coincide, which is the stray rounded background appearing
        // behind the refresh control, offset from it.
        //
        // A bare icon lets the toolbar own the control's size and its glass, so there is
        // one shape instead of two. The touch target is still the icon's own generous
        // toolbar hit area, which is what every other item in this bar uses.
        .accessibilityLabel("Catch up to latest messages")
    }

    /// Compact status control for iPhone principal toolbar slot.
    /// Shows connection dot + compact model name + context ring. Opens context popover on tap.
    /// Tapping the connection dot shows infra details.
    /// Width-bounded to prevent system overflow ellipsis.
    private var compactStatusControl: some View {
        HStack(spacing: 4) {
            // Connection dot — visual status indicator only.
            // Full infrastructure details are in Settings → Infrastructure.
            Circle()
                .fill(connectionIndicatorColor)
                .frame(width: 6, height: 6)

            // Model name + context ring with tap handler for context popover
            Button {
                // Build 281: the SAME popover the wide chip opens.
                //
                // This opened a medium sheet, and in the adaptive bar
                // `ViewThatFits` falls through to this compact chip whenever the
                // wide arrangements do not fit - which is what a Duo does. So the
                // Duo got a half-screen sheet rising from the bottom while the
                // iPad got a popover under the chip. One bubble, two different
                // presentations, depending on which chip won the fit.
                //
                // There is one status surface, so there is one presentation. The
                // anchor lives on the compact chip as well as the wide one.
                showCompactContextPopover.toggle()
            } label: {
                HStack(spacing: 4) {
                    if let model = displayedModelName {
                        Text(compactModelName(ModelNamePretty.prettyName(model)))
                            .font(.system(size: 12, weight: .medium, design: .monospaced))
                            .foregroundStyle(Design.Colors.foreground)
                            .lineLimit(1)
                            // Build 56: layoutPriority(1) so the model name
                            // never collapses to zero width in tight toolbar
                            // slots. The context ring has a fixed 16pt frame
                            // and is incompressible, so SwiftUI was shrinking
                            // the Text to nothing first - the iPad pill
                            // rendered as a bare green dot even though the
                            // model name was loaded (the iPhone principal
                            // slot had enough width, the iPad leading slot
                            // didn't).
                            .layoutPriority(1)
                    } else if modelStore.isLoading {
                        Text("Model…")
                            .font(.system(size: 12, weight: .medium, design: .monospaced))
                            .foregroundStyle(Design.Colors.secondaryForeground)
                            .lineLimit(1)
                            .layoutPriority(1)
                    } else {
                        // Never render an unlabeled status capsule on iPad.
                        // It looked like a toggle in compact split-view widths
                        // and concealed both the failure and the way to retry.
                        Text(modelStore.isError ? "Model unavailable" : "Model")
                            .font(.system(size: 12, weight: .medium, design: .monospaced))
                            .foregroundStyle(Design.Colors.secondaryForeground)
                            .lineLimit(1)
                            .layoutPriority(1)
                    }

                    contextRing(progress: contextProgress)
                }
            }
            .buttonStyle(.plain)
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 4)
        .background(Capsule().fill(Design.Colors.surface))
        .overlay(Capsule().stroke(Design.Colors.border, lineWidth: 1))
        // Build 281: the compact chip's own anchor, so this presents the bubble
        // exactly as the wide chip does instead of a bottom sheet.
        .popover(isPresented: $showCompactContextPopover) {
            contextPopoverContent
                .presentationCompactAdaptation(.popover)
        }
        .accessibilityLabel("Model and connection status")
    }



    @State private var heraldHubInitialTab: HeraldSelectorSheet.Tab = .models

    /// `ModelStore.activeModel` is the authoritative source once populated —
    /// it's set from the `POST /v1/model` response after a direct switch, so
    /// preferring it here means the chip updates the moment a switch
    /// succeeds instead of waiting for the next command-catalog refresh.
    /// What the model chip shows.
    ///
    /// The order matters, and it used to be wrong. `ModelStore.activeModel` is a
    /// PROCESS-GLOBAL: it holds whichever model was picked last, in any chat. So
    /// picking MiniMax in chat B and walking back to chat A showed MiniMax on A's
    /// chip while A's turns kept running on A's own recorded model - the chip lied
    /// about the thing the footer was about to report truthfully.
    ///
    /// The daemon records a model per conversation and returns it on the
    /// transcript, so the open chat is the authority when it has an answer. The
    /// globals are the fallback for a chat that has never run a turn, where
    /// "what would the next turn use" is the only true answer.
    private var displayedModelName: String? {
        // Build 53: an EMPTY model name (not nil) must fall through to the
        // fallback labels, otherwise the iPad pill renders just the context
        // ring with no text - a bare circle that hides both the model and
        // the failure state. Treat blank/whitespace as "no model".
        let raw = ErisHeraldClient.nonEmpty(chatStore.conversation?.model)
            ?? modelStore.activeModel?.name
            ?? chatStore.activeModelName
            ?? hostStore.currentHost?.heraldModel
        guard let raw, !raw.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return nil }
        return raw
    }

    private var effectiveContextWindow: Int? {
        modelStore.activeModel?.contextWindow ?? chatStore.resolvedContextWindow(fallbackModelName: displayedModelName)
    }

    private var currentContextTokens: Int? {
        chatStore.currentContextTokens
    }

    /// Build 128.76: skill names surfaced for the TUI landing Skills panel.
    /// Pulls from ProfileStore's active profiles (the connector's /v1/profiles
    /// path reports real skillCount); falls back to nothing when profiles
    /// haven't loaded so the panel renders its loading hint.
    private var skillNames: [String] {
        profileStore.profiles.map { $0.name }
    }

    /// Combined content length of the streaming placeholder message.
    /// Observed to keep the scroll anchored during streaming (message count
    /// doesn't change, but content grows continuously).
    private var streamingContentLength: Int {
        guard let sid = chatStore.streamingMessageID,
              let msg = chatStore.conversation?.messages.first(where: { $0.id == sid })
        else { return 0 }
        return msg.content.count + msg.reasoning.count
    }

    /// Context usage as 0.0–1.0. Uses the relay-reported percentage when
    /// available (authored by the model itself via its real context window),
    /// falling back to a locally-computed estimate only when the relay has
    /// not yet delivered usage data.
    private var contextProgress: Double {
        // Authoritative: the relay reports context from the model's actual window
        if let percent = chatStore.conversation?.contextPercent {
            return percent / 100.0
        }
        // Fallback: local estimate from prompt tokens / inferred window
        guard let usedTokens = currentContextTokens,
              let maxCtx = effectiveContextWindow, maxCtx > 0
        else { return 0 }
        return min(Double(usedTokens) / Double(maxCtx), 1.0)
    }

    // MARK: - Profile chip

    private var profileChip: some View {
        Group {
            if !profileStore.profiles.isEmpty {
                Button {
                    heraldHubInitialTab = .profiles
                    activeChatSheet = .modelPicker
                } label: {
                    HStack(spacing: 4) {
                        Image(systemName: "brain.head.profile")
                        Text(profileStore.displayProfileName)
                            .font(.caption)
                    }
                    .padding(.horizontal, 8)
                    .padding(.vertical, 4)
                    .background(.ultraThinMaterial, in: Capsule())
                }
            }
        }
    }

    // MARK: - Session timer chip

    private var sessionTimerChip: some View {
        Group {
            if let firstMessage = chatStore.conversation?.messages.first {
                let startTime = firstMessage.timestamp
                TimelineView(.periodic(from: .now, by: 30)) { context in
                    let elapsed = context.date.timeIntervalSince(startTime)
                    if elapsed >= 0 {
                        Text(formatSessionDuration(elapsed))
                            .font(.system(size: 11, weight: .medium, design: .monospaced))
                            .foregroundStyle(Design.Colors.tertiaryForeground)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 3)
                            .background(Capsule().fill(Design.Colors.surface))
                    }
                }
            }
        }
    }

    private func formatSessionDuration(_ interval: TimeInterval) -> String {
        let totalSeconds = Int(max(interval, 0))
        let minutes = totalSeconds / 60
        let seconds = totalSeconds % 60
        if minutes == 0 { return "\(seconds)s" }
        if minutes < 60 { return "\(minutes)m" }
        let hours = minutes / 60
        let remaining = minutes % 60
        return remaining == 0 ? "\(hours)h" : "\(hours)h \(remaining)m"
    }

    // MARK: - Compact chip: 🟢 model-name [ring%]

    /// The label the pill falls back to.
    ///
    /// Build 282: `displayedModelName.map { prettyName($0) } ?? "Model"` is not
    /// enough. `map` on an EMPTY string returns an empty string, so the `??`
    /// never fires and the pill renders no text at all - the same visible defect
    /// as the missing pill, from a different cause. Emptiness is checked, not
    /// just nil.
    private var pillLabel: String {
        guard let model = displayedModelName, !model.isEmpty else { return "Model" }
        let pretty = ModelNamePretty.prettyName(model)
        return pretty.isEmpty ? "Model" : pretty
    }

    private var modelStatusChip: some View {
        HStack(spacing: Design.Spacing.xs) {
            // Connection dot — visual status indicator only.
            // Full infrastructure details are in Settings → Infrastructure.
            Circle()
                .fill(connectionIndicatorColor)
                .frame(width: 6, height: 6)

            // Model name + context ring with tap handler for context popover
            Button {
                showWideContextPopover.toggle()
            } label: {
                HStack(spacing: Design.Spacing.xs) {
                    if let model = displayedModelName {
                        // Build 277: one Text, not a ViewThatFits.
                        //
                        // This was a `ViewThatFits` with two alternatives and no
                        // fallback. When neither alternative fit the space the
                        // toolbar actually offered, it rendered NOTHING - a
                        // zero-width pill - while the connection dot and context
                        // ring either side still laid out. Screenshots 13 seconds
                        // apart in one session show exactly that: the top bar
                        // reading `round 4/50  2:54` with no model, then
                        // `DeepSeek V4.1 Fl...  2:54` with it.
                        //
                        // A single `Text` with truncation cannot do that. It
                        // shrinks to `minimumScaleFactor` and then truncates, so
                        // the pill always has content and always has width. The
                        // pretty name is used, and truncation already produces the
                        // compact form when there is less room.
                        HStack(spacing: 4) {
                            chipModelText(ModelNamePretty.prettyName(model))
                            if modelStore.isLoading {
                                ProgressView()
                                    .controlSize(.mini)
                            }
                        }
                    } else if modelStore.isLoading {
                        // Build 30: the wide chip must never go blank during
                        // a catalog refresh.  Show a label with spinner so
                        // the iPad pill always has human-readable content.
                        HStack(spacing: 4) {
                            Text("Loading…")
                                .font(.system(size: 12, weight: .medium, design: .monospaced))
                                .foregroundStyle(Design.Colors.secondaryForeground)
                            ProgressView()
                                .controlSize(.mini)
                        }
                    } else if modelStore.isError {
                        HStack(spacing: 4) {
                            Image(systemName: "exclamationmark.triangle")
                                .font(.system(size: 10))
                                .foregroundStyle(Design.Colors.secondaryForeground)
                            Text("Model unavailable")
                                .font(.system(size: 12, weight: .medium, design: .monospaced))
                                .foregroundStyle(Design.Colors.secondaryForeground)
                        }
                    } else {
                        Text("No model")
                            .font(.system(size: 12, weight: .medium, design: .monospaced))
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    }

                    contextRing(progress: contextProgress)
                }
            }
            .buttonStyle(.plain)
        }
        .padding(.horizontal, Design.Spacing.sm)
        .padding(.vertical, 6)
        .background(
            Capsule().fill(Design.Colors.surface)
        )
        .overlay(
            Capsule().stroke(Design.Colors.border, lineWidth: 1)
        )
        .fixedSize(horizontal: true, vertical: false)
        // Build 280: anchored on the chip, the way the iPad does it.
        //
        // This is what makes the iPad's bubble look right: the popover has a
        // source view, so it draws under the chip that owns it. 275 moved it to
        // the screen root and 279 turned it into a sheet - both chased a
        // missing-anchor symptom instead of keeping the anchor that was there.
        .popover(isPresented: $showWideContextPopover) {
            contextPopoverContent
                .presentationCompactAdaptation(.popover)
        }
    }

    private func chipModelText(_ model: String) -> some View {
        Text(model)
            .font(.system(size: 12, weight: .medium, design: .monospaced))
            .foregroundStyle(Design.Colors.foreground)
            .lineLimit(1)
            .truncationMode(.tail)
            .minimumScaleFactor(0.8)
            .layoutPriority(1)
    }

    private func contextRing(progress: Double) -> some View {
        ZStack {
            Circle()
                .stroke(Design.Colors.divider, lineWidth: 2.5)
            Circle()
                .trim(from: 0, to: max(progress, 0.001))
                .stroke(contextColor(progress), style: StrokeStyle(lineWidth: 2.5, lineCap: .round))
                .rotationEffect(.degrees(-90))
        }
        .frame(width: 16, height: 16)
    }

    // MARK: - Popover: Context Window X of Y (%)

    /// Where compaction stands, and the option to run it now.
    ///
    /// Compaction was previously invisible: the window filled, history was trimmed, and
    /// the only record was an audit row written afterwards. These figures come from the
    /// daemon's own planner - the same one a turn uses - so the countdown cannot promise
    /// a compaction the turn will not perform.
    @ViewBuilder
    private var compactionSection: some View {
        if let status = chatStore.conversation?.compaction {
            VStack(alignment: .leading, spacing: Design.Spacing.xs) {
                Text("Compaction")
                    .brandEyebrow()

                if status.isHolding {
                    // The breaker is refusing. Say so plainly: a countdown that ignored
                    // this would tick down to nothing.
                    Label {
                        Text(status.heldReason == "thrashing"
                            ? "Paused after summaries that did not shrink the window"
                            : "Paused while the summariser cools down")
                            .font(Design.Typography.caption)
                    } icon: {
                        Image(systemName: "pause.circle")
                    }
                    .foregroundStyle(Design.Colors.secondaryForeground)
                } else if let used = status.usedPercent, let trigger = status.triggerPercent {
                    Text(used >= trigger
                        ? "Past the \(trigger)% trigger. The next turn summarises."
                        : "\(trigger - used)% until the window triggers a summary.")
                        .font(Design.Typography.caption)
                        .foregroundStyle(Design.Colors.secondaryForeground)
                } else {
                    Text("The next turn carries \(status.keep ?? 0) settled messages.")
                        .font(Design.Typography.caption)
                        .foregroundStyle(Design.Colors.secondaryForeground)
                }

                if let covered = status.covered, covered > 0 {
                    Text("A summary already covers \(covered) earlier messages.")
                        .font(Design.Typography.caption)
                        .foregroundStyle(Design.Colors.secondaryForeground)
                }
                if status.over == true {
                    Text("This conversation is past the window even at its smallest size.")
                        .font(Design.Typography.caption)
                        .foregroundStyle(Design.Colors.warning)
                }

                Button {
                    Task { await compressNow() }
                } label: {
                    HStack(spacing: Design.Spacing.xs) {
                        if isCompressing {
                            ProgressView().controlSize(.small)
                        } else {
                            Image(systemName: "arrow.down.right.and.arrow.up.left")
                        }
                        Text(isCompressing ? "Summarising..." : "Compress now")
                    }
                    .font(Design.Typography.callout)
                }
                .buttonStyle(.plain)
                .disabled(isCompressing || status.isHolding)

                if let notice = compressionNotice {
                    Text(notice)
                        .font(Design.Typography.caption)
                        .foregroundStyle(Design.Colors.secondaryForeground)
                }
            }
        }
    }

    /// Ask the daemon to summarise now.
    ///
    /// The trigger is a share of the model's window, so on a large-window model a normal
    /// conversation may never reach it. This is the only way to trade verbatim history
    /// for a summary early, which is why it is an explicit action rather than a setting.
    @MainActor
    private func compressNow() async {
        guard let id = chatStore.conversation?.id, !isCompressing else { return }
        isCompressing = true
        compressionNotice = nil
        defer { isCompressing = false }
        do {
            let result = try await chatStore.compressConversation(id: id)
            if result.ok {
                // The store already re-read the conversation, so the status block now
                // reflects the summary that exists.
                compressionNotice = result.covered.map { "Summarised \($0) earlier messages." }
            } else {
                // Every refusal names a reason. Showing "nothing happened" would be the
                // least useful answer this action could give.
                compressionNotice = result.message
                    ?? (result.reason == "nothing" ? "Nothing to summarise yet." : "Compression did not run.")
            }
        } catch {
            compressionNotice = error.localizedDescription
        }
    }

    private var contextPopoverContent: some View {
        VStack(alignment: .leading, spacing: Design.Spacing.md) {
            HStack(spacing: Design.Spacing.xs) {
                Circle()
                    .fill(connectionIndicatorColor)
                    .frame(width: 7, height: 7)

                if modelStore.isLoading {
                    ProgressView()
                        .controlSize(.small)
                    Text("Loading models...")
                        .font(Design.Typography.callout)
                        .foregroundStyle(Design.Colors.secondaryForeground)
                } else if let model = displayedModelName {
                    // Build 278: a plain Text, not a MarqueeText.
                    //
                    // `MarqueeText` is built on a `GeometryReader`, and a
                    // GeometryReader has NO intrinsic size - it fills whatever it
                    // is offered. Inside a popover, whose width is itself
                    // proposed from the content, that is circular: the popover
                    // sized to the reader, the reader filled the popover. What
                    // rendered was a very wide, mostly empty bubble with the
                    // glyphs smeared across it - reported as "a small fucked up
                    // bubble", and measured at 1381x152 px of sparse content for a
                    // name that is 24 characters long.
                    //
                    // A model name in a popover does not need to scroll. The
                    // marquee belongs in a fixed-width toolbar slot, where it has
                    // a defined container to scroll inside.
                    Text(ModelNamePretty.prettyName(model))
                        .font(.system(.subheadline, design: .monospaced, weight: .semibold))
                        .foregroundStyle(Design.Colors.foreground)
                        .lineLimit(2)
                        .multilineTextAlignment(.leading)
                        .fixedSize(horizontal: false, vertical: true)
                } else if modelStore.isError {
                    VStack(alignment: .leading, spacing: Design.Spacing.xs) {
                        Text(modelStore.errorMessage ?? "Failed to load models")
                            .font(Design.Typography.callout)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                        Button {
                            Task { await modelStore.loadModels(force: true) }
                        } label: {
                            Label("Retry", systemImage: "arrow.clockwise")
                                .font(Design.Typography.callout)
                        }
                    }
                } else {
                    Text("Model unavailable")
                        .font(Design.Typography.callout)
                        .foregroundStyle(Design.Colors.secondaryForeground)
                }
            }

            if let maxCtx = effectiveContextWindow, maxCtx > 0 {
                let total = formatTokenCount(maxCtx)

                VStack(alignment: .leading, spacing: Design.Spacing.xs) {
                    Text("Context Window")
                        .brandEyebrow()

                    if let usedTokens = currentContextTokens {
                        let progress = min(Double(usedTokens) / Double(maxCtx), 1.0)
                        let used = formatTokenCount(usedTokens)

                        HStack(alignment: .lastTextBaseline, spacing: 4) {
                            Text(used)
                                .font(.system(size: 24, weight: .semibold, design: .monospaced))
                                .foregroundStyle(Design.Colors.foreground)
                            Text("/")
                                .font(.system(size: 18, weight: .medium, design: .monospaced))
                                .foregroundStyle(Design.Colors.secondaryForeground)
                            Text(total)
                                .font(.system(size: 18, weight: .medium, design: .monospaced))
                                .foregroundStyle(Design.Colors.secondaryForeground)
                        }

                        HStack(spacing: Design.Spacing.sm) {
                            Capsule()
                                .fill(Design.Colors.surface)
                                .overlay(alignment: .leading) {
                                    GeometryReader { proxy in
                                        Capsule()
                                            .fill(contextColor(progress))
                                            .frame(width: max(proxy.size.width * progress, 3))
                                    }
                                }
                                .frame(height: 8)

                            Text("\(Int(progress * 100))%")
                                .font(.system(.caption, design: .monospaced, weight: .semibold))
                                .foregroundStyle(Design.Colors.secondaryForeground)
                        }

                        Text("\(max(maxCtx - usedTokens, 0).formatted()) prompt tokens remaining")
                            .font(Design.Typography.caption)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    } else {
                        Text(total)
                            .font(.system(size: 24, weight: .semibold, design: .monospaced))
                            .foregroundStyle(Design.Colors.foreground)

                        Text("Total window available now. Usage appears after the first Kallisti response.")
                            .font(Design.Typography.caption)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    }
                }
            } else {
                Text("Context window unavailable for the active model.")
                    .font(Design.Typography.caption)
                    .foregroundStyle(Design.Colors.secondaryForeground)
            }

            Divider()

            compactionSection

            Divider()

            Button {
                // Build 275: close BOTH popovers (only one can be open, but the
                // flag is not the presenter's identity) and present the sheet on
                // the next runloop turn.
                //
                // There used to be a 350 ms sleep here to "let the popover finish
                // dismissing". That is a race, not a fix: presenting while a
                // presentation is still in flight is silently dropped by UIKit,
                // and the sleep only made it unlikely. Rotation rebuilt the view
                // and re-attempted, which is why rotating appeared to work. A
                // runloop hop after the state change lets SwiftUI commit the
                // dismissal first, with no arbitrary delay.
                // Build 280: this button lives inside the WIDE chip's popover,
                // so that is what has to close before the picker sheet opens.
                showWideContextPopover = false
                showCompactContextPopover = false
                Task { @MainActor in
                    await Task.yield()
                    heraldHubInitialTab = .models
                    activeChatSheet = .modelPicker
                }
            } label: {
                HStack {
                    Image(systemName: "arrow.triangle.2.circlepath")
                        .font(.system(size: 13, weight: .medium))
                    Text("Switch Model")
                        .font(Design.Typography.callout)
                    Spacer()
                    Image(systemName: "chevron.right")
                        .font(.system(size: 12, weight: .semibold))
                        .foregroundStyle(Design.Colors.secondaryForeground)
                }
                .foregroundStyle(Design.Brand.accent)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
        }
        // Build 279: width fixed, height capped - and NOT `fixedSize`.
        //
        // 278 added `fixedSize(vertical: true)` here to stop the bubble growing.
        // That made it worse: forcing the intrinsic height makes the popover lay
        // out at full content height, which in a popover detent renders as an
        // oversized bubble rather than a compact one. Screenshots after 278 showed
        // the popover's own copy - "Total window available now. Usage appears
        // after..." - smeared across the top bar.
        //
        // A max height bounds the bubble without overruling the popover's own
        // sizing, which is what was fighting the layout.
        .frame(width: 280, alignment: .leading)
        .frame(maxHeight: 420)
        .padding(.horizontal, Design.Spacing.lg)
        .padding(.vertical, Design.Spacing.lg)
    }


    private func contextColor(_ progress: Double) -> Color {
        if progress > 0.85 { return Design.Colors.danger }
        if progress > 0.65 { return Design.Colors.warning }
        return Design.Brand.primary
    }

    private func formatTokenCount(_ count: Int) -> String {
        if count >= 1_000_000 {
            return compactDecimal(Double(count) / 1_000_000, suffix: "M")
        } else if count >= 1_000 {
            return compactDecimal(Double(count) / 1_000, suffix: "K")
        }
        return "\(count)"
    }

    private func compactModelName(_ model: String) -> String {
        // Build 301: a SINGLE budget, not one that follows the pane.
        //
        // 272 read `horizontalSizeClass` here. That is an environment dependency
        // on the whole `ChatScreen` body, so a fold invalidated the entire screen -
        // transcript included - just to decide how many characters a label keeps.
        // The crash reports show the consequence in every build: 9-13s of CPU in
        // `willAnimateRotation -> layoutIfNeeded -> setFrame`, with the cost scaling
        // with how much the body renders.
        //
        // A label does not need to reflow with the pane. The shorter budget is used
        // everywhere now, so this function has no environment dependency at all and
        // a fold cannot reach the transcript through it.
        let limit = 12
        guard model.count > limit else { return model }
        return String(model.prefix(limit)) + "…"
    }

    private func compactDecimal(_ value: Double, suffix: String) -> String {
        let rounded = (value * 10).rounded() / 10
        if rounded == floor(rounded) {
            return "\(Int(rounded))\(suffix)"
        }
        return String(format: "%.1f%@", rounded, suffix)
    }

    private var connectionIndicatorColor: Color {
        Self.connectionIndicatorColor(
            status: chatStore.connectionStatus,
            modelsReady: !modelStore.isLoading && modelStore.activeModel != nil,
            streamStalled: chatStore.stallSnapshot != nil
                || chatStore.streamingPhase == .stalled
                || chatStore.streamingPhase == .reconnecting
        )
    }

    private var connectionStatusLabel: String {
        if chatStore.connectionStatus == .connected,
           modelStore.isLoading || modelStore.activeModel == nil {
            return "Loading models"
        }
        // Build 116: never claim plain "Connected" while the model stream is
        // stalled or reconnecting - the banner and the pill must agree, or
        // the green dot + "Stream stalled" pair reads as a contradiction.
        if chatStore.connectionStatus == .connected,
           chatStore.stallSnapshot != nil
            || chatStore.streamingPhase == .stalled
            || chatStore.streamingPhase == .reconnecting {
            return "Stream stalled"
        }
        return chatStore.connectionStatus.displayLabel
    }

    nonisolated static func connectionIndicatorColor(
        status: ConnectionStatus,
        modelsReady: Bool,
        streamStalled: Bool = false
    ) -> Color {
        if status == .connected, !modelsReady {
            return .yellow
        }
        // Build 116: a stalled/reconnecting stream is not "fully operational".
        // Show warning yellow so the dot agrees with the stall banner instead
        // of a confident green next to "Stream stalled".
        if status == .connected, streamStalled {
            return .yellow
        }
        return status.dotColor
    }

    nonisolated static func shouldRedactTranscript(
        isLoading: Bool,
        messageCount: Int
    ) -> Bool {
        isLoading && messageCount == 0
    }

    /// Keep the active turn as one immutable visual tail. Server refreshes can
    /// insert persisted tool-boundary rows while the turn is still running;
    /// raw array order then makes its thought card jump through the thread.
    ///
    /// Build 128.52: order the transcript by TIMESTAMP, not raw array index.
    /// The array is the merge/insertion order, which can diverge from wall
    /// clock when a row's stream starts early but its terminal write lands
    /// late - a message stamped 7:59 PM used to render BELOW an 8:04 PM row
    /// simply because its completion arrived last (Curtis screenshot
    /// 2026-08-16 20:07). Sorting here fixes the visible order without
    /// touching the merge logic that builds the array. Stable sort: equal
    /// timestamps (same-second tool-boundary rows, optimistic user rows)
    /// keep their array-relative order.
    /// How many recent rows stay mounted.
    ///
    /// A window rather than a cap on history: older messages stay in the store and
    /// remain reachable by scrolling up, they are simply not all live in the view
    /// tree at the same time. 80 is several screens of context in either pose, which
    /// is more than a person reads before scrolling.
    nonisolated static let liveTranscriptWindow = 80

    nonisolated static func transcriptRows(
        _ messages: [Message],
        limit: Int = Self.liveTranscriptWindow
    ) -> [Message] {
        // Bound first: the repair below walks the array, and there is no reason to
        // walk history that will not be rendered.
        let messages = messages.count > limit ? Array(messages.suffix(limit)) : messages
        let active = messages.last(where: { $0.isStreaming })
        // Array order, not timestamps. Sorting here re-derived an order the merge
        // had already decided, and the two clocks differ: an optimistic row carries
        // the phone clock, a fetched row carries the daemon clock. A prompt stored
        // a few hundred milliseconds before the phone's own timestamp sorted below
        // the reply it produced, which reads as a transcript out of order.
        // Within one turn the prompt precedes the answer, and both rows carry the
        // same job id, so a misplaced pair can be repaired without guessing. Only
        // the prompt moves; everything else keeps its place.
        // Build 290: one pass, not a nested scan.
        //
        // This used `firstIndex` inside a `while` over the array, which is
        // O(n^2) in the number of messages - and it runs from the view body, so
        // every evaluation paid it. During a Duo display change the body is
        // evaluated repeatedly while the window resizes (the crash stack comes
        // from `_windowSceneGeometrySettingsDiffAction` -> rotation -> layout),
        // so a long transcript turned one resize into a layout stall.
        //
        // A single pass collects the prompts by job id first, so pairing is O(n)
        // and the result is identical: each answer claims the prompt with its own
        // job id, which is what the nested search found.
        var repaired = messages
        var promptByJob: [UUID: Int] = [:]
        promptByJob.reserveCapacity(repaired.count / 2)
        for (i, row) in repaired.enumerated() where row.sender == .user {
            if let job = row.jobID, promptByJob[job] == nil { promptByJob[job] = i }
        }
        var index = 0
        while index < repaired.count {
            let row = repaired[index]
            if row.sender != .user, let job = row.jobID, let promptIndex = promptByJob[job] {
                // Only a prompt still BELOW this answer needs moving; one already
                // moved has an index pointing at its new home, and re-moving it
                // would shuffle the thread on every evaluation.
                if promptIndex > index {
                    let prompt = repaired.remove(at: promptIndex)
                    repaired.insert(prompt, at: index)
                    index += 1
                }
                promptByJob[job] = nil
            }
            index += 1
        }
        let sorted = repaired
        // The live placeholder stays pinned at the bottom of the visible
        // transcript even though its creation timestamp is the OLDEST part of
        // the turn - it is the current activity and must not jump through the
        // thread as server refreshes insert persisted tool rows.
        guard let active else { return sorted }
        return sorted.filter { $0.id != active.id } + [active]
    }

    // MARK: - Message List

    /// Whether the transcript is replaced by a single line of text.
    ///
    /// Build 314: a DIAGNOSTIC, not a feature. Fourteen fixes have failed and the crash
    /// stack has never changed class - UIKit resizing UIView subviews under Auto Layout
    /// during `willAnimateRotation`, 9-13s against a 5s allowance. That cost is
    /// proportional to the size of the tree, so the question is whether the transcript
    /// is the whole of it.
    ///
    /// Launching with `-KallistiFlatTranscript YES` (or the environment variable of the
    /// same name) replaces the transcript with one `Text`. If the fold then succeeds,
    /// the transcript is the entire cost and the fix is to virtualise it properly. If it
    /// still crashes, the cost is elsewhere in the chat chrome and the transcript was
    /// never the target.
    static var isTranscriptFlattened: Bool {
        // Build 314: ON BY DEFAULT for one measurement build.
        //
        // A launch flag needs a console, and the diagnostic route has already cost more
        // time than the measurement is worth. This build ships with the transcript
        // replaced, so installing it and folding the Duo answers the question with no
        // extra steps: if the fold survives, the transcript is the entire cost and the
        // fix is to virtualise it. If it still crashes, the cost is elsewhere.
        //
        // Setting `-KallistiFlatTranscript NO` restores the real transcript.
        if UserDefaults.standard.bool(forKey: "KallistiFlatTranscript") { return true }
        if ProcessInfo.processInfo.environment["KallistiFlatTranscript"] == "YES" { return true }
        return ProcessInfo.processInfo.arguments.contains("-KallistiFlatTranscript")
    }

    @ViewBuilder

    /// The inline composer. Extracted so laptop mode can wrap the same view.
    private var composerField: some View {
        ChatInputBar(
                    text: messageTextBinding,
                    pendingAttachments: $pendingAttachments,
                    uploadPhases: chatStore.uploadPhases,
                    onRetryUpload: { attachment in
                        Task {
                            await chatStore.retryUpload(
                                attachment,
                                conversationID: chatStore.conversation?.id
                            )
                        }
                    },
                    // A picked file starts uploading immediately: the chip can only
                    // show a spinner while something is actually in flight.
                    onAttachmentsChanged: { picked in
                        for attachment in picked where chatStore.uploadPhases[attachment.id] == nil {
                            Task {
                                await chatStore.uploadPicked(
                                    attachment,
                                    conversationID: chatStore.conversation?.id
                                )
                            }
                        }
                    },
                    isStreaming: chatStore.isStreaming || chatStore.isServerTurnActive,
                    isFocused: $isComposerFocused,
                    onSend: sendMessage,
                    onStop: { chatStore.cancelStreaming() },
                    onQueueNext: {
                        // Build 31: enqueue a message to send after the active
                        // turn finishes.  Freeze the draft now so later edits
                        // don't change the queued text.
                        // Build 33 WSB: the queue is durable — the outbox owns
                        // the text before the composer is cleared, and the
                        // submit phase runs immediately (it no-ops while a job
                        // is active and the FIFO chain picks the item up after).
                        let frozenText = chatStore.loadDraft(for: chatStore.conversation?.id ?? UUID())
                        let frozenAttachments = pendingAttachments
                        let conversationID = chatStore.conversation?.id
                        Task {
                            guard chatStore.queueNextMessage(text: frozenText, attachments: frozenAttachments) != nil else { return }
                            if let cid = conversationID { chatStore.clearDraft(for: cid) }
                            pendingAttachments = []
                            await chatStore.submitNextEligible(for: conversationID)
                        }
                    },
                    onAttach: { activeChatSheet = .attachments },
                    onSlashCommand: handleSlashCommand,
                    onPasteImage: { image in
                        handleAttachmentResult(.image(image))
                    },
                    // Build 127: composer is read-only while the host is not
                    // online (connecting / reconnecting / unreachable). Kills
                    // the "keyboard still up and typing on the connecting
                    // screen" bug.
                    // Build 128.73: gate on the LIVE socket status, not the
                    // hostStore probe. hostInfo() can fail or go stale on its
                    // own (connector restart, refresh gap) and flip
                    // connectionState offline while the WS is genuinely up -
                    // the loading screen dismissed but the composer stayed
                    // locked, so the keyboard never came up. .connected /
                    // .degraded = socket is alive; everything else read-only.
                    isEnabled: chatStore.connectionStatus == .connected
                        || chatStore.connectionStatus == .degraded
                )
    }

    private var messageList: some View {
        // `@ViewBuilder` is required: the two branches have different concrete types,
        // and without it Swift infers `some View` from the first and rejects the second.
        _messageListContent
    }

    @ViewBuilder
    private var _messageListContent: some View {
        if Self.isTranscriptFlattened {
            // Deliberately the cheapest possible content: one Text in the same
            // ScrollView, so the surrounding chrome is identical and only the row count
            // differs between the two runs.
            ScrollView(.vertical) {
                Text("transcript flattened for measurement")
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding()
            }
        } else {
            fullMessageList
        }
    }

    private var fullMessageList: some View {
        ScrollViewReader { proxy in
            ScrollView(.vertical) {
                // Build 311: give the stack a definite width.
                //
                // A `LazyVStack` inside a vertical `ScrollView` is proposed the
                // scroll view's width, but without a constraint each row is free to
                // negotiate its own - and rows contain wrapping text, code blocks,
                // tables and images. On the narrow outer display that settled; on the
                // wide inner display there is room for every row to argue, which is
                // why the report is specific: Chat crashes only folding
                // outside-to-inside, and the inner screen goes black because no frame
                // completes.
                //
                // An explicit full-width frame makes every row lay out against one
                // known width, so there is nothing to negotiate.
                LazyVStack(spacing: Design.Spacing.md) {
                    // Top anchor for scrolling to empty state after /new, and
                    // the sentinel that asks for an older page: appearing here is
                    // what "scrolled to the top" means in a ScrollView.
                    Color.clear
                        .frame(height: 1)
                        .id("top")
                        .onAppear {
                            Task { await chatStore.loadOlderMessagesIfNeeded() }
                        }
                    if chatStore.canLoadOlder, !(chatStore.conversation?.messages.isEmpty ?? true) {
                        HStack {
                            Spacer()
                            ProgressView().controlSize(.small)
                            Spacer()
                        }
                        .padding(.vertical, 6)
                    }

                    // Build 310: render a bounded WINDOW of the transcript.
                    //
                    // This rendered every message the store held, and
                    // `loadOlderMessagesIfNeeded` keeps paging older ones in, so a
                    // long session kept hundreds of rows in one LazyVStack.
                    // LazyVStack defers *rendering* off-screen rows but SwiftUI
                    // still lays out the stack, and a window resize re-measures
                    // every row it contains. That is the cost the fold reports show:
                    // 10s of CPU resizing subviews, and exactly why Settings - which
                    // has no transcript - folds smoothly while Chat does not.
                    //
                    // Only the newest window is mounted. Scrolling to the top still
                    // pages older messages IN (the top anchor is what asks for them),
                    // so nothing is lost - it just does not all stay live at once.
                    if let messages = chatStore.conversation?.messages {
                        ForEach(Self.transcriptRows(messages, limit: Self.liveTranscriptWindow)) { message in
                            MessageBubble(
                                message: message,
                                textColorHex: settingsStore.settings.chatTextColorHex,
                                // Build 292: the pane is supplied again, but it is
                                // quantised (32pt buckets) and it is NOT part of the
                                // bubble's equality, so passing it cannot invalidate
                                // the transcript. Only `ReasoningView` reads it.
                                availableHeight: transcriptPaneHeight > 0 ? transcriptPaneHeight : nil,
                                onRetry: { failedMessage in
                                    Task { await chatStore.retryMessage(failedMessage) }
                                },
                                onStartNewSession: {
                                    Task { await performClear() }
                                },
                                onCompressNow: { failed in
                                    // Summarise, then retry the turn that overflowed. The
                                    // conversation is intact; only the prompt was too big.
                                    Task {
                                        await compressNow()
                                        await chatStore.retryMessage(failed)
                                    }
                                },
                                onDelete: { msg in
                                    chatStore.deleteMessage(msg)
                                },
                                onOpenCanvas: { msg in
                                    let sessionID = chatStore.conversation?.id.uuidString ?? "unknown"
                                    canvasStore.open(message: msg, sessionID: sessionID)
                                    activeChatSheet = .canvas
                                }
                            )
                            .equatable()
                            // A message must retain one view identity for its
                            // entire lifetime.  Keying it by content/reasoning
                            // length recreated the stream row every token, which
                            // made the thought-process view bounce around its
                            // answer as LazyVStack recalculated its layout.
                            .id(message.id)
                        }
                    }

                    if showStatusCard {
                        StatusCardView(
                            connectionLabel: connectionStatusLabel,
                            messageCount: chatStore.conversation?.messages.count ?? 0,
                            conversationID: chatStore.conversation?.id,
                            tokenUsage: chatStore.lastTokenUsage,
                            dismissAction: { showStatusCard = false }
                        )
                        .transition(.opacity)
                    }

                    // Build 31: stable bottom sentinel.  Every scrollTo targets
                    // this fixed anchor instead of a mutable message UUID — a
                    // message row that gets removed (delete/retry/placeholder settle)
                    // would turn scrollTo into a silent no-op with no recovery.
                    Color.clear
                        .frame(height: 1)
                        .id("bottom")
                }
                .frame(maxWidth: .infinity)
                .padding(.vertical, Design.Spacing.md)
            }
            .scrollDismissesKeyboard(.interactively)
            .redacted(
                reason: Self.shouldRedactTranscript(
                    isLoading: chatStore.isLoading,
                    messageCount: chatStore.conversation?.messages.count ?? 0
                ) ? .placeholder : []
            )
            .onTapGesture {
                isComposerFocused = false
            }
            .simultaneousGesture(
                // Build 31: user-initiated drag pauses auto-follow.  The
                // geometry handler below resets isUserScrolling when the user
                // manually scrolls back to the bottom or taps Jump to Latest.
                // No timer — the pause lasts until the user explicitly returns.
                DragGesture(minimumDistance: 16)
                    .onChanged { _ in
                        isUserScrolling = true
                    }
            )
            .onAppear { scrollProxy = proxy }
            // Build 265: measure the transcript pane itself. This is what the
            // large reasoning viewport sizes against instead of `UIScreen`, so on
            // a Duo it follows the fold and the outer display.
            // Build 291: quantise, and do not feed this back into the children.
            //
            // `transcriptPaneHeight` is measured from this ScrollView and was then
            // handed to every `MessageBubble`, so a resize changed the children,
            // which changed the scroll content, which fired this callback again.
            // The crash stack shows the consequence directly:
            //
            //   _UIViewAdditiveAnimationAction runActionForKey
            //   UniqueAnimationKeyForLayer -> CALayer setFrame
            //     -> _UITAMICAdaptorView layoutSubviews
            //       -> willAnimateRotationToInterfaceOrientation
            //
            // - an implicit animation allocated for every frame change, at a
            // sustained 41% CPU. Rounding to 32pt means sub-pixel churn cannot
            // re-trigger it, and the write is skipped when nothing changed.
            // Build 293: measure the WINDOW, not the scroll view.
            //
            // The stack shows a repeating two-frame cycle inside one SwiftUI core
            // view (`0x778f4` <-> `0x9cc94`) leading into `CoreViewSetGeometry`,
            // which is SwiftUI re-entering geometry resolution. The cause was
            // structural: `transcriptPaneHeight` came from this ScrollView's own
            // height and was then passed into the bubbles inside it. Changing the
            // bubbles changes the scroll content, which changes this view's
            // height, which fires the measurement again. Quantising to 32pt only
            // slowed the cycle down; a value that feeds its own measurement cannot
            // be made safe by rounding.
            //
            // A window's size cannot depend on a child's content height, so
            // measuring it here breaks the cycle outright. The transcript fills
            // the window minus chrome, which is what the reasoning viewport needs
            // and what a Duo fold changes.
            .onGeometryChange(for: Int.self) { _ in
                Int(Self.activeSceneHeight / 32)
            } action: { newBucket in
                let newHeight = CGFloat(newBucket) * 32
                guard abs(newHeight - transcriptPaneHeight) >= 32 else { return }
                transcriptPaneHeight = newHeight
            }
            .onScrollGeometryChange(for: Bool.self) { geometry in
                // Consider "near bottom" when the visible rect's bottom edge
                // is within 44pt of the content's bottom edge.
                let bottomY = geometry.contentOffset.y + geometry.visibleRect.size.height
                let contentBottom = geometry.contentSize.height + geometry.contentInsets.bottom
                return bottomY >= contentBottom - 44
            } action: { _, nearBottom in
                // Build 295: do not write on the resize's own geometry echoes.
                //
                // This fires whenever the scroll geometry changes, and a window
                // resize changes `contentSize`/`visibleRect` continuously. Each
                // write invalidates the view that owns the "Jump to Latest" arrow,
                // and the crash stack shows the result:
                //
                //   _UIViewAdditiveAnimationAction runActionForKey
                //   UniqueAnimationKeyForLayer -> CALayer setFrame
                //     -> willAnimateRotationToInterfaceOrientation
                //
                // - an implicit animation allocated per frame, 11.37s of CPU. A
                // value that has not changed must not be written back.
                guard isNearBottom != nearBottom else { return }
                isNearBottom = nearBottom
                // Build 124: reaching the bottom by any means means the user
                // has seen the latest content — clear the catch-up count so
                // the pill does not linger.
                // Build 295: only touch the store when it would actually change.
                // Writing 0 over 0 on every geometry echo invalidated the pill
                // during the resize for no reason.
                if nearBottom, chatStore.pendingNewMessageCount != 0 {
                    chatStore.pendingNewMessageCount = 0
                }
                // Once user manually scrolls to the bottom, resume auto-scroll
                if nearBottom && isUserScrolling {
                    isUserScrolling = false
                }
            }
            .overlay(alignment: .bottom) {
                // Build 124: cross-device catch-up pill. When a foreground
                // refresh or server-turn watch finds rows this device never
                // rendered (thread advanced on the desktop/iPad while this
                // phone was backgrounded or scrolled away), show "N new
                // messages" above the input bar instead of the plain arrow.
                // Tap jumps to latest and clears the count.
                if chatStore.pendingNewMessageCount > 0 && !isNearBottom {
                    Button {
                        isUserScrolling = false
                        chatStore.pendingNewMessageCount = 0
                        scrollToBottom(animate: false, force: true)
                    } label: {
                        HStack(spacing: 6) {
                            Image(systemName: "arrow.down")
                                .font(.system(size: 12, weight: .semibold))
                            Text(chatStore.pendingNewMessageCount == 1
                                 ? "1 new message"
                                 : "\(chatStore.pendingNewMessageCount) new messages")
                                .font(.system(size: 13, weight: .semibold))
                        }
                        .foregroundStyle(Design.Colors.foreground)
                        .padding(.horizontal, Design.Spacing.md)
                        .padding(.vertical, 8)
                        .background(
                            Capsule()
                                .fill(Design.Colors.surface)
                                .shadow(color: .black.opacity(0.25), radius: 6, y: 2)
                        )
                    }
                    .buttonStyle(.plain)
                    .padding(.bottom, Design.Spacing.sm)
                    .transition(.scale.combined(with: .opacity))
                } else if showScrollArrow {
                    // Jump-to-bottom arrow — visible only when actually scrolled up,
                    // not on incidental drags. Centered above the input bar.
                    Button {
                        isUserScrolling = false
                        scrollToBottom(animate: false, force: true)
                    } label: {
                        Image(systemName: "arrow.down.circle.fill")
                            .font(.system(size: 32))
                            .foregroundStyle(Design.Brand.accent)
                            .background(Circle().fill(Design.Colors.surface).shadow(radius: 4))
                    }
                    .buttonStyle(.plain)
                    .padding(.bottom, Design.Spacing.sm)
                    .transition(.scale.combined(with: .opacity))
                }
            }
            .animation(Design.Motion.standard, value: chatStore.pendingNewMessageCount)
            .animation(Design.Motion.standard, value: showScrollArrow)
            .scrollBounceBehavior(.basedOnSize)
            .refreshable {
                // Build 127.1: pull-to-catch-up. Drag down from the top of the
                // transcript to force a cross-device refresh (same path as the
                // foreground catch-up). Surfaces new rows and the "N new messages"
                // pill when another device advanced the thread.
                await chatStore.performForegroundCatchUp()
            }
        }
    }

    private var connectionBanner: some View {
        HStack(alignment: .center, spacing: Design.Spacing.sm) {
            Image(systemName: connectionBannerIcon)
                .foregroundStyle(connectionIndicatorColor)

            VStack(alignment: .leading, spacing: Design.Spacing.xxxs) {
                Text(connectionBannerTitle)
                    .font(Design.Typography.callout)
                    .foregroundStyle(Design.Colors.foreground)
                Text(connectionBannerMessage)
                    .font(Design.Typography.caption)
                    .foregroundStyle(Design.Colors.secondaryForeground)
            }

            Spacer()

            Button(connectionBannerActionLabel) {
                connectionBannerAction()
            }
            .font(Design.Typography.caption)
            .foregroundStyle(Design.Brand.accent)
        }
        .padding(.horizontal, Design.Spacing.md)
        .padding(.vertical, Design.Spacing.sm)
        .background(Design.Colors.surface)
        .clipShape(RoundedRectangle(cornerRadius: Design.CornerRadius.lg))
        .padding(.horizontal, Design.Spacing.md)
        .padding(.top, Design.Spacing.md)
    }

    /// Subtle streaming phase indicator — shown when the stream reconnects
    /// or stalls, so the user knows the app hasn't frozen.
    ///
    /// Build 64: the banner is a TimelineView that ticks every second off
    /// `chatStore.stallSnapshot.observedAt`, so the elapsed-seconds counter
    /// advances in real time. The snapshot is captured by the store at the
    /// moment the stall was first observed, so connection state, retry
    /// count, and last activity are honest and stable instead of a frozen
    /// string. The banner auto-clears as soon as the store's
    /// `clearStall()` runs (any text/reasoning/tool delta, or
    /// .finished / .cancelled / .failed).
    ///
    /// `Design.Colors.tertiaryForeground` is the design token for the
    /// secondary metadata line; the warning color stays on the headline.
    /// The live round counter: `round 3/100` while a turn is running.
    private var liveRoundBar: some View {
        HStack(spacing: 6) {
            ProgressView()
                .scaleEffect(0.55)
                .tint(Design.Brand.accent)
            LiveRoundBadge(progress: chatStore.liveRound)
            Spacer(minLength: 0)
        }
        .padding(.horizontal, Design.Spacing.sm)
        .padding(.vertical, 2)
        .accessibilityIdentifier("chat.liveRound")
    }

    private var streamingPhaseBanner: some View {
        TimelineView(.periodic(from: .now, by: 1.0)) { context in
            streamingPhaseBannerBody(at: context.date)
        }
    }

    /// Body of `streamingPhaseBanner`, factored out so the TimelineView
    /// closure stays a single-expression view (avoids the Swift
    /// `@ViewBuilder` type-inference trap when local `let` bindings
    /// share a closure with `if/let/else` branches).
    @ViewBuilder
    private func streamingPhaseBannerBody(at now: Date) -> some View {
        if let bannerLine = chatStore.stallBannerLine(now: now) {
            HStack(spacing: 6) {
                if bannerLine.isWatchdogStall {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .font(.system(size: 10))
                        .foregroundStyle(Design.Colors.warning)
                } else {
                    // Transport-level reconnect (snapshot captured from
                    // .reconnecting, not the no-progress watchdog).
                    ProgressView()
                        .scaleEffect(0.6)
                        .tint(Design.Colors.warning)
                }
                VStack(alignment: .leading, spacing: 1) {
                    Text("Stream stalled - \(bannerLine.elapsedSeconds)s elapsed - attempt \(bannerLine.attemptNumber)")
                        .font(Design.Typography.caption)
                        .foregroundStyle(Design.Colors.warning)
                        .lineLimit(1)
                    HStack(spacing: 4) {
                        Image(systemName: "antenna.radiowaves.left.and.right")
                            .font(.system(size: 9))
                            .foregroundStyle(Design.Colors.tertiaryForeground)
                        Text(bannerLine.connection.displayLabel)
                            .font(.system(size: 10, design: .monospaced))
                            .foregroundStyle(Design.Colors.tertiaryForeground)
                        Text("-")
                            .font(.system(size: 10, design: .monospaced))
                            .foregroundStyle(Design.Colors.tertiaryForeground)
                        Text("last: \(bannerLine.lastActivity) (\(bannerLine.lastActivitySecondsAgo)s)")
                            .font(.system(size: 10, design: .monospaced))
                            .foregroundStyle(Design.Colors.tertiaryForeground)
                            .lineLimit(1)
                            .truncationMode(.tail)
                    }
                }
                Spacer()
            }
            .padding(.horizontal, Design.Spacing.md)
            .padding(.vertical, 4)
            .background(Design.Colors.warning.opacity(0.08))
            .accessibilityLabel("Stream stalled, \(bannerLine.elapsedSeconds) seconds elapsed, attempt \(bannerLine.attemptNumber), connection \(bannerLine.connection.displayLabel)")
        }
    }

    /// Build 33: shown while a Kallisti daemon restart is in flight. Sends are
    /// queued visibly (the composer still accepts input; ChatStore enqueues it
    /// with an explanatory system message) and the status dot reads
    /// "Restarting…".
    private var restartBanner: some View {
        HStack(spacing: 4) {
            ProgressView()
                .scaleEffect(0.6)
                .tint(Design.Colors.warning)
            Text("The daemon is restarting — your message will send when it's back.")
                .font(Design.Typography.caption)
                .foregroundStyle(Design.Colors.warning)
            Spacer()
        }
        .padding(.horizontal, Design.Spacing.md)
        .padding(.vertical, 4)
        .background(Design.Colors.warning.opacity(0.08))
    }

    // Build 128.50: queue status bar (Electron parity). Shows how many
    // messages are queued behind the active turn and whether they're HELD
    // (won't auto-fire) or will drain automatically when the turn ends.
    /// Live subagent status: the count while they work, and the daemon's
    /// check-in countdown once the parent turn is parked on them.
    private var subagentWaitBar: some View {
        HStack(spacing: Design.Spacing.sm) {
            ProgressView()
                .controlSize(.small)
                .tint(Design.Brand.accent)
            let count = chatStore.activeSubagentCount
            Text(count == 1 ? "1 subagent running" : "\(count) subagents running")
                .font(Design.Typography.caption)
                .foregroundStyle(Design.Colors.foreground)
            Spacer()
            if let seconds = chatStore.subagentCheckinSeconds {
                let minutes = seconds / 60
                let remainder = seconds % 60
                Text(String(format: "check-in %d:%02d", minutes, remainder))
                    .font(.system(.caption2, design: .monospaced))
                    .foregroundStyle(Design.Colors.secondaryForeground)
            }
        }
        .padding(.horizontal, Design.Spacing.md)
        .padding(.vertical, Design.Spacing.xs)
        .background(Design.Colors.surface)
        .contentShape(Rectangle())
        .onTapGesture { activeChatSheet = .subagents }
        .accessibilityAddTraits(.isButton)
        .accessibilityLabel("Show subagents")
    }

    /// The daemon's own harness runs, above the composer. This is the one line
    /// that says work is in flight; the sheet it opens is the monitor. It stays
    /// out of the way entirely when nothing is running, and when the daemon has
    /// no harness monitor the count is zero so it never appears.
    private var harnessMonitorBar: some View {
        let count = harnessMonitor.runningCount
        return Button {
            activeChatSheet = .harnessMonitor
        } label: {
            HStack(spacing: Design.Spacing.sm) {
                Image(systemName: "waveform.path.ecg")
                    .font(.system(size: 13))
                    .foregroundStyle(Design.Brand.accent)
                // Build 296: say WHERE these runs are.
                //
                // The daemon's count is deliberately global - `harness_run_list`
                // documents that a harness is configured once for the host, so
                // hiding another phone's run would hide work still spending the
                // host's time. `HarnessRun` carries no conversation or session id
                // at all, so the client cannot attribute a run to a thread.
                //
                // Presenting that global number as a bare "N harness runs in
                // flight" made it read as this conversation's work, which is the
                // report of a harness message leaking into an unrelated session.
                // The count is honest about its scope now instead of implying one.
                Text(count == 1
                     ? "1 harness run on this host"
                     : "\(count) harness runs on this host")
                    .font(Design.Typography.caption)
                    .foregroundStyle(Design.Colors.foreground)
                    .lineLimit(1)
                Spacer(minLength: Design.Spacing.sm)
                Image(systemName: "chevron.right")
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(Design.Colors.secondaryForeground)
            }
            .padding(.horizontal, Design.Spacing.md)
            .padding(.vertical, Design.Spacing.xs)
            .background(Design.Brand.accent.opacity(0.08))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel("Show harness runs")
    }

    private var queueStatusBar: some View {
        HStack(spacing: Design.Spacing.sm) {
            Button {
                activeChatSheet = .queue
            } label: {
                HStack(spacing: Design.Spacing.sm) {
                    Image(systemName: chatStore.isQueueHeld ? "pause.circle.fill" : "list.bullet.below.rectangle")
                        .font(.system(size: 13))
                        .foregroundStyle(chatStore.isQueueHeld ? Design.Colors.warning : Design.Brand.accent)
                    Text(queueStatusText)
                        .font(Design.Typography.caption)
                        .foregroundStyle(Design.Colors.secondaryForeground)
                        .lineLimit(1)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Open queue manager")
            .accessibilityHint("View, edit, or delete queued messages")
            Spacer()
            Button {
                chatStore.setQueueHeld(!chatStore.isQueueHeld)
            } label: {
                Text(chatStore.isQueueHeld ? "Release" : "Hold")
                    .font(Design.Typography.caption.weight(.semibold))
                    .foregroundStyle(chatStore.isQueueHeld ? Design.Brand.accent : Design.Colors.warning)
                    .padding(.horizontal, Design.Spacing.sm)
                    .padding(.vertical, 3)
                    .background(
                        Capsule()
                            .fill(Design.Colors.surface)
                            .overlay(
                                Capsule()
                                    .stroke(Design.Colors.border, lineWidth: 1)
                            )
                    )
            }
            .buttonStyle(.plain)
        }
        .padding(.horizontal, Design.Spacing.md)
        .padding(.vertical, 5)
        .background(chatStore.isQueueHeld ? Design.Colors.warning.opacity(0.10) : Design.Brand.accent.opacity(0.06))
    }

    private var queueStatusText: String {
        let count = chatStore.queuedCountForCurrentConversation
        if chatStore.isQueueHeld {
            return count > 0 ? "\(count) queued message\(count == 1 ? "" : "s") held" : "Queue held"
        }
        guard count > 0 else { return "Queue ready" }
        let plural = count == 1 ? "" : "s"
        // Only promise the wait when there is something to wait for.
        //
        // This read "will send after this turn" whenever the queue was not held,
        // whether or not a turn existed. In the stuck state the operator saw a
        // promise about a turn, and no turn to stop - which reads as the app refusing
        // to send for no reason. When nothing is running the queue is not waiting on
        // anything; it is about to drain, or it is stuck, and either way the sentence
        // should not claim a turn.
        //
        // The phase alone is not evidence of a turn: after a stall it stays
        // non-idle with no stream behind it, and the banner then promised a wait
        // on a turn the app had already given up on. Ask what is actually
        // running: a live stream, or a server turn the watch has surfaced.
        if chatStore.isStreaming || chatStore.isServerTurnActive {
            return "\(count) queued message\(plural) - will send after this turn"
        }
        return "\(count) queued message\(plural) ready to send"
    }

    // D4: contextWarningBanner removed — was driven by fabricated percentage.

    private var connectionBannerIcon: String {
        switch hostStore.connectionState {
        case .online:
            return "desktopcomputer"
        case .offline:
            return "desktopcomputer.trianglebadge.exclamationmark"
        case .unreachable:
            return "wifi.exclamationmark"
        case .notConnected:
            return "desktopcomputer"
        }
    }

    private var connectionBannerTitle: String {
        switch hostStore.connectionState {
        case .online:
            return "daemon online"
        case .offline:
            return "daemon offline"
        case .unreachable:
            switch settingsStore.settings.relayConfiguration.connectionMode {
            case .tailscale:
                return "Daemon unreachable"
            case .selfHostedRelay:
                return "Daemon address unreachable"
            }
        case .notConnected:
            return "No daemon connected"
        }
    }

    private var connectionBannerMessage: String {
        switch hostStore.connectionState {
        case .online:
            return "Your daemon is connected."
        case .offline:
            return settingsStore.settings.relayConfiguration.connectionMode.hostOfflineMessage
        case .unreachable:
            return hostStore.lastErrorMessage ?? settingsStore.settings.relayConfiguration.connectionMode.defaultOfflineMessage
        case .notConnected:
            return settingsStore.settings.relayConfiguration.connectionMode.notConnectedMessage
        }
    }

    private var connectionBannerActionLabel: String {
        switch hostStore.connectionState {
        case .online, .offline, .notConnected:
            return "Settings"
        case .unreachable:
            return settingsStore.settings.relayConfiguration.connectionMode.unreachableActionLabel
        }
    }

    private func connectionBannerAction() {
        switch hostStore.connectionState {
        case .unreachable:
            let mode = settingsStore.settings.relayConfiguration.connectionMode
            if let deepLink = mode.unreachableActionDeepLink,
               UIApplication.shared.canOpenURL(deepLink) {
                UIApplication.shared.open(deepLink)
            } else {
                Task {
                    await container.nativeGatewayClient?.resetConnection()
                    await hostStore.refresh()
                }
            }
        case .online, .offline, .notConnected:
            router.presentSheet(.settings)
        }
    }

    // MARK: - Actions

    private func sendMessage() {
        let content = chatStore.loadDraft(for: chatStore.conversation?.id ?? UUID()).trimmingCharacters(in: .whitespacesAndNewlines)
        let attachments = pendingAttachments
        guard !content.isEmpty || !attachments.isEmpty else { return }

        // Mode-aware pre-flight: when the relay is confirmed unreachable the
        // request would just fail. Each connection mode needs different guidance
        // (retry managed vs. reopen Tailscale vs. check a self-hosted URL), so
        // short-circuit the send and surface the right next step.
        if refuseSendIfUnreachable() {
            return
        }

        // Build 33 WSB: two-phase send. Freeze the draft now; the composer is
        // cleared only after Phase 1 (durable enqueue) returns — from that
        // point the on-disk outbox owns the text, so a force-quit at any
        // later moment cannot lose it.
        let clientMessageID = UUID()
        let conversationID = chatStore.conversation?.id

        isComposerFocused = false

        if settingsStore.settings.hapticFeedbackEnabled {
            HapticEngine.messageSent()
        }

        Task {
            if content.hasPrefix("/") && attachments.isEmpty {
                await dispatchTypedSlashCommand(content)
                return
            }

            // Phase 1: durable enqueue (synchronous in practice — no network).
            // The optimistic user row appears in the transcript immediately;
            // the outbox manifest is persisted before this returns.
            let record = await chatStore.enqueueMessage(
                content,
                attachments: attachments,
                clientMessageID: clientMessageID
            )
            guard record != nil else {
                // Rejected (empty/duplicate/over-limit) — keep the draft so
                // the user can see why nothing was sent.
                return
            }

            // Now safe to clear — the outbox has it.
            if let cid = conversationID { chatStore.clearDraft(for: cid) }
            // The chips stay until their bytes are in, so each file can show its
            // own spinner and its own failure. They are cleared by the watcher
            // below, or after a bounded wait so a dead upload cannot pin them.
            let sending = pendingAttachments
            Task { @MainActor in
                for _ in 0..<120 {
                    let settled = sending.allSatisfy { id in
                        switch chatStore.uploadPhases[id.id] {
                        case .uploaded, .failed: return true
                        default: return false
                        }
                    }
                    if settled { break }
                    try? await Task.sleep(for: .milliseconds(250))
                }
                let done = Set(sending.map(\.id))
                pendingAttachments.removeAll { done.contains($0.id) }
            }

            // Phase 2: submit (async; may queue behind an active job and
            // chain through the FIFO outbox).
            await chatStore.submitNextEligible(for: conversationID)
        }
    }

    // MARK: - TUI input (Build 128.78)

    /// Send path for the terminal prompt line. Mirrors sendMessage() but takes
    /// the text directly instead of reading the composer draft - the TUI owns
    /// its own input field. Slash commands route through the same dispatcher
    /// so /new, /clear, /title etc work identically in both modes.
    private func sendTerminalText(_ raw: String) {
        let content = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !content.isEmpty else { return }
        if refuseSendIfUnreachable() {
            return
        }
        let conversationID = chatStore.conversation?.id
        Task {
            if content.hasPrefix("/") {
                await dispatchTypedSlashCommand(content)
                return
            }
            let record = await chatStore.enqueueMessage(content, attachments: [])
            guard record != nil else { return }
            await chatStore.submitNextEligible(for: conversationID)
        }
    }

    @discardableResult
    private func refuseSendIfUnreachable() -> Bool {
        guard hostStore.connectionState == .unreachable else { return false }
        let mode = settingsStore.settings.relayConfiguration.connectionMode
        appendSystemMessage(mode.unreachableSendBlockedMessage)
        return true
    }

    func handleAttachmentResult(_ result: AttachmentResult) {
        guard pendingAttachments.count < PendingAttachment.maxAttachmentsPerMessage else { return }
        switch result {
        case .image(let image):
            if let attachment = PendingAttachment.image(image) {
                pendingAttachments.append(attachment)
            }
        case .imageData(let data, let name):
            // The library's original bytes, uploaded exactly as picked: full size,
            // full resolution, no re-encode.
            if let attachment = PendingAttachment.imageData(data, fileName: name) {
                pendingAttachments.append(attachment)
            }
        case .file(let url):
            if let attachment = PendingAttachment.file(at: url) {
                pendingAttachments.append(attachment)
            }
        }
    }

    private func handleSlashCommand(_ command: SlashCommand, _ argument: String?) {
        // Agent pass-through: send the raw slash command text as a chat message.
        // The Herald agent processes it natively — same as Discord/Telegram.
        guard command.isLocal else {
            let outgoing: String
            if let arg = argument?.trimmingCharacters(in: .whitespacesAndNewlines), !arg.isEmpty {
                outgoing = "/\(command.name) \(arg)"
            } else {
                outgoing = "/\(command.name)"
            }
            Task { await sendSlashAsMessage(outgoing) }
            return
        }

        // Local commands dispatch synchronously in-app, so the composer is
        // consumed on tap.
        if let cid = chatStore.conversation?.id { chatStore.clearDraft(for: cid) }

        switch command.name {
        case "new", "reset":
            Task { await createNewSessionAndSwitch() }
        case "clear":
            showClearConfirmation = true

        case "history":
            showConversationHistory()

        case "save":
            chatStore.exportConversationToFile()
            appendSystemMessage("Conversation saved to Documents folder.")

        case "retry":
            Task { await performRetry() }

        case "undo":
            performUndo()

        case "title":
            if let name = argument?.trimmingCharacters(in: .whitespacesAndNewlines), !name.isEmpty {
                chatStore.setConversationTitle(name)
                appendSystemMessage("Session title set: \(name)")
            } else {
                let current = chatStore.conversation?.title ?? "Kallisti"
                let id = chatStore.conversation.map { String($0.id.uuidString.prefix(8)) } ?? "—"
                appendSystemMessage("Session ID: \(id)…\nTitle: \(current)\nUsage: /title <your session title>")
            }

        default:
            break
        }
    }

    /// Sends a slash command as a regular chat message to the Herald agent.
    /// Clears the composer only after the send is accepted, so a draft refused
    /// for unreachability stays editable for retry.
    private func sendSlashAsMessage(_ text: String) async {
        if refuseSendIfUnreachable() { return }
        if let cid = chatStore.conversation?.id { chatStore.clearDraft(for: cid) }
        await chatStore.sendMessage(text, attachments: [])
        scrollToBottom()
    }

    private func dispatchTypedSlashCommand(_ text: String) async {
        let raw = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard raw.hasPrefix("/") else {
            await chatStore.sendMessage(raw, attachments: [])
            return
        }

        let body = String(raw.dropFirst())
        let parts = body.split(separator: " ", maxSplits: 1, omittingEmptySubsequences: true)
        guard let first = parts.first else { return }

        let commandName = String(first).lowercased()
        let argument = parts.count > 1 ? String(parts[1]) : nil
        let localCommand = (chatStore.commandCatalog + SlashCommand.localCommands)
            .first { $0.name == commandName && $0.suggestedArgument == nil && $0.isLocal }

        if let localCommand {
            handleSlashCommand(localCommand, argument)
        } else {
            await sendSlashAsMessage(raw)
        }
    }

    // D5: performCompress() deleted — compress command removed from catalogs.

    /// Creates a new session on the server and switches to it, replacing the
    /// current conversation. This is the correct "new chat" path — unlike
    /// `performClear()` which clears the current conversation in-place (and
    /// can race with relay state), this creates a fresh session with its own
    /// immutable UUID via `POST /sessions`.
    private func createNewSessionAndSwitch() async {
        showStatusCard = false
        // Cancel any in-flight streaming before switching sessions.
        // Without this, the new chat inherits the old session's streaming
        // state (activeStreams, streamingTask) and shows a stop button
        // for a chat that doesn't belong to it.
        // Build 128.50: creating a new chat must NOT interrupt a server-side
        // turn running on another device - only the composer Stop tap does.
        chatStore.cancelStreaming(interruptServerTurn: false)
        await sessionListStore.createNewSession()
        // Scroll to top — new session's conversation is empty
        withAnimation(Design.Motion.standard) {
            scrollProxy?.scrollTo("top", anchor: .top)
        }
    }

    private func performClear() async {
        do {
            try await chatStore.clearConversation()
            showStatusCard = false

            // Scroll to top anchor — conversation is now empty
            withAnimation(Design.Motion.standard) {
                scrollProxy?.scrollTo("top", anchor: .top)
            }
        } catch {
            let reason: String
            if (error as? URLError)?.code == .userAuthenticationRequired
                || "\(error)".contains("401") {
                reason = "Session expired — please re-pair your device"
            } else {
                reason = error.localizedDescription
            }
            appendSystemMessage("Couldn't start a new session — \(reason)")
        }
    }

    private func performRetry() async {
        if refuseSendIfUnreachable() { return }
        guard let messages = chatStore.conversation?.messages, !messages.isEmpty else {
            appendSystemMessage("No messages to retry.")
            return
        }

        // Find the last user message
        guard let lastUserIdx = messages.lastIndex(where: { $0.sender == .user }) else {
            appendSystemMessage("No user message found to retry.")
            return
        }

        let lastUserMessage = messages[lastUserIdx]
        let lastUserContent = lastUserMessage.content
        let attachments = lastUserMessage.attachments.compactMap(PendingAttachment.restore)
        let normalizedContent: String
        if !lastUserMessage.attachments.isEmpty,
           lastUserContent.range(of: #"^\[\d+ attachment"#, options: .regularExpression) != nil {
            normalizedContent = ""
        } else {
            normalizedContent = lastUserContent
        }

        // Remove everything from the last user message onward (user msg + assistant response + tool msgs)
        chatStore.conversation?.messages.removeSubrange(lastUserIdx...)

        appendSystemMessage("Retrying: \"\(String(lastUserContent.prefix(60)))\(lastUserContent.count > 60 ? "..." : "")\"")

        // Re-send the message through the full pipeline
        await chatStore.sendMessage(normalizedContent, attachments: attachments)
        scrollToBottom()
    }

    private func performUndo() {
        guard let messages = chatStore.conversation?.messages, !messages.isEmpty else {
            appendSystemMessage("No messages to undo.")
            return
        }

        // Walk backwards to find the last user message
        guard let lastUserIdx = messages.lastIndex(where: { $0.sender == .user }) else {
            appendSystemMessage("No user message found to undo.")
            return
        }

        let removedContent = messages[lastUserIdx].content
        let removedCount = messages.count - lastUserIdx

        // Truncate history to before the last user message
        chatStore.conversation?.messages.removeSubrange(lastUserIdx...)

        let remaining = chatStore.conversation?.messages.count ?? 0
        appendSystemMessage("Undid \(removedCount) message\(removedCount == 1 ? "" : "s"). Removed: \"\(String(removedContent.prefix(60)))\(removedContent.count > 60 ? "..." : "")\"\n\(remaining) message\(remaining == 1 ? "" : "s") remaining.")
    }

    private func showConversationHistory() {
        guard let messages = chatStore.conversation?.messages, !messages.isEmpty else {
            appendSystemMessage("No conversation history yet.")
            return
        }

        let previewLimit = 200
        var lines: [String] = ["── Conversation History ──"]
        var visibleIndex = 0

        for msg in messages {
            guard msg.sender == .user || msg.sender == .herald else { continue }
            visibleIndex += 1
            let role = msg.sender == .user ? "You" : "Kallisti"
            let preview = msg.content.prefix(previewLimit)
            let suffix = msg.content.count > previewLimit ? "..." : ""
            lines.append("[\(role) #\(visibleIndex)] \(preview)\(suffix)")
        }

        lines.append("\(visibleIndex) visible message\(visibleIndex == 1 ? "" : "s"), \(messages.count) total")
        appendSystemMessage(lines.joined(separator: "\n"))
    }

    private func appendSystemMessage(_ text: String) {
        let msg = Message(sender: .system, content: text, status: .delivered)
        chatStore.conversation?.messages.append(msg)
        scrollToBottom()
    }

    private func scrollToBottom(animate: Bool = true, force: Bool = false) {
        // Build 31: always target the stable "bottom" sentinel, never a
        // mutable message UUID.  If a message row is removed (delete, retry
        // truncation, placeholder settle), a message-id scrollTo silently
        // no-ops with no recovery path.  The sentinel is always present.
        //
        // Build 78.5: streaming auto-follow only fires when the user has
        // not taken scroll ownership (isUserScrolling). The old
        // `&& isNearBottom` gate was a deadlock: when the thinking bubble
        // grows below the viewport, onScrollGeometryChange flips
        // isNearBottom=false BEFORE the scroll lands, and the guard then
        // blocks the very scroll that would restore it - the user had to
        // tap Jump to Latest every turn. isUserScrolling is the correct
        // ownership signal (set by the drag gesture); geometry state is
        // not.
        guard force || !isUserScrolling else { return }
        autoScrollTask?.cancel()
        autoScrollTask = Task { @MainActor in
            if chatStore.isStreaming {
                try? await Task.sleep(for: Self.scrollDebounceInterval)
                guard !Task.isCancelled, (force || !isUserScrolling) else { return }
            }
            // Build 103: LazyVStack realizes off-screen rows asynchronously, so a
            // single scrollTo("bottom") lands short of the true bottom while rows
            // materialize -- the "down arrow needs multiple presses" regression.
            // Re-issue the scroll a few times after short settles to converge.
            for _ in 0..<4 {
                guard !Task.isCancelled else { return }
                if animate {
                    withAnimation(Design.Motion.standard) {
                        self.scrollProxy?.scrollTo("bottom", anchor: .bottom)
                    }
                } else {
                    self.scrollProxy?.scrollTo("bottom", anchor: .bottom)
                }
                try? await Task.sleep(for: .milliseconds(70))
            }
        }
    }

    /// Build 128.1: jump to the top of the transcript (oldest messages).
    /// Wired to double-tap on the top bar. Takes scroll ownership so a
    /// streamed message doesn't yank the view back down while the user is
    /// reading history; the Jump-to-Latest arrow becomes visible to return.
    private func scrollToTop() {
        isUserScrolling = true
        autoScrollTask?.cancel()
        withAnimation(Design.Motion.standard) {
            scrollProxy?.scrollTo("top", anchor: .top)
        }
    }

    private func scrollToResponseTop(_ id: UUID) {
        // Keep the start of the assistant response in view; without this,
        // a bottom-anchored ScrollView fights the growing message and feels flickery.
        var transaction = Transaction(animation: nil)
        transaction.disablesAnimations = true
        withTransaction(transaction) {
            scrollProxy?.scrollTo(id, anchor: .top)
        }
    }

    // MARK: - Chat-Switch Overlay (Build 118)

    /// Frosted loading overlay shown while a session switch fetches the
    /// target conversation. Reuses the breathing coin + realtime status
    /// language from the launch surface so switching feels like progress,
    /// not a frozen old thread.
    private var chatSwitchOverlay: some View {
        ZStack {
            // Frosted backdrop.
            Design.Colors.background
                .opacity(0.72)
                .ignoresSafeArea()
                .background(.ultraThinMaterial)

            VStack(spacing: Design.Spacing.lg) {
                Image("KallistiSeal")
                    .resizable()
                    .scaledToFit()
                    .frame(width: 96, height: 96)
                    .scaleEffect(switchCoinBreathes ? 1.07 : 0.96)
                    .opacity(switchCoinBreathes ? 1.0 : 0.82)
                    .shadow(
                        color: Design.Brand.accent.opacity(switchCoinBreathes ? 0.45 : 0.15),
                        radius: switchCoinBreathes ? 22 : 10
                    )

                VStack(spacing: Design.Spacing.xs) {
                    Text(chatSwitchStatusText)
                        .font(Design.Typography.sectionTitle)
                        .foregroundStyle(Design.Colors.foreground)
                    if let detail = chatStore.switchStatus {
                        Text(detail)
                            .font(Design.Typography.body)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    }
                }
            }
            .padding(Design.Spacing.xl)
        }
        .onAppear {
            withAnimation(.easeInOut(duration: 2.2).repeatForever(autoreverses: true)) {
                switchCoinBreathes = true
            }
        }
        .onDisappear {
            switchCoinBreathes = false
        }
        .transition(.opacity)
        .animation(Design.Motion.quickResponse, value: chatStore.isSwitchingConversation)
    }

    /// Realtime-ish status line for the switch overlay. Reads the same store
    /// states the banners use, so it reflects actual work in flight.
    private var chatSwitchStatusText: String {
        if chatStore.isLoading {
            return "Downloading conversation"
        }
        if modelStore.isLoading {
            return "Loading models"
        }
        if hostStore.connectionState != .online {
            return "Reconnecting to host"
        }
        return "Loading messages"
    }
}



// MARK: - Queue Manager Sheet (Build 128.52)

/// Build 128.52: shows every queued-but-not-yet-submitted message in the
/// current conversation with per-item edit and delete controls.
/// - Tap the left (queue) segment of the queue status bar to open it.
/// - Edit puts the item's text into a TextEditor; Save writes it back to the
///   durable outbox record and the optimistic transcript row.
/// - Delete removes the outbox record, its staged attachments, its optimistic
///   row, and the queued transcript bubble.
struct QueueManagerSheet: View {
    let queued: [ChatOutboxRecord]
    let onEdit: (UUID, String) -> Void
    let onDelete: (UUID) -> Void

    @Environment(\.dismiss) private var dismiss
    /// clientMessageID of the item currently being edited (nil = none).
    @State private var editingID: UUID?
    @State private var editText = ""
    /// clientMessageID of the item awaiting delete confirmation.
    @State private var confirmDeleteID: UUID?

    var body: some View {
        NavigationStack {
            Group {
                if queued.isEmpty {
                    VStack(spacing: Design.Spacing.md) {
                        Image(systemName: "list.bullet.below.rectangle")
                            .font(.system(size: 34))
                            .foregroundStyle(Design.Colors.secondaryForeground)
                        Text("Nothing queued")
                            .font(Design.Typography.sectionTitle)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                        Text("Messages you queue behind the active turn show up here.")
                            .font(Design.Typography.caption)
                            .foregroundStyle(Design.Colors.tertiaryForeground)
                            .multilineTextAlignment(.center)
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                } else {
                    List {
                        if let editingID, let item = queued.first(where: { $0.clientMessageID == editingID }) {
                            Section("Edit") {
                                TextEditor(text: $editText)
                                    .frame(minHeight: 90)
                                    .padding(4)
                                    .overlay(
                                        RoundedRectangle(cornerRadius: Design.CornerRadius.sm)
                                            .stroke(Design.Colors.border, lineWidth: 1)
                                    )
                                HStack {
                                    Button("Cancel") {
                                        self.editingID = nil
                                        editText = ""
                                    }
                                    .buttonStyle(.bordered)
                                    Spacer()
                                    Button("Save") {
                                        onEdit(item.clientMessageID, editText)
                                        self.editingID = nil
                                        editText = ""
                                    }
                                    .buttonStyle(.borderedProminent)
                                    .disabled(editText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                                }
                                .font(Design.Typography.body.weight(.medium))
                            }
                        }

                        Section("Queued (\(queued.count))") {
                            ForEach(queued) { item in
                                queuedRow(item)
                            }
                        }
                    }
                    .listStyle(.insetGrouped)
                }
            }
            .navigationTitle("Queue")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { dismiss() }
                }
            }
        }
    }

    private func queuedRow(_ item: ChatOutboxRecord) -> some View {
        HStack(alignment: .top, spacing: Design.Spacing.sm) {
            VStack(alignment: .leading, spacing: 2) {
                Text(item.cleanText.isEmpty ? "[attachment\(item.attachmentRefs.count == 1 ? "" : "s")]" : item.cleanText)
                    .font(Design.Typography.body)
                    .foregroundStyle(Design.Colors.foreground)
                    .lineLimit(3)
                HStack(spacing: 4) {
                    if !item.attachmentRefs.isEmpty {
                        Image(systemName: "paperclip")
                            .font(.system(size: 9))
                            .foregroundStyle(Design.Colors.tertiaryForeground)
                    }
                    Text(item.createdAt, format: .dateTime.hour().minute())
                        .font(.system(size: 10, design: .monospaced))
                        .foregroundStyle(Design.Colors.tertiaryForeground)
                }
            }
            Spacer()
            if editingID == item.clientMessageID {
                Button {
                    self.editingID = nil
                    editText = ""
                } label: {
                    Image(systemName: "xmark.circle.fill")
                        .foregroundStyle(Design.Colors.secondaryForeground)
                }
                .buttonStyle(.plain)
            } else {
                Button {
                    editingID = item.clientMessageID
                    editText = item.cleanText
                } label: {
                    Image(systemName: "pencil.circle")
                        .font(.system(size: 18))
                        .foregroundStyle(Design.Colors.secondaryForeground)
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Edit queued message")
            }
            Button {
                if confirmDeleteID == item.clientMessageID {
                    onDelete(item.clientMessageID)
                    confirmDeleteID = nil
                    editingID = nil
                } else {
                    confirmDeleteID = item.clientMessageID
                }
            } label: {
                Image(systemName: confirmDeleteID == item.clientMessageID ? "trash.circle.fill" : "trash.circle")
                    .font(.system(size: 18))
                    .foregroundStyle(confirmDeleteID == item.clientMessageID ? Design.Colors.warning : Design.Colors.secondaryForeground)
            }
            .buttonStyle(.plain)
            .accessibilityLabel(confirmDeleteID == item.clientMessageID ? "Tap again to delete" : "Delete queued message")
        }
        .padding(.vertical, 2)
        .contentShape(Rectangle())
        .onTapGesture {
            // Tap outside the action buttons dismisses any pending delete
            // confirmation or edit without changing anything.
            confirmDeleteID = nil
        }
    }
}
