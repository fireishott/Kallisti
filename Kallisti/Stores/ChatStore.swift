import Foundation
import os
import UIKit
import UserNotifications

/// Indicates the current phase of the streaming pipeline for UI feedback.
enum StreamingPhase: Sendable {
    case idle
    case sending            // POST /messages — waiting for relay to accept
    case waitingForJob      // Job accepted, waiting for first event (connector warming up)
    case streaming          // Receiving text/reasoning/tool deltas
    case reconnecting       // Transport dropped — cursor-based resume in progress
    case stalled            // Watchdog is about to fire — showing "Waiting…"
    case restarting         // Build 33: a daemon restart is in flight
}

/// Build 128.76: a clarify question the agent parked the turn on, waiting
/// for the user to answer. Rendered as the ClarifyCard; answering sends
/// `clarify.respond` with `requestID` and unblocks the parked turn.
struct PendingClarify: Equatable, Sendable {
    let question: String
    let choices: [String]?
    let requestID: String
    let multiSelect: Bool
}

@MainActor
@Observable
final class ChatStore {
    private static let logger = Logger(subsystem: "net.fihonline.kallisti", category: "ChatStore")
    /// Closure to check user haptic preference — wired by ChatScreen
    /// to avoid ChatStore depending on SettingsStore directly.
    var hapticFeedbackEnabled: () -> Bool = { true }
    var conversation: Conversation? {
        didSet {
            // Reset auto-title guard only when switching to a different conversation,
            // not on in-place updates (merge, message appends) to the same conversation.
            if oldValue?.id != conversation?.id {
                autoTitleAttempted = false
            }
        }
    }
    var isLoading = false
    /// Build 118: true while a session switch is fetching the target
    /// conversation from the host. Drives the frosted chat-switch overlay so
    /// the user sees progress instead of a frozen old thread.
    var isSwitchingConversation = false
    /// Build 118: realtime status line for the chat-switch overlay.
    /// Phased honestly by SessionListStore.switchToSession: the network fetch
    /// first, then a media phase when the loaded conversation carries
    /// attachments (their thumbnails genuinely begin loading under the
    /// overlay). "Loading conversation...", "Downloading attachments...",
    /// "Loading images...", etc. - not a fake spinner.
    var switchStatus: String?
    /// Build 124: number of messages the server has that this device has not
    /// rendered yet, discovered during a foreground catch-up refresh or the
    /// server-turn watch. Drives the "N new messages" pill so a thread opened
    /// on another device (desktop, iPad, another iPhone) catches up without
    /// the user hunting for a refresh gesture. 0 = in sync.
    var pendingNewMessageCount = 0
    var pendingMessageSentAt: Date?
    /// Build 33 WSB: durable outbox — in-memory mirror of the on-disk manifest
    /// (Application Support/Herald/Outbox/outbox.json). Items survive
    /// conversation switches and force-quit; they are submitted FIFO per
    /// conversation, one at a time, by `submitNextEligible`.
    private(set) var outboxItems: [ChatOutboxRecord] = []
    /// Full send lifecycle phase for the active outbox job, parallel to
    /// `streamingPhase`. Owned by the immutable (conversationID,
    /// clientMessageID, attemptID) tuple so a stale phase from a superseded
    /// attempt can never clobber the active banner.
    private(set) var sendPhase: MessageSendPhase = .idle
    private(set) var sendPhaseOwner: SendPhaseOwner?
    /// Re-entrancy guard, per-conversation. submitNextEligible acquires a
    /// `SubmitLease` for the conversation before any network call; later FIFO
    /// items in the SAME conversation no-op at the guard until the active
    /// attempt releases, but other conversations may submit independently.
    /// Replaces the legacy global `submitInFlight: Bool` whose only valid
    /// invariant was "one outbox submit at a time across the whole app" —
    /// which violated "other conversations may submit independently if
    /// supported" (Build 102 marching orders §5).
    private var activeLeases: [UUID: SubmitLease] = [:]
    /// 2026-08-06: nothing in this file ever called beginBackgroundTask —
    /// confirmed by grep across the whole app target, zero hits. If the app
    /// is backgrounded (switching to another app, screen lock) at any point
    /// between acquiring a lease and releasing it, iOS can suspend the
    /// in-flight Task with no warning; it only resumes once the app is
    /// foregrounded again. From the outside this reads as an unpredictable
    /// multi-second-to-multi-minute stall with no "thinking" indicator,
    /// because the client never even reached the point of calling
    /// POST /v1/conversations/ensure — confirmed via connector access logs
    /// showing zero request activity for the conversation for 84s while
    /// unrelated background telemetry (sensor/health, hosts/current) kept
    /// flowing normally the entire time. Keyed like activeLeases.
    private var backgroundTaskIDs: [UUID: UIBackgroundTaskIdentifier] = [:]
    /// Monotonic FIFO counter persisted in the manifest.
    private var outboxNextSequence = 0
    /// Defaults to Application Support; tests inject a scratch directory so
    /// outbox state never leaks between test runs.
    private let outboxStore: OutboxManifestStore
    var lastTokenUsage: TokenUsage?
    var lastContextInfo: ContextInfo?
    /// Error context from the most recent `.failed` streaming update.
    var lastErrorCategory: String?
    var lastErrorAction: String?
    /// Live log entries for the iPad inspector panel's Logs tab.
    var logEntries: [LogEntry] = []
    /// Streaming phase for UI indicators (e.g. "Sending…", "Waiting…", "Streaming…").
    /// Updated by `runStreamingAttemptLegacy` as the job progresses through the SSE pipeline.
    var streamingPhase: StreamingPhase = .idle
    /// The round each conversation's own turn is on, as the daemon announced it.
    ///
    /// Per conversation, not one value for the app.
    ///
    /// Two fixes tried to guard a single global before this, and the operator kept
    /// seeing the ghost: "if a session is mid turn the turn counter in the top left
    /// will still show activity for whatever session that is, across every chat
    /// session". Both guards were guards on WRITES or on the render, and neither
    /// could help, because a turn running in chat A is a real round in chat A -
    /// there is no wrong write to block and no stale value to clear. The number was
    /// correct and belonged to the wrong screen.
    ///
    /// Keyed by conversation, the badge can only ever show the turn of the chat
    /// being drawn. Nothing has to be cleared for another chat's turn to disappear
    /// from view, which is what makes this the shape that cannot regress.
    private var liveRoundsByConversation: [UUID: LiveRoundProgress] = [:]

    /// The round the chat ON SCREEN is on, if that chat has a turn running.
    ///
    /// `nil`-safe by construction: a chat with no turn has no entry, so the badge
    /// is empty rather than inherited.
    var liveRound: LiveRoundProgress {
        guard let conversationID = conversation?.id else { return LiveRoundProgress() }
        return liveRoundsByConversation[conversationID] ?? LiveRoundProgress()
    }

    /// Record a conversation's round. Cleared by passing the empty value.
    private func setLiveRound(_ progress: LiveRoundProgress, for conversationID: UUID) {
        if progress.isVisible {
            liveRoundsByConversation[conversationID] = progress
        } else {
            liveRoundsByConversation.removeValue(forKey: conversationID)
        }
    }
    /// Build 128.76: pending clarify question the agent parked the turn on.
    /// When non-nil the chat shows the ClarifyCard (question + tappable
    /// choices + free-text row) above the composer. The card answers via
    /// `heraldClient.respondToClarify`, which unblocks the parked gateway
    /// turn. Cleared on .finished/.failed or conversation switch.
    var pendingClarify: PendingClarify? = nil
    private var isPollingEnabled = false
    private var pollingTask: Task<Void, Never>?
    /// Build 117: separate task watching a turn that is running SERVER-side
    /// (started from desktop, another device, or a prior foreground) when this
    /// app has no local `.sending` row and no active stream. `restartPendingPollingIfNeeded`
    /// bails on `hasPendingMessages == false`, so the thread used to sit frozen on
    /// stale content while the Live Activity (push-driven) stayed accurate. This
    /// probe + refresh loop keeps the thread live until the server reports idle.
    private var serverTurnPollTask: Task<Void, Never>?
    private var streamingTask: Task<Void, Never>?
    /// The feed resumed for a turn this device already accepted, when the app
    /// comes back to a stream whose socket iOS reaped. Held apart from
    /// `streamingTask` on purpose: the send path clears that handle when its
    /// own attempt unwinds, and a reattach that lost its handle could not be
    /// stopped without bumping the attempt generation.
    private var reattachTask: Task<Void, Never>?
    /// Identity of the current reattach task, so a task that finishes late
    /// cannot clear a newer one's handle.
    private var reattachToken: UUID?
    /// The outbox records this process has already tried to reattach, by client
    /// message id. A launch gets one attempt per record: a resumed feed that
    /// ends without a terminal frame is settled from the transcript, never
    /// reattached in a loop.
    private var launchReattachAttempted: Set<UUID> = []
    /// Build 31 (fix): monotonically-incrementing generation token.  Every new
    /// streaming attempt captures this value; every callback in the consumer task
    /// checks it before mutating global state.  A retry or cancel bumps it, so
    /// stale events from a superseded attempt cannot overwrite the active
    /// banner, placeholder, transcript, or counters.  Prior code had no such
    /// guard — a late `.reconnecting` from the old stream coordinator would set
    /// `streamingPhase = .reconnecting` while a retry/replacement was active.
    private var activeAttemptID: UUID = UUID()
    // Build 64: live stall snapshot. Set whenever the stream enters
    // .stalled or .reconnecting; read by the ChatScreen banner to render
    // honest, ticking progress (elapsed seconds, connection state, retry
    // count, last activity) instead of a frozen string. Reset to nil the
    // moment streaming progress resumes so the banner clears without a
    // polling cycle. The snapshot itself does not tick, the view does,
    // against Date.now inside a TimelineView closure.
    private(set) var stallSnapshot: StallSnapshot?
    // Build 64: human label for the most recent stream progress event
    // (text/reasoning delta, tool start, .messageSent). Read by
    // `stallSnapshot.lastActivity` so the banner can answer "what was the
    // model doing last?" without the view mapping raw stream events to
    // strings.
    private var lastActivityLabel: String = "thinking"
    private var lastActivityAt: Date = .now
    // Build 64: retry counter for the active outbox item. Increments on
    // every `markStalled`, surfaced in the banner so users see `attempt 2`
    // instead of a generic "retrying". Reset to 0 in `clearStall` so a
    // fresh attempt starts at 1.
    private(set) var activeStallRetryCount: Int = 0
    // Build 64: live-streaming progress marker. The streaming bubble can
    // render this alongside (or instead of) the stall banner so the user
    // sees "12 tokens" while the model streams. Reset to 0 at the start
    // of every new attempt.
    private(set) var streamingTokenCount: Int = 0

    /// When the live "N tokens streamed" hint was last written into the bubble.
    ///
    /// The hint used to be rewritten on every fragment, and each write assigned
    /// the whole `conversation` — an array copy plus a full transcript
    /// invalidation for a one-string change. Throttled to four a second, which
    /// is indistinguishable on screen and stops a fast turn from spending the
    /// main actor's budget on re-renders.
    private var lastLiveCounterWrite: Date = .distantPast

    // Build 64: snapshot captured when the streaming watchdog declares
    // a stall or the stream drops into .reconnecting. Read by the
    // ChatScreen banner; never written from the view layer.
    struct StallSnapshot: Equatable {
        // Date the stall was first observed. The banner ticks against
        // this so the elapsed-seconds counter advances every second.
        let observedAt: Date
        // Connection status at the moment the stall was observed. The
        // banner displays this verbatim (e.g. "Reconnecting", "Connected")
        // so users can see whether the transport is the bottleneck.
        let connection: ConnectionStatus
        // true when the stall was declared by the no-progress watchdog
        // (the model is silent); false when the relay reported a
        // transport-level reconnect. The banner uses this to choose
        // its leading icon (warning triangle vs spinner). Captured
        // as a Bool rather than a StreamingPhase case because
        // StreamingPhase is Sendable but not Equatable, and the
        // snapshot's Equatable conformance matters for the
        // TimelineView's dependency tracking.
        let isWatchdogStall: Bool
        // 1-based attempt number for the in-flight outbox item.
        let attemptNumber: Int
        // Human-readable last-activity label (e.g. "model loading",
        // "reading repo"). Frozen at the moment the stall started; the
        // banner does not try to keep it live so users can see what
        // the model was doing when the silence began.
        let lastActivity: String
        // Wall time of the last activity, for "Xs ago" relative copy.
        let lastActivityAt: Date
    }

    // Build 64: computed shape read by the ChatScreen banner. Separate
    // from StallSnapshot so the view layer never touches store internals.
    struct StallBannerLine: Equatable {
        let elapsedSeconds: Int
        let connection: ConnectionStatus
        let attemptNumber: Int
        let lastActivity: String
        let lastActivitySecondsAgo: Int
        let isWatchdogStall: Bool
    }

    // Build 64: record the most recent stream progress. Called from each
    // delta/tool/.messageSent handler in the consumer task. The label is
    // intentionally short and human; no JSON.
    private func recordStreamingActivity(label: String) {
        lastActivityLabel = label
        lastActivityAt = .now
    }

    // Build 64: enter the stall state. Captures a snapshot for the banner
    // and bumps the retry counter. Idempotent within a 2s window of the
    // same phase, so a fast loop that re-enters .stalled does not inflate
    // the counter and the user does not see "attempt 1, 2, 3..." flip
    // every second.
    func markStalled() {
        let phase = streamingPhase
        // Snapshot the source-of-truth boolean BEFORE writing any
        // new state so the snapshot's isWatchdogStall flag is honest
        // (a .reconnecting after a .stalled is a transport recovery
        // event, not a fresh watchdog declaration).
        let isWatchdogStall = (phase == .stalled)
        if let existing = stallSnapshot,
           existing.isWatchdogStall == isWatchdogStall,
           Date.now.timeIntervalSince(existing.observedAt) < 2.0 {
            return
        }
        activeStallRetryCount += 1
        let attemptNumber = outboxItems
            .first(where: { $0.clientMessageID == streamingMessageID })?.attemptCount
            ?? activeStallRetryCount
        stallSnapshot = StallSnapshot(
            observedAt: .now,
            connection: connectionStatus,
            isWatchdogStall: isWatchdogStall,
            attemptNumber: max(attemptNumber, 1),
            lastActivity: lastActivityLabel,
            lastActivityAt: lastActivityAt
        )
        Self.logger.info("markStalled isWatchdogStall=\(isWatchdogStall) attempt=\(self.activeStallRetryCount) conn=\(self.connectionStatus.displayLabel)")
    }

    // Build 64: leave the stall state. Resets snapshot, counter, and live
    // activity label so the banner hides and the next stall starts fresh.
    // Called whenever streaming progress resumes (text/reasoning delta,
    // tool activity, finish, or an explicit .cancelled / .failed).
    func clearStall() {
        guard stallSnapshot != nil else { return }
        stallSnapshot = nil
        activeStallRetryCount = 0
        lastActivityLabel = "thinking"
        lastActivityAt = .now
        streamingTokenCount = 0
    }

    // Build 64: build a human-readable one-liner describing the active
    // stall. Pure function of the snapshot so the view does not have to
    // map domain types into strings. Returns nil when the stream is
    // healthy so the view can early-exit the banner block.
    func stallBannerLine(now: Date = .now) -> StallBannerLine? {
        guard let snap = stallSnapshot else { return nil }
        let elapsed = max(0, Int(now.timeIntervalSince(snap.observedAt)))
        let activityAge = max(0, Int(now.timeIntervalSince(snap.lastActivityAt)))
        return StallBannerLine(
            elapsedSeconds: elapsed,
            // Build 109: use the LIVE connection status, not the frozen
            // snapshot. The snapshot is captured when the stall begins; if the
            // transport recovers while the model is still silent, the banner
            // kept showing "Connecting..." while the model pill already read
            // green (connected). Live status keeps the banner and the pill in
            // agreement, which is what the banner is for.
            connection: connectionStatus,
            attemptNumber: snap.attemptNumber,
            lastActivity: snap.lastActivity,
            lastActivitySecondsAgo: activityAge,
            isWatchdogStall: snap.isWatchdogStall
        )
    }

    /// Relay-assigned job ID for the active streaming attempt. Updated by the
    /// consumer when `.messageSent` arrives; read by the watchdog when it
    /// returns `.stalled(jobID)` so the polling fallback reattaches to the
    /// same Kallisti run instead of minting a second one. Reset at the start
    /// of every attempt; nil between attempts.
    private var acceptedJobID: UUID?
    private var activeStreams: [UUID: UUID] = [:]  // jobId → placeholderId
    /// Build 128.47: synthetic "Thinking..." bubble shown while a server-side
    /// turn (started on another device) is in flight. Not backed by any local
    /// stream - lives only while the server-turn watch reports running=true.
    private var serverTurnPlaceholderID: UUID?
    /// Build 128.50: the conversation the server-turn watch is scoped to.
    /// The watch loop refuses to write into any OTHER conversation (a New
    /// Chat or session switch while the remote turn is still running must
    /// never bleed the old session's content/placeholder into the new one).
    private var serverTurnWatchConversationID: UUID?
    /// Placeholders created before the gateway returns a job ID. Transcript
    /// polling can run during session provisioning, so these need explicit
    /// ownership before they can move into `activeStreams`.
    var pendingStreamPlaceholders: Set<UUID> = []
    var streamingMessageID: UUID? {
        activeStreams.values.first ?? pendingStreamPlaceholders.first
    }

    /// After `messageSent`, if no real progress (text/reasoning delta, tool
    /// activity, or finish) arrives within this window, the job is treated as
    /// silently stalled/dropped — see `runStreamingAttemptLegacy`.
    /// Mutable so tests can set it to milliseconds.
    ///
    /// Set to 300s — large models can take 30-45s to load/prefill before the
    /// first token, and tool calls like image generation run 2-4 minutes with
    /// NO streaming events (toolStarted fires once, then silence until
    /// toolCompleted). 90s was too tight: it killed live image-gen turns
    /// mid-tool, marked them stalled, and the retry loop resubmitted the SAME
    /// job — double-billing every slow image request. The gateway allows
    /// 1800s per turn and the connector 420s per job, so a 300s no-progress
    /// window still catches real dead streams while letting long tool calls
    /// finish.
    static var watchdogTimeout: Duration = .seconds(300)

    /// Timeout for turns that have not started streaming any content yet.
    /// Catches model errors, stream drops, and provider timeouts before any tokens arrive.
    static var thinkingOnlyTimeout: Duration = .seconds(60)

    /// Absolute deadline for a single streaming job from message acceptance to
    /// terminal resolution. After this duration, the polling loop forcibly
    /// resolves the placeholder to a timeout failure, even if heartbeats are
    /// still arriving. This prevents the "infinite thinking" bug where a hung
    /// upstream model keeps the job alive via heartbeats forever.
    /// Mirrors the relay's max_job_duration_seconds. Set to 600s (10 min):
    /// image-generation lanes (Nano Banana, gpt-5.4-image-2) routinely take
    /// 3-5 minutes end to end; the old 180s absolute deadline fired BEFORE the
    /// image even rendered, the client declared timeout, and the auto-retry
    /// resubmitted the generation — wasting real money per loop.
    // Build 128.52: bumped 600s -> 1200s so deep (100+ turn) sessions with
    // long tool chains (terminal pipelines, image lanes, multi-stage
    // research) are not killed mid-thought. The Kallisti daemon allows 1800s
    // per turn; 1200 leaves a 10-minute cushion on top of the 300s
    // no-progress window and still guarantees a terminal state.
    static var absoluteJobDeadline: Duration = .seconds(1200)

    /// Timestamp of the last streaming progress signal. Updated on every
    /// textDelta, reasoningDelta, toolActivity, keepalive, and messageSent.
    /// The continuous watchdog checks this to detect mid-stream stalls.
    private var streamingProgressAt: Date = .now

    /// How long a stream may be silent before a catch-up treats it as dead.
    /// Shorter than the watchdog: this is a person asking, not a timeout.
    private static let catchUpStallInterval: TimeInterval = 20

    /// Turn-complete notification dedup. Records the terminal `Message.id`
    /// for which a local notification has already been posted so a re-entry
    /// of the `.finished` handler for the same message (retry that re-emits
    /// `.finished`, late SSE replay, foreground→background round-trip that
    /// re-fires the terminal commit) does not enqueue a duplicate banner.
    /// Combined with the foreground-suppression guard, this guarantees
    /// exactly one 'Turn complete' notification per turn, in send order.
    private var lastNotifiedTerminalMessageID: UUID?

    /// Build 84 Option C-A (probe-through-phantom): last time the stall
    /// watchdog forced a real transport probe before declaring a stall.
    /// Throttled so a genuinely dead gateway is probed at most once per
    /// interval instead of spinning on every 100ms watchdog tick.
    private var lastPhantomProbeAt: Date = .distantPast

    /// Build 84 Option C-A: minimum spacing between forced socket probes
    /// from the stall watchdog. 60s keeps the probe from hammering a dead
    /// gateway while still healing a zombie socket within a minute of the
    /// stall condition first appearing (the stall timeouts themselves are
    /// 60s thinking-only / 300s streaming, so the probe fires well before
    /// the turn is abandoned).
    private static let phantomProbeInterval: TimeInterval = 60

    /// Build 84 Option C-B (keep-awake re-arm): background task that keeps
    /// the process alive while a stream is in flight. Re-armed on every
    /// streaming progress event so iOS does not suspend the process (and
    /// silently kill the WebSocket) mid-turn. Mirror of the app-level
    /// `beginGatewayKeepAwake` in AppEntry, but owned by ChatStore so the
    /// consumer event loop can extend it as progress flows.
    private var streamKeepAwakeTaskID: UIBackgroundTaskIdentifier = .invalid

    /// Build 84 Option C-B: when the current keep-awake task was armed.
    /// Re-arm is throttled to keepAwakeRearmInterval so the token/event
    /// storm (dozens per second on a fast stream) does not churn
    /// begin/endBackgroundTask on every delta.
    private var streamKeepAwakeArmedAt: Date = .distantPast

    /// Build 84 Option C-B: minimum age of the current keep-awake task
    /// before a progress event re-arms it. iOS grants ~30s of background
    /// execution per beginBackgroundTask; re-arming every 15s while
    /// progress flows keeps the window from ever expiring mid-stream.
    private static let keepAwakeRearmInterval: TimeInterval = 15

    /// Build 55: number of tool calls currently in flight. Image generation
    /// (Nano Banana, gpt-5.4-image, codex) runs 2-5 minutes with NO streaming
    /// events after toolStarted - the tool is legitimately executing
    /// server-side but emits no deltas. The stall watchdog must NOT kill a
    /// turn while a tool is in flight; only the absolute deadline applies.
    /// Incremented on toolStarted, decremented on toolCompleted /
    /// toolFailed. @MainActor so the consumer event loop and the watchdog
    /// agree on the count.
    @MainActor private var activeToolCount = 0

    /// Whether a tool is running, by any means the app can tell.
    ///
    /// The counter alone was not enough. It only moves on the live `.toolStarted`
    /// event, so a tool that was already running when the app reattached - or that
    /// the transcript showed as running after a refresh - counted as nothing, and
    /// the stall watchdog fired on a tool that was genuinely working. The banner
    /// then read "Stream stalled" beside "last tool: run_command (44s)", which is
    /// the contradiction the operator was looking at.
    ///
    /// The transcript is the other witness: a tool row the daemon has not finished
    /// is marked active there.
    @MainActor private var hasRunningTool: Bool {
        if activeToolCount > 0 { return true }
        return conversation?.messages.contains { message in
            message.toolActivities.contains { $0.isActive }
        } ?? false
    }

    /// When the app was backgrounded while a stream was in flight (if any).
    /// The watchdog pauses while the app is suspended - iOS freezes the task,
    /// no events can arrive, and counting that wall time would make every
    /// screen-lock look like a stall. On foreground we resume the session
    /// (desktop parity) and keep waiting instead of declaring "took too long".
    private var streamBackgroundedAt: Date?

    /// Set when the app went to the background with a stream in flight.
    ///
    /// `streamBackgroundedAt` cannot answer this on foreground - it is cleared
    /// by `markStreamForegrounded()` before any catch-up runs - and the clock
    /// cannot either: `recoverStalledStream` refreshes the progress stamp when
    /// the session is still running, which makes a dead feed look current. The
    /// row is the honest signal: only the turn that was live when the app left
    /// can be reattached, never a newer one. The next catch-up consumes it.
    private var streamDetachedPlaceholderID: UUID?

    /// Foreground-only elapsed time since the last progress signal. If the
    /// app was backgrounded mid-stream, suspended wall time is excluded so
    /// the watchdog only fires after real, user-visible silence.
    private var foregroundElapsedSinceLastProgress: TimeInterval {
        let wall = Date.now.timeIntervalSince(streamingProgressAt)
        guard let bg = streamBackgroundedAt else { return wall }
        // Don't pause watchdog when no tokens received yet (waitingForKallisti).
        if sendPhase == .waitingForDaemon { return wall }
        let suspended = Date.now.timeIntervalSince(bg)
        return max(0, wall - suspended)
    }

    /// Called when the app enters background while a stream may be in flight.
    /// Records the suspension start so the watchdog excludes frozen wall time
    /// and recoverStalledStream knows a resume may be needed.
    func markStreamBackgrounded() {
        // The socket the consumer is reading is reaped while the app is
        // suspended, so the row that is live here is not live on return.
        // Remember WHICH row: the catch-up reattaches that turn, or none.
        streamDetachedPlaceholderID = isStreaming ? streamingMessageID : nil
        guard streamBackgroundedAt == nil else { return }
        streamBackgroundedAt = .now
    }

    /// Called when the app returns to foreground. Clears the suspension mark;
    /// recoverStalledStream (invoked right after) decides whether to resume
    /// the parked session or let the watchdog fire.
    func markStreamForegrounded() {
        streamBackgroundedAt = nil
        // Build 242: the reattach mark is per foreground, not per process. A
        // probe that could not reach the daemon while the app was parked used to
        // spend the only attempt the record would ever get, so the turn sat
        // unattached until the app was force-quit and launched again - the
        // "nudge it a few times" behaviour. Dropping the mark here lets the
        // catch-up that runs on the same beat ask again.
        launchReattachAttempted.removeAll()
        // Build 64: clear the Lock Screen / Dynamic Island "needsAttention"
        // state set by notifyBackgroundExpiry so the user sees active
        // progress the moment they unlock the phone. No-op if the activity
        // is already on a healthy phase.
        chatLiveActivity.markStreamForegrounded()
        // Build 84 Option C-B: app is foregrounded - the process is
        // unsuspended, so the keep-awake task is no longer needed.
        endStreamKeepAwake()
    }

    // MARK: - Build 84 Option C-B: stream keep-awake re-arm

    /// Single choke point for "streaming progress just happened". Updates
    /// the watchdog clock AND re-arms the keep-awake background task so a
    /// long multi-turn task stays alive while the user backgrounds the app.
    private func noteStreamingProgress() {
        streamingProgressAt = .now
        rearmStreamKeepAwake()
    }

    /// Re-arms the background task that keeps the process alive while a
    /// stream is in flight. Called from every streaming progress event
    /// (textDelta, reasoningDelta, toolActivity, toolStarted,
    /// toolCompleted). Throttled to keepAwakeRearmInterval: iOS grants
    /// ~30s of background execution per beginBackgroundTask, so re-arming
    /// every 15s while progress flows keeps the window from expiring
    /// mid-turn - which is what silently killed the WebSocket (receive()
    /// never surfaced the error) and stranded queued turns behind a dead
    /// SSE lease during long multi-tool tasks.
    private func rearmStreamKeepAwake() {
        // Only meaningful while the app is backgrounded - in the foreground
        // the process runs unsuspended regardless.
        guard UIApplication.shared.applicationState == .background else { return }
        let now = Date.now
        guard now.timeIntervalSince(streamKeepAwakeArmedAt) >= Self.keepAwakeRearmInterval else { return }
        if streamKeepAwakeTaskID != .invalid {
            UIApplication.shared.endBackgroundTask(streamKeepAwakeTaskID)
        }
        streamKeepAwakeTaskID = UIApplication.shared.beginBackgroundTask(withName: "kallisti.stream.keepalive") {
            // Expired - iOS will suspend us. Nothing to clean up here beyond
            // invalidating the ID; the foreground/recovery paths handle
            // resumption (recoverStalledStream + resumeActiveSessionIfNeeded).
            Task { @MainActor [weak self] in
                self?.streamKeepAwakeTaskID = .invalid
            }
        }
        streamKeepAwakeArmedAt = now
    }

    private func endStreamKeepAwake() {
        guard streamKeepAwakeTaskID != .invalid else { return }
        UIApplication.shared.endBackgroundTask(streamKeepAwakeTaskID)
        streamKeepAwakeTaskID = .invalid
        streamKeepAwakeArmedAt = .distantPast
    }

    // Delta coalescing — tokens arrive faster than SwiftUI can usefully redraw.
    // Buffer deltas per-placeholder in an Array<String> (avoids O(n²) inline
    // concat) and flush onto the placeholder at ~30fps so every append triggers
    // at most one @Observable notification per frame.
    private struct DeltaBuffer {
        var chunks: [String] = []
        var bytes: Int = 0
        var flushTask: Task<Void, Never>?
    }
    private var deltaBuffers: [UUID: DeltaBuffer] = [:]
    private var reasoningBuffers: [UUID: DeltaBuffer] = [:]
    private static let deltaFlushInterval: Duration = .milliseconds(16)  // 60 fps cap
    private static let deltaFlushByteThreshold = 4_096

    /// The thinking tags, compiled once.
    ///
    /// These were written inline as `range(of:options:.regularExpression)`, which
    /// compiles the pattern on every call, and the call sits on the delta path
    /// before coalescing: a turn streaming a thousand fragments compiled and ran
    /// the pattern a thousand times on the main actor, twice, for tags that
    /// almost never appear in that fragment. That is part of why a long turn made
    /// the app feel unresponsive until something forced a redraw.
    ///
    /// Two forms: the opening tag, and the closing tag. Both tolerate the
    /// `<thinking>` spelling the models also emit.
    private static let openThinkRegex = try! NSRegularExpression(
        pattern: "<think(?:ing)?>", options: [.caseInsensitive]
    )
    private static let closeThinkRegex = try! NSRegularExpression(
        pattern: "</think(?:ing)?>", options: [.caseInsensitive]
    )

    /// The first range of `regex` inside `text`, if any.
    private static func firstRange(of regex: NSRegularExpression, in text: String) -> Range<String.Index>? {
        let full = NSRange(text.startIndex..., in: text)
        guard let match = regex.firstMatch(in: text, range: full) else { return nil }
        return Range(match.range, in: text)
    }

    /// Whether deterministic local title derivation has run for this conversation.
    private var autoTitleAttempted = false

    /// Set by `clearConversation()` to force the next `loadConversationIfNeeded()`
    /// to bypass the local cache and fetch fresh data from the relay. Prevents
    /// the /new bug where a stale cached conversation survives the clear.
    private var needsServerRefresh = false

    /// Build 26: true after a terminal completion when the active-chat
    /// projection was persisted but the server's conversation snapshot has
    /// not yet been proven to contain this terminal turn.  The next explicit
    /// refresh (chat-list tap, foreground, poll) should reconcile through
    /// mergeConversationMetadata — which preserves local attachments and
    /// content via B39 T5 guards — rather than silently replacing the local
    /// answer array.
    private var pendingServerReconciliation = false

    /// Build 30: monotonically increasing generation counter.  Every async
    /// conversation mutation (poll, foreground refresh, explicit load) must
    /// capture the current generation before the await and discard the result
    /// if the store's generation has moved past it.  This prevents a stale
    /// server snapshot (returned after the terminal row was committed) from
    /// replacing the local answer array wholesale.
    private var conversationGeneration: UInt64 = 0

    var isStreaming: Bool { streamingMessageID != nil }

    /// Build 128.50: true while the server-turn watch has surfaced a synthetic
    /// "Thinking..." bubble for a session running mid-turn on another device.
    /// Drives the drop-in Stop control in the composer without colliding with
    /// the local-stream machinery (watchdog, scroll-to-bottom, Live Activity).
    var isServerTurnActive: Bool { serverTurnPlaceholderID != nil }

    /// Build 33: set while a Kallisti daemon restart is in flight. Sends are
    /// queued visibly instead of being submitted to a dying gateway, streams
    /// are suspended, and the status indicator reports the restart.
    private(set) var restartInProgress = false

    // Build 78.7: cached connection status avoids a Swift exclusivity
    // violation (TF4 crash) when SettingsScreen reads connectionStatus
    // while updateConnectionStatus is writing via heraldClient. The
    // getter reads the client; the setter writes it.

    /// Connection status, overridden by an in-flight gateway restart: the
    /// underlying transport's status is meaningless while the gateway is
    /// being replaced, and the UI must say so instead of flapping.
    ///
    /// Reads through to the client instead of caching. The client owns the
    /// socket, so a cached copy goes stale whenever the socket changes state
    /// without the store being told (launch connect, background recovery,
    /// reconnect backoff) and the composer stays disabled on a live link.
    var connectionStatus: ConnectionStatus {
        if restartInProgress { return .restarting }
        return heraldClient.connectionStatus
    }

    func updateConnectionStatus(_ status: ConnectionStatus) {
        // Build 94: only write back when the value actually differs. Writing
        // back unconditionally re-entered the client's didSet ->
        // onConnectionStatusChanged -> handler -> updateConnectionStatus cycle
        // whenever a stale handler wrote a value the client had already moved
        // past (e.g. a late .connected write while the client is reconnecting),
        // amplifying a flapping socket into a registration storm.
        guard heraldClient.connectionStatus != status else { return }
        heraldClient.connectionStatus = status
    }

    /// Dynamic slash command catalog fetched from the connected daemon host.
    /// Includes gateway commands, installed skills, custom personalities,
    /// and hidden quick-command metadata for manual slash dispatch.
    private(set) var commandCatalog: [SlashCommand] = SlashCommand.allBuiltIn

    /// Active model name from the Herald agent config (e.g., "gpt-5.4-mini").
    private(set) var activeModelName: String?
    /// Context window size for the active model (e.g., 400000).
    private(set) var contextWindow: Int?

    var currentContextTokens: Int? {
        lastTokenUsage?.promptTokens
    }

    /// Injected by AppContainer so profile-switch detection can update the
    /// active profile name on the owning ProfileStore.
    var profileStore: ProfileStore?

    var heraldClient: any HeraldClientProtocol
    private let chatLiveActivity = LiveActivityService()
    var persistence: any AppPersistenceStoreProtocol

    /// TTS service for speaking responses during/after streaming.
    @ObservationIgnored var ttsService: (any TTSServiceProtocol)?
    /// Provides current TTS settings (enabled, voice, autoSpeak, autoSpeakDuringStreaming, appleVoiceIdentifier).
    @ObservationIgnored var ttsSettingsProvider: (@MainActor () -> (enabled: Bool, voice: String, autoSpeak: Bool, autoSpeakDuringStreaming: Bool, appleVoiceIdentifier: String))?

    /// Called when conversation content changes (new message, streaming complete).
    /// Used by AppContainer to push widget data updates.
    var onConversationChanged: (@MainActor () -> Void)?

    /// Called when the conversation title changes (server-derived or renamed).
    /// Used by SessionListStore to update sidebar immediately.
    var onTitleChanged: (@MainActor (_ conversationID: UUID, _ newTitle: String) -> Void)?

    /// Build 128.50: called when a turn finishes (stream .finished or a
    /// terminal job-status poll). Used by AppContainer to force-refresh the
    /// session list so previews, timestamps, and the in-flight blue dot stay
    /// in sync across devices immediately - not up to 30s later on the
    /// auto-refresh tick.
    var onTurnCompleted: (@MainActor () -> Void)?
    var useStreaming: Bool = false

    /// Whether this send should stream. The setting decides for a transport that
    /// has both forms; a stream-only transport streams either way, because the
    /// other form loses the live row and the finished one too.
    private var shouldStream: Bool {
        useStreaming || heraldClient.streamsOnly
    }

    /// Maximum number of log entries to keep in memory and on disk.
    private static let maxLogEntries = 500

    init(
        heraldClient: any HeraldClientProtocol,
        persistence: any AppPersistenceStoreProtocol,
        outboxBaseDirectory: URL? = nil
    ) {
        self.heraldClient = heraldClient
        self.persistence = persistence
        self.outboxStore = outboxBaseDirectory.map { OutboxManifestStore(baseDirectory: $0) }
            ?? OutboxManifestStore()
        // Restore persisted logs so the Logs tab isn't empty on launch.
        if let persisted = persistence.loadLogEntries(), !persisted.isEmpty {
            logEntries = persisted
        } else {
            logEntries = [LogEntry(level: .info, message: "Kallisti started — waiting for activity")]
        }
        // Restore the durable outbox manifest. Items are NOT submitted here —
        // recovery runs from ChatScreen appear / app foreground
        // (`recoverOutbox`), where the current conversation is known.
        let manifest = outboxStore.load()
        outboxItems = manifest.items
        outboxNextSequence = manifest.nextSequence
    }

    func loadConversationIfNeeded() async {
        // Build 70: only restore the unscoped cache when a session was
        // explicitly persisted (last active chat). When there is no persisted
        // session (fresh install, cleared state), open a fresh session like
        // the desktop app instead of resurrecting an arbitrary cached chat.
        if conversation == nil, persistence.currentSessionId != nil {
            conversation = persistence.loadConversationCache()
            // IMPORTANT: Do NOT trust cached contextPercent or latestUsage —
            // they're stale by definition (the model's context window may have
            // changed, a different model may be active, or the relay may report
            // completely different usage after the next response). Restoring
            // stale usage causes fabricated "Session nearly full" banners on
            // first launch and after session switches.
            conversation?.contextPercent = nil
            conversation?.latestUsage = nil
            // Build 128.46: a relaunch restores the cache as-is, including any
            // stale .sending user row or isStreaming placeholder left by a
            // force-quit mid-send/mid-turn. Settle them before the server fetch
            // so the thread never renders as stuck mid-turn with no recovery.
            settleStaleTransientState()
        }
        // After clearConversation(), bypass the local cache and force a
        // server fetch so the UI never shows the stale archived conversation.
        // `conversations/current` is connector-global in direct-connector
        // deployments.  It cannot identify which thread this physical device
        // had selected.  A persisted selection is therefore always loaded by
        // its explicit ID, even when a local cache is present.
        if let selectedID = persistence.currentSessionId {
            needsServerRefresh = false
            await loadConversation(id: selectedID)
            clearNotificationsForCurrentConversation()
            // Build 117: opening a thread mid-turn (tap the Live Activity /
            // notification) must watch the server-side turn even when this
            // device didn't start it.
            await startServerTurnWatchIfNeeded()
            return
        }

        guard conversation == nil || needsServerRefresh else { return }
        needsServerRefresh = false
        await loadConversation()
        clearNotificationsForCurrentConversation()
        await startServerTurnWatchIfNeeded()
    }

    func loadConversation() async {
        isLoading = true
        defer { isLoading = false }
        // Build 31: capture generation before the await.  If a terminal row is
        // committed during the fetch (by .finished's merge), the generation bump
        // tells us the pre-await snapshot is stale.  Discard the result and let
        // the poll loop (which does check generation) pick up the authoritative
        // state on its next cycle.
        let capturedGeneration = conversationGeneration
        // Snapshot the current conversation BEFORE the async gap — the merge
        // uses this to preserve local-only rows that the server payload lacks.
        // If .finished commits a terminal row while we're waiting, that row
        // is in the live `conversation` but not in this snapshot.  The
        // generation check below catches that case.
        let cachedConversation = conversation ?? persistence.loadConversationCache()
        let refreshed = await heraldClient.loadConversation()
        // Discard if the generation changed while we were fetching — a
        // terminal completion, another load, or a session switch invalidated
        // our pre-await snapshot.
        guard conversationGeneration == capturedGeneration else {
            Logger.app.info("loadConversation: discarded (generation \(capturedGeneration) → \(self.conversationGeneration))")
            restartPendingPollingIfNeeded()
            return
        }
        conversation = mergeConversationMetadata(
            from: cachedConversation,
            into: refreshed
        )
        restoreInFlightRows()
        if sendPhase == .idle {
            streamingPhase = .idle
        }
        autoTitleAttempted = false
        if let latestUsage = conversation?.latestUsage {
            lastTokenUsage = latestUsage
        }
        if let conversation {
            // Strip transient relay-reported fields before caching so stale
            // context percent / token usage never survive a relaunch.
            var cacheCopy = conversation
            cacheCopy.contextPercent = nil
            cacheCopy.latestUsage = nil
            persistence.saveConversationCache(cacheCopy)
            onConversationChanged?()
        }
        restartPendingPollingIfNeeded()
        clearNotificationsForCurrentConversation()
    }

    private func loadConversation(id: UUID) async {
        isLoading = true
        defer { isLoading = false }
        // Build 30: bump generation so any in-flight poll/refresh for a
        // prior conversation is discarded.  Without this, navigating to a
        // new chat while a poll response is in-flight could replace the
        // just-loaded conversation with stale data from the old one.
        conversationGeneration &+= 1
        // The live round counter belongs to the turn on screen, and the screen
        // is changing. It was reset only when a turn finished, so opening a
        // different chat while another one was mid-turn left the badge showing
        // that other chat's `round 44/100` on a conversation that had not run a
        // single round - and starting a brand new chat inherited it too, because
        // a new chat loads through this same path.
        //
        // Cleared before the fetch, not after: the fetch can be slow, and the old
        // number must not be on screen for the duration of it. The turn's own
        // frames restore it the moment this conversation's stream attaches.
        liveRoundsByConversation.removeValue(forKey: id)
        do {
            let refreshed = try await heraldClient.loadConversation(id: id)
            conversation = mergeConversationMetadata(from: conversation, into: refreshed)
            restoreInFlightRows()
            if sendPhase == .idle {
                streamingPhase = .idle
            }
            persistence.currentSessionId = conversation?.id
            if let conversation {
                var cacheCopy = conversation
                cacheCopy.contextPercent = nil
                cacheCopy.latestUsage = nil
                persistence.saveConversationCache(cacheCopy)
                onConversationChanged?()
            }
            // The chat is on screen and its transcript is committed: give a
            // turn this device accepted, and that the host is still running,
            // its feed back. Opening a chat that is not mid-turn no-ops.
            await resumeTurnIfNeeded(for: id)
        } catch {
            Self.logger.warning("Failed to load selected conversation \(id): \(error.localizedDescription)")
            // Build 128.46: server fetch failed - keep the restored cache but
            // settle stale transient state so the thread doesn't render stuck
            // mid-turn with no way out.
            settleStaleTransientState()
        }
    }

    /// Build 26: atomically persist the current conversation to the local
    /// cache.  Called inside the .finished handler after the terminal message
    /// replaces the streaming placeholder but before activeStreams ownership
    /// is cleared — so a polling refresh or foreground recovery cannot
    /// remove the answer the user already saw.
    private func cacheModifiedConversation() {
        guard let conversation else { return }
        var cacheCopy = conversation
        cacheCopy.contextPercent = nil
        cacheCopy.latestUsage = nil
        persistence.saveConversationCache(cacheCopy)
    }

    /// Open a conversation by its server id, for a session created outside the
    /// chat composer (a skill audit report, for example). Stops any stream from
    /// the old chat without cancelling the server-side turn: navigation must not
    /// interrupt work running elsewhere.
    func openServerConversation(id: UUID) async {
        cancelStreaming(interruptServerTurn: false)
        await loadConversation(id: id)
    }

    /// Full send pipeline: phase 1 (durable enqueue) followed by phase 2
    /// (submit the next eligible outbox item). Kept as the single entry point
    /// so callers (ChatScreen, retryMessage, tests) get the whole lifecycle.
    func sendMessage(_ content: String, attachments: [PendingAttachment] = [], clientMessageID: UUID? = nil, continuationContext: String? = nil) async {
        guard let record = enqueueMessage(
            content,
            attachments: attachments,
            clientMessageID: clientMessageID,
            continuationContext: continuationContext
        ) else { return }
        await submitNextEligible(for: record.conversationID)
    }

    // MARK: - Durable Outbox — Phase 1 (enqueue)

    /// Phase 1 of the two-phase send. Validates, stages attachment bytes,
    /// creates the durable outbox record, and appends the optimistic user row
    /// IMMEDIATELY — before any network call — so the user sees visible state
    /// during the send. Persists the outbox manifest AND the conversation
    /// cache before returning.
    ///
    /// The composer must only be cleared after this returns non-nil: the
    /// outbox now owns the text, so a force-quit at any later point cannot
    /// lose the message.
    ///
    /// During a Kallisti daemon restart this still enqueues durably (state
    /// `.queued`) and appends the optimistic row plus the explanatory system
    /// message — `submitNextEligible` no-ops until `resumeAfterRestart()`.
    @discardableResult
    func enqueueMessage(
        _ content: String,
        attachments: [PendingAttachment] = [],
        clientMessageID: UUID? = nil,
        continuationContext: String? = nil
    ) -> ChatOutboxRecord? {
        let trimmedContent = content.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedContent.isEmpty || !attachments.isEmpty else { return nil }
        guard hasPendingDuplicateMessage(trimmedContent, attachments: attachments) == false else { return nil }
        guard attachments.count <= PendingAttachment.maxAttachmentsPerMessage else {
            appendLog(level: .warn, "Message rejected — \(attachments.count) attachments exceeds the limit")
            return nil
        }

        sendPhase = .preparing
        let conversationID = conversation?.id ?? UUID()
        if conversation == nil {
            conversation = Conversation(id: conversationID, title: "New Chat")
        }
        // Do NOT persist this id yet when the chat is new.
        //
        // On a fresh chat `conversationID` is a UUID this process invented; the
        // daemon will mint its own when `ensureConversation` runs. Persisting the
        // local one meant the next load asked the daemon for a conversation that
        // does not exist: `ErisHeraldClient.loadConversation` finds no id-map entry,
        // finds no match in the session list, and returns an EMPTY stub
        // (`Conversation(id:, title: "New Chat")` with no messages). That is the
        // report exactly - the first message disappears, and leaving and returning
        // shows a chat with no activity, because the screen is now an empty stub
        // bound to a conversation the daemon never created.
        //
        // The id is persisted later, from `loadConversation`, once the daemon has
        // bound it (that path writes `conversation?.id` from the resolved detail).
        // An existing chat keeps persisting immediately: its id is already real.
        if conversation?.messages.isEmpty == false || persistence.currentSessionId != nil {
            persistence.currentSessionId = conversationID
        }

        let clientID = clientMessageID ?? UUID()
        let displayContent = trimmedContent.isEmpty && !attachments.isEmpty
            ? "[\(attachments.count) attachment\(attachments.count == 1 ? "" : "s")]"
            : trimmedContent
        let optimistic = Message(
            id: clientID,
            clientMessageID: clientID,
            sender: .user,
            content: displayContent,
            status: .sending,
            attachments: attachments.map { MessageAttachment(from: $0) }
        )

        // Stage attachment bytes (conversation-scoped staging directory).
        var staged: [OutboxAttachmentRef] = []
        for attachment in attachments {
            guard let ref = outboxStore.stageAttachment(
                conversationID: conversationID,
                pending: attachment,
                stableID: UUID()
            ) else {
                // Staging failed — remove what we already wrote and reject the
                // enqueue; a record with missing bytes could never submit.
                let partial = ChatOutboxRecord(
                    schemaVersion: OutboxManifestStore.schemaVersion,
                    clientMessageID: clientID,
                    conversationID: conversationID,
                    createdAt: .now,
                    sequence: 0,
                    cleanText: trimmedContent,
                    continuationContext: continuationContext,
                    attachmentRefs: staged,
                    state: .queued,
                    jobID: nil,
                    canonicalUserMessageID: nil,
                    terminalMessageID: nil,
                    attemptCount: 0,
                    nextAttemptAt: nil,
                    lastError: nil,
                    installationId: nil,
                    deviceId: nil,
                    daemonSessionId: nil,
                    requestId: nil,
                    attemptID: nil,
                    updatedAt: .now
                )
                outboxStore.removeStagedAttachments(for: partial)
                sendPhase = .failed("Could not stage attachment data")
                appendLog(level: .error, "Attachment staging failed — message not enqueued")
                return nil
            }
            staged.append(ref)
        }

        // A retry reuses the original clientMessageID (relay idempotency).
        // Supersede any previous record with the same ID — exactly one outbox
        // record may own a clientMessageID at a time, or the state-transition
        // lookups (messageSent/terminal/failure) would hit the stale one.
        if let existingIdx = outboxItems.firstIndex(where: { $0.clientMessageID == clientID }) {
            outboxStore.removeStagedAttachments(for: outboxItems[existingIdx])
            outboxItems.remove(at: existingIdx)
        }

        outboxNextSequence += 1
        let record = ChatOutboxRecord(
            schemaVersion: OutboxManifestStore.schemaVersion,
            clientMessageID: clientID,
            conversationID: conversationID,
            createdAt: .now,
            sequence: outboxNextSequence,
            cleanText: trimmedContent,
            continuationContext: continuationContext,
            attachmentRefs: staged,
            state: .queued,
            jobID: nil,
            canonicalUserMessageID: clientID,
            terminalMessageID: nil,
            attemptCount: 0,
            nextAttemptAt: nil,
            lastError: nil,
            installationId: nil,
            deviceId: nil,
            daemonSessionId: nil,
            requestId: nil,
            attemptID: nil,
            updatedAt: .now
        )
        outboxItems.append(record)
        persistOutbox()

        // Append the optimistic row and persist the conversation cache.
        conversation?.messages.append(optimistic)
        conversation?.lastActivity = optimistic.timestamp
        pendingMessageSentAt = optimistic.timestamp
        cacheModifiedConversation()

        sendPhase = .queued
        sendPhaseOwner = SendPhaseOwner(
            conversationID: conversationID,
            clientMessageID: clientID,
            attemptID: UUID()
        )

        // Build 33: during a gateway restart the gateway is down or being
        // replaced. The message is durably queued and explained; the submit
        // phase no-ops until resumeAfterRestart() drains the outbox.
        if restartInProgress {
            if !conversationHasRestartNotice() {
                conversation?.messages.append(Message(
                    sender: .system,
                    content: "The daemon is restarting — your message will be sent when it is back online.",
                    status: .delivered
                ))
                cacheModifiedConversation()
            }
            appendLog(level: .warn, "Message queued — daemon restart in progress")
        }
        onConversationChanged?()
        return record
    }

    /// True when the transcript already carries the restart notice — the
    /// notice is appended once per restart, not once per queued message.
    private func conversationHasRestartNotice() -> Bool {
        conversation?.messages.contains(where: {
            $0.sender == .system
                && $0.content.contains("your message will be sent when it is back online")
        }) == true
    }

    // MARK: - Durable Outbox — Phase 2 (submit)

    /// D1: called when iOS expires the gateway keep-awake background task
    /// (typically ~30s after the app is backgrounded). The Live Activity for
    /// the in-flight turn is already owned by `chatLiveActivity`; we just
    /// bump its phase to "Needs attention" so the Lock Screen / Dynamic
    /// Island reflects the deferred state instead of remaining frozen on
    /// the last streaming phase.
    func notifyBackgroundExpiry() {
        chatLiveActivity.updatePhase(LiveActivityPhase.needsAttention.rawValue)
    }

    /// D2: most recent dynamic stall message written by the polling
    /// fallback in `runAttemptLoop`. The ChatScreen stall banner reads this
    /// so users see elapsed-time progress ("Host is slow to respond… 45s")
    /// instead of a single frozen string. nil when not stalled.
    var lastStallMessage: String?

    /// Phase 2 of the two-phase send. Submits the next `.queued` outbox item
    /// for `conversationID` (defaults to the current conversation) using a
    /// compare-and-set lease:
    ///
    ///    .queued → .materializing → (ensureConversation) → .submitting →
    ///    .accepted (jobID) → .terminal (canonical IDs)
    ///
    /// Failures land in `.retryableFailure` (exponential backoff) or
    /// `.permanentFailure`. FIFO is enforced per conversation: exactly one
    /// item is in flight at a time — the terminal handler of the active job
    /// chains the next one.
    ///
    /// No-ops during a gateway restart and while another outbox job or
    /// stream is in flight (the item stays `.queued` and visibly pending).
    func submitNextEligible(for conversationID: UUID? = nil) async {
        let targetID = conversationID ?? conversation?.id
        guard let targetID else { return }

        // Restart suspension: the gateway is down or being replaced. Items
        // stay durably queued; resumeAfterRestart() drains them.
        guard !restartInProgress else {
            sendPhase = .queued
            return
        }
        // Build 128.50: queue HOLD. When the user has held the queue, stop
        // the FIFO chain from submitting NEW items after the active turn
        // finishes. Items stay durably .queued; releasing the hold drains
        // them. Retryable-failure promotion below is skipped too, so a held
        // queue is fully frozen (no surprise auto-resends).
        guard !isQueueHeld else {
            if !outboxItems.contains(where: { $0.conversationID == targetID && $0.isInFlight }) {
                sendPhase = .queued
            }
            return
        }
        // One in-flight outbox job PER CONVERSATION — the rest wait in
        // .queued and are chained after the active job reaches a terminal
        // state. Different conversations are independent (test 8 of the
        // Build 102 marching orders). The `isStreaming` check is implicit:
        // a streaming attempt holds a lease for its conversation, and the
        // lease acquisition below is the single guard.
        guard activeLeases[targetID] == nil else { return }
        // An accepted job that outlived its screen - the user switched chats
        // mid-turn - holds no lease but is still this conversation's live
        // turn, and it is resumed rather than abandoned. Nothing queued behind
        // it may be submitted on top of it; the chain re-enters here once that
        // turn settles.
        guard !outboxItems.contains(where: {
            $0.conversationID == targetID && $0.isInFlight
        }) else { return }

        // Retryable failures whose backoff elapsed are promoted back to
        // .queued so the chain can attempt them again — visible attempt
        // ownership without waiting for the next foreground.
        // Guard: never promote ahead of a newer queued item without first
        // settling against the relay (if terminal → terminalize, don't
        // resubmit).
        let now = Date.now
        var promoted = false
        let newestQueuedSeq = outboxItems
            .filter { $0.conversationID == targetID && $0.state == .queued }
            .map(\.sequence)
            .max()
        for idx in outboxItems.indices
            where outboxItems[idx].conversationID == targetID
                && outboxItems[idx].state == .retryableFailure {
            guard let nextAttemptAt = outboxItems[idx].nextAttemptAt,
                  nextAttemptAt <= now else { continue }
            // If there's a newer queued item, settle this retryable
            // against the relay before promoting — it may already be
            // terminal.
            if let maxSeq = newestQueuedSeq,
               outboxItems[idx].sequence < maxSeq,
               let jobID = outboxItems[idx].jobID {
                if let status = await heraldClient.getJobStatus(jobID),
                   status.status == "terminal" {
                    terminalizeOutboxItem(
                        outboxItems[idx],
                        canonicalUserMessageID: outboxItems[idx].clientMessageID,
                        terminalMessageID: status.message?.id
                    )
                    continue
                }
            }
            // A send the daemon already accepted is never sent again. It is
            // either finished - in which case the transcript already holds the
            // answer - or still running, in which case resending only makes the
            // daemon hand back the same job and the screen show it twice.
            if let daemonJobID = outboxItems[idx].daemonJobID,
               let state = await heraldClient.jobState(daemonJobID: daemonJobID) {
                if state.status == "terminal" {
                    terminalizeOutboxItem(
                        outboxItems[idx],
                        canonicalUserMessageID: outboxItems[idx].clientMessageID,
                        terminalMessageID: state.message?.id
                    )
                    continue
                }
                // Still working: leave it in flight and check again next drain.
                continue
            }
            outboxItems[idx].state = .queued
            promoted = true
        }
        if promoted {
            persistOutbox()
        }
        guard let index = outboxItems.firstIndex(where: {
            $0.conversationID == targetID && $0.state == .queued
        }) else { return }

        // Per-conversation lease replaces the legacy global `submitInFlight`
        // bool. Different conversations submit independently (Build 102
        // marching orders §5 test 8); FIFO is strict inside each.
        // The defer below is identity-checked so stale callbacks from older
        // tasks cannot clobber a newer lease. The lease is also released
        // manually before the recursive FIFO call so the next item in this
        // conversation can re-acquire — `defer` only fires when this
        // function returns, after the recursion completes.
        var item = outboxItems[index]
        item.state = .materializing
        item.attemptCount += 1
        item.nextAttemptAt = nil
        outboxItems[index] = item
        persistOutbox()

        let lease = SubmitLease(
            conversationID: targetID,
            clientMessageID: item.clientMessageID,
            attemptID: UUID(),
            acquiredAt: .now
        )
        activeLeases[targetID] = lease
        // Request extra run time so a backgrounding mid-send doesn't
        // suspend the submission Task outright — see backgroundTaskIDs.
        let backgroundTaskID = UIApplication.shared.beginBackgroundTask(
            withName: "kallisti.outbox.submit"
        ) { [weak self] in
            // Not guaranteed to run on the main actor (UIKit docs) — hop
            // explicitly before touching MainActor-isolated state.
            Task { @MainActor [weak self] in
                Self.logger.warning("background task expired mid-submit conv=\(targetID.uuidString.prefix(8))")
                if let taskID = self?.backgroundTaskIDs[targetID] {
                    UIApplication.shared.endBackgroundTask(taskID)
                    self?.backgroundTaskIDs[targetID] = nil
                }
            }
        }
        backgroundTaskIDs[targetID] = backgroundTaskID
        defer {
            if activeLeases[targetID] == lease {
                activeLeases[targetID] = nil
                Self.logger.info("lease released conv=\(targetID.uuidString.prefix(8)) client=\(item.clientMessageID.uuidString.prefix(8))")
            }
            if let taskID = backgroundTaskIDs[targetID] {
                UIApplication.shared.endBackgroundTask(taskID)
                backgroundTaskIDs[targetID] = nil
            }
            pruneTerminalOutboxRecords()
        }

        sendPhaseOwner = SendPhaseOwner(
            conversationID: targetID,
            clientMessageID: item.clientMessageID,
            attemptID: lease.attemptID
        )

        // Rebuild staged attachments from disk.
        let attachments: [PendingAttachment] = item.attachmentRefs.compactMap { ref in
            outboxStore.pendingAttachment(for: ref, conversationID: targetID)
        }
        guard attachments.count == item.attachmentRefs.count else {
            // Staged bytes are gone — never fabricate empty attachments.
            // Surface a visible failure with manual retry.
            let error = "Attachment data was missing when the message was submitted"
            markOptimisticRowFailed(item, error: error)
            failOutboxItem(item, state: .permanentFailure, error: error)
            sendPhase = .failed(error)
            return
        }

        // Build 103 WS-A: ALWAYS ensure a server-backed Kallisti session exists
        // before the first POST.  Build 102 conditionally called
        // ensureConversation only when `currentConversation?.id != targetID`,
        // but POST /v1/sessions echoes back the local UUID without creating
        // a real Kallisti session — so equality was meaningless, the check
        // was always skipped, and the first message landed on an unbound
        // conversation (HTTP 409 `conversation_not_ensured`).
        //
        // Identity equality is not proof of server provisioning. The server
        // decides when a conversation is bound to a real Kallisti session;
        // iOS must always request provisioning and await a typed ready
        // signal before submitting. ensureConversation is fail-closed.
        // Build 32 (latency): ensureConversation now uses a cheap metadata
        // probe (session.status) instead of a full session.history download,
        // and it sets currentConversation on the native client. The old
        // `loadConversation(id:)` right after this point downloaded the ENTIRE
        // transcript a SECOND time purely to set currentConversation - on a
        // long session that was 30-60s+ of dead time with no thinking bubble.
        // Removed: the conversation is already in memory.
        //
        // The streaming placeholder (thinking bubble) is appended BEFORE the
        // network calls below so the user sees visible state immediately.
        // Start the Live Activity at submission start, not after the server
        // acknowledges the job. Session provisioning and socket recovery can
        // take seconds; waiting for .messageSent made the Lock Screen appear
        // 60+ seconds late even though the turn was already in flight.
        chatLiveActivity.startThinking()

        // Render the stream placeholder before session health checks. A
        // reconnect can legitimately take a few seconds after backgrounding,
        // but it must never look like the send button ignored the user.
        let earlyPlaceholderID: UUID? = shouldStream ? UUID() : nil
        if let earlyPlaceholderID {
            // A background outbox item for another conversation must not paint
            // its placeholder into whichever chat is on screen now.
            if conversation?.id == targetID {
                conversation?.messages.append(Message(
                    id: earlyPlaceholderID,
                    sender: .herald,
                    content: "",
                    status: .sending,
                    isStreaming: true
                ))
                pendingStreamPlaceholders.insert(earlyPlaceholderID)
                restartPendingPollingIfNeeded()
            }
        }

        sendPhase = .creatingConversation
        // Build 128.45: fresh-chat hardening. ensureConversation returns false
        // on TRANSIENT transport failures (socket still warming up after
        // launch, proxy idle reap, cell handoff) as well as on a genuinely
        // dead session - by design it preserves the idMap so a blip does not
        // orphan history. The caller previously failed the message instantly
        // ("Could not reach the Kallisti host") on the first blip. Retry a
        // few times with short backoff so a socket that is coming up has time
        // to connect; only fail after the retries are exhausted.
        var sessionEstablished = await heraldClient.ensureConversation(id: targetID)
        var ensureAttempt = 1
        while !sessionEstablished, ensureAttempt < 3 {
            try? await Task.sleep(for: .seconds(Double(ensureAttempt) * 2.0))
            guard !Task.isCancelled else { break }
            sessionEstablished = await heraldClient.ensureConversation(id: targetID)
            ensureAttempt += 1
        }
        // The daemon now knows this chat, so its id is safe to persist.
        //
        // This is the correct moment: `ensureConversation` has bound the local id to
        // a real conversation, so a later load resolves instead of falling back to an
        // empty stub. Persisting at enqueue time was the bug.
        if sessionEstablished {
            persistence.currentSessionId = targetID
        }
        guard sessionEstablished else {
            if let earlyPlaceholderID,
               let placeholderIndex = conversation?.messages.firstIndex(where: { $0.id == earlyPlaceholderID }) {
                pendingStreamPlaceholders.remove(earlyPlaceholderID)
                conversation?.messages[placeholderIndex].isStreaming = false
                conversation?.messages[placeholderIndex].status = .failed
                conversation?.messages[placeholderIndex].content = "Could not reach the Kallisti host."
            }
            // Session could not be established — fail the user-visible
            // message rather than submitting to a non-existent session.
            let error = "Could not reach the Kallisti host to start a conversation. Check your connection and try again."
            markOptimisticRowFailed(item, error: error)
            failOutboxItem(
                item,
                state: .retryableFailure,
                error: error,
                retryAfter: backoffInterval(forAttempt: item.attemptCount)
            )
            sendPhase = .failed(error)
            pendingMessageSentAt = nil
            streamingPhase = .idle
            Logger.app.error("submitNextEligible blocked: ensureConversation returned no session")
            return
        }

        item.state = .submitting
        updateOutboxItem(item)

        if shouldStream, let placeholderID = earlyPlaceholderID {
            // The placeholder was inserted before ensureConversation so socket
            // recovery is visible. Reuse that exact row for streamed updates.
            // activeStreams entry is added in the .messageSent handler once jobId is known.
            // streamingMessageID (computed) remains nil until then — that's correct.

            await runAttemptLoop(
                content: item.cleanText,
                attachments: attachments,
                clientMessageID: item.clientMessageID,
                placeholderID: placeholderID,
                conversationID: targetID,
                continuationContext: item.continuationContext
            )

            // The attempt loop ended without a terminal stream event (stall,
            // transport drop). Settle an accepted-but-unresolved job against
            // the relay so the outbox reaches a terminal state before the
            // next item drains.
            await settleAcceptedOutboxJob(clientMessageID: item.clientMessageID)
        } else {
            sendPhase = .submitting
            let response = await heraldClient.send(
                to: targetID,
                message: item.cleanText,
                attachments: attachments,
                clientMessageID: item.clientMessageID,
                continuationContext: item.continuationContext
            )
            if let idx = conversation?.messages.firstIndex(where: { $0.id == item.clientMessageID }) {
                conversation?.messages[idx].status = .delivered
            }
            conversation?.messages.append(response)
            conversation?.lastActivity = response.timestamp
            conversation = mergeConversationMetadata(
                from: conversation,
                into: heraldClient.currentConversation
            )
            if let latestUsage = conversation?.latestUsage {
                lastTokenUsage = latestUsage
            }
            await autoTitleIfNeeded()

            if response.status == .failed {
                // The client could not deliver the message (oversized payload,
                // transport rejection, relay error). Show the failed state on
                // the optimistic row and classify: size/format rejections are
                // permanent (the user must change the input); transport and
                // relay failures are retryable with backoff.
                let error = response.content.isEmpty ? "Kallisti rejected the message" : response.content
                if let idx = conversation?.messages.firstIndex(where: { $0.id == item.clientMessageID }) {
                    conversation?.messages[idx].status = .failed
                }
                if Self.isPermanentSendFailure(error) {
                    failOutboxItem(item, state: .permanentFailure, error: error)
                } else {
                    failOutboxItem(
                        item,
                        state: .retryableFailure,
                        error: error,
                        retryAfter: backoffInterval(forAttempt: item.attemptCount)
                    )
                }
                sendPhase = .failed(error)
            } else {
                terminalizeOutboxItem(
                    item,
                    canonicalUserMessageID: item.clientMessageID,
                    terminalMessageID: response.id
                )
                sendPhase = .completed
                // Build 78: sweep orphaned streaming placeholders.
                // When delegate_task or any long tool is in-flight, the
                // .finished handler clears activeStreams but a placeholder
                // from a prior turn can remain with isStreaming=true
                // indefinitely. The watchdog resets on every event, so
                // trickle-events let it run forever. Settle any
                // placeholder that no longer has an active stream.
                var _owned78a = Set(self.activeStreams.values)
                if let sid = self.serverTurnPlaceholderID { _owned78a.insert(sid) }
                if let _conv78a = self.conversation {
                    for _idx78a in _conv78a.messages.indices where _conv78a.messages[_idx78a].isStreaming {
                        if !_owned78a.contains(_conv78a.messages[_idx78a].id) {
                            self.conversation?.messages[_idx78a].isStreaming = false
                        }
                    }
                }
            }
        }

        if !hasPendingMessages {
            pendingMessageSentAt = nil
        }

        if let conversation {
            // Strip transient relay-reported fields before caching so stale
            // context percent / token usage never survive a relaunch.
            var cacheCopy = conversation
            cacheCopy.contextPercent = nil
            cacheCopy.latestUsage = nil
            persistence.saveConversationCache(cacheCopy)
            onConversationChanged?()
        }

        // FIFO chain: after this job is no longer in flight (terminal success,
        // permanent/retryable failure, cancelled), drain the next queued item
        // for this conversation. A failed item never blocks the items behind it.
        // Release the lease BEFORE the recursive call so it can re-acquire
        // for the next item; the defer would not fire until this function
        // returns, which is after the recursion completes.
        if activeLeases[targetID] == lease {
            activeLeases[targetID] = nil
        }
        if let current = outboxItems.first(where: { $0.clientMessageID == item.clientMessageID }),
           !current.isInFlight {
            sendPhaseOwner = nil
            await submitNextEligible(for: targetID)
        }
    }

    /// Cancel every in-flight outbox item (leased/submitted/accepted) —
    /// user intent (stop button, archive) means never auto-resubmit. Queued
    /// items are untouched.
    ///
    /// `includingAccepted` is false for navigation: an accepted job carries
    /// the daemon's own id, so it can be attached to again when the
    /// conversation is opened, and cancelling it there is what left a finished
    /// turn with no answer on screen. A send the daemon has not acknowledged
    /// yet has no such id, so it is still cancelled - nothing could resume it.
    private func cancelInFlightOutboxItems(includingAccepted: Bool = true) {
        var changed = false
        for idx in outboxItems.indices where outboxItems[idx].isInFlight {
            if !includingAccepted && outboxItems[idx].state == .accepted { continue }
            let item = outboxItems[idx]
            failOutboxItem(item, state: .cancelled, error: "Cancelled by user")
            if let messageIdx = conversation?.messages.firstIndex(where: { $0.id == item.clientMessageID }) {
                conversation?.messages[messageIdx].status = .failed
            }
            changed = true
        }
        if changed {
            appendLog(level: .info, "Outbox: in-flight messages cancelled")
        }
    }

    /// Mark the optimistic user row for `item` as failed and append a visible
    /// system error — used when submission could not even start.
    private func markOptimisticRowFailed(_ item: ChatOutboxRecord, error: String) {
        if let idx = conversation?.messages.firstIndex(where: { $0.id == item.clientMessageID }) {
            conversation?.messages[idx].status = .failed
        }
        conversation?.messages.append(Message(
            sender: .system,
            content: error,
            status: .failed
        ))
        cacheModifiedConversation()
        onConversationChanged?()
    }

    /// Build 104: append a faint in-transcript system notice (self-improvement
    /// review summaries, memory updates) without disturbing the streaming
    /// placeholder or the outbox.
    func appendSystemNotice(_ text: String) {
        guard !text.isEmpty else { return }
        if conversation == nil {
            conversation = Conversation(id: UUID(), title: "New Chat")
        }
        conversation?.messages.append(Message(
            sender: .system,
            content: text
        ))
        cacheModifiedConversation()
        onConversationChanged?()
    }

    /// Build 128.76: submit the user's answer to a pending clarify question.
    /// Sends `clarify.respond` over the gateway WS; the parked agent turn
    /// unblocks and streams its continuation normally. Optimistically clears
    /// the card; restores it if the RPC fails so the answer is not lost.
    func submitClarifyAnswer(_ answer: String) {
        guard let pending = pendingClarify else { return }
        let requestID = pending.requestID
        pendingClarify = nil
        appendLog(level: .info, "Clarify answer submitted for request \(requestID.prefix(8))")
        Task { [weak self] in
            guard let self else { return }
            do {
                try await self.heraldClient.respondToClarify(requestID: requestID, answer: answer)
                self.appendLog(level: .info, "Clarify respond accepted, turn unblocked")
            } catch {
                self.pendingClarify = pending
                self.appendLog(level: .error, "Clarify respond failed: \(error.localizedDescription)")
            }
        }
    }

    /// Outbox state → .terminal with canonical identity, persisted.
    private func terminalizeOutboxItem(
        _ item: ChatOutboxRecord,
        canonicalUserMessageID: UUID,
        terminalMessageID: UUID?
    ) {
        guard let idx = outboxItems.firstIndex(where: { $0.clientMessageID == item.clientMessageID }) else { return }
        var updated = outboxItems[idx]
        updated.state = .terminal
        updated.canonicalUserMessageID = updated.canonicalUserMessageID ?? canonicalUserMessageID
        updated.terminalMessageID = terminalMessageID
        updated.lastError = nil
        updated.nextAttemptAt = nil
        outboxItems[idx] = updated
        persistOutbox()
        outboxStore.removeStagedAttachments(for: updated)
        // Mark the corresponding user message as delivered in the conversation
        // so the green checkmark dot appears.
        if var conv = conversation,
           let msgIdx = conv.messages.firstIndex(where: { $0.clientMessageID == updated.clientMessageID && $0.sender == .user }) {
            conv.messages[msgIdx].status = .delivered
            conversation = conv
        }
    }

    /// Outbox state → retryable/permanent failure, persisted. When
    /// `retryAfter` is nil the item is manual-retry-only (no auto-resubmit).
    private func failOutboxItem(
        _ item: ChatOutboxRecord,
        state: OutboxItemState,
        error: String,
        retryAfter: TimeInterval? = nil
    ) {
        guard let idx = outboxItems.firstIndex(where: { $0.clientMessageID == item.clientMessageID }) else { return }
        var updated = outboxItems[idx]
        updated.state = state
        updated.lastError = error
        updated.attemptCount = max(updated.attemptCount, item.attemptCount)
        if let retryAfter {
            updated.nextAttemptAt = .now.addingTimeInterval(retryAfter)
        } else {
            updated.nextAttemptAt = nil
        }
        outboxItems[idx] = updated
        persistOutbox()
        if state == .permanentFailure || state == .cancelled {
            outboxStore.removeStagedAttachments(for: updated)
        }
    }

    /// Exponential backoff for a retryable failure: 5s, 10s, 20s, … capped at
    /// 60s. Deliberately modest — the relay is usually healthy again quickly.
    private func backoffInterval(forAttempt attemptCount: Int) -> TimeInterval {
        min(60, 5 * pow(2.0, Double(max(attemptCount - 1, 0))))
    }

    /// Heuristic for send failures that retrying can never fix — payload
    /// rejections (oversized attachments, unsupported types). Everything else
    /// (transport, relay, upstream) is treated as retryable.
    static func isPermanentSendFailure(_ content: String) -> Bool {
        let lower = content.lowercased()
        return lower.contains("too large")
            || lower.contains("larger than")
            || lower.contains("exceeds the limit")
            || lower.contains("exceeds the size")
            || lower.contains("unsupported")
            || lower.contains("not supported")
    }

    /// Query the relay for the authoritative status of an in-flight outbox
    /// job and settle the record to a terminal state. Handles items in any
    /// in-flight state (`.accepted`, `.submitting`, `.materializing`) so
    /// items stuck pre-acceptance are also freed. When the relay cannot
    /// identify the job (`getJobStatus` returns nil), the item is moved to
    /// `.retryableFailure` to free the FIFO — the relay dedupes by
    /// `clientMessageID` on the eventual resubmit (idempotent).
    private func settleAcceptedOutboxJob(clientMessageID: UUID) async {
        guard let idx = outboxItems.firstIndex(where: { $0.clientMessageID == clientMessageID }),
              outboxItems[idx].isInFlight,
              let jobID = outboxItems[idx].jobID
        else { return }
        let item = outboxItems[idx]
        let lookedUp: LiveHeraldClient.JobStatusResponse? = if let daemonJobID = item.daemonJobID {
            await heraldClient.jobState(daemonJobID: daemonJobID)
        } else {
            await heraldClient.getJobStatus(jobID)
        }
        guard let status = lookedUp else {
            // Cannot confirm job status — move to retryableFailure so the
            // item leaves in-flight and the FIFO can drain. The relay
            // dedupes by clientMessageID on the eventual resubmit.
            Logger.app.warning("settleAcceptedOutboxJob: getJobStatus returned nil for job \(jobID.uuidString.prefix(8)) — marking retryableFailure")
            failOutboxItem(
                item,
                state: .retryableFailure,
                error: "Could not confirm job status",
                retryAfter: backoffInterval(forAttempt: item.attemptCount)
            )
            return
        }
        switch status.status {
        case "completed", "delivered", "succeeded", "success", "terminal":
            // Use terminalizeOutboxItem to set the green dot on the user
            // message — without this, settleFoundTerminal would mark the
            // outbox terminal but leave the user message in .sending state.
            terminalizeOutboxItem(
                item,
                canonicalUserMessageID: clientMessageID,
                terminalMessageID: status.message?.id
            )
            sendPhase = .completed
            // Build 78: sweep orphaned streaming placeholders.
            // Same rationale as the send path above — settle any
            // isStreaming placeholder that is no longer backed by an
            // active stream entry.
            var _owned78b = Set(self.activeStreams.values)
            if let sid = self.serverTurnPlaceholderID { _owned78b.insert(sid) }
            if let _conv78b = self.conversation {
                for _idx78b in _conv78b.messages.indices where _conv78b.messages[_idx78b].isStreaming {
                    if !_owned78b.contains(_conv78b.messages[_idx78b].id) {
                        self.conversation?.messages[_idx78b].isStreaming = false
                    }
                }
            }
        case "failed":
            let error = status.error ?? status.errorCategory ?? "Kallisti reported the job failed"
            failOutboxItem(item, state: .retryableFailure, error: error, retryAfter: backoffInterval(forAttempt: item.attemptCount))
            sendPhase = .failed(error)
        case "cancelled":
            var updated = item
            updated.state = .cancelled
            updated.lastError = status.error
            outboxItems[idx] = updated
            persistOutbox()
        default:
            // Still running — leave in-flight; the poll loop and the next
            // recovery pass reconcile it.
            break
        }
    }

    /// Persist the in-memory outbox to the manifest (atomic write).
    private func persistOutbox() {
        let manifest = ChatOutboxManifest(
            schemaVersion: OutboxManifestStore.schemaVersion,
            items: outboxItems,
            nextSequence: outboxNextSequence
        )
        outboxStore.save(manifest)
    }

    private func updateOutboxItem(_ item: ChatOutboxRecord) {
        guard let idx = outboxItems.firstIndex(where: { $0.clientMessageID == item.clientMessageID }) else { return }
        outboxItems[idx] = item
        persistOutbox()
    }

    /// Prune terminal records older than 24h — the transcript already owns
    /// their content, and their staged bytes are gone.
    private func pruneTerminalOutboxRecords() {
        let cutoff = Date.now.addingTimeInterval(-24 * 60 * 60)
        let before = outboxItems.count
        outboxItems.removeAll { $0.isTerminal && $0.createdAt < cutoff }
        if outboxItems.count != before {
            persistOutbox()
        }
    }

    // MARK: - Durable Outbox — Recovery (Build 33 WSB §4)

    /// Reconcile the durable outbox on launch/foreground (called from
    /// ChatScreen appear and app-did-become-active):
    ///
    /// - `.accepted` items with a jobID → query the relay for the
    ///   authoritative job status (terminal, failed, cancelled, still running).
    /// - `.retryableFailure` items whose backoff elapsed → re-queue.
    /// - Stale `.materializing`/`.submitting` leases (process died mid-submit)
    ///   → re-queue; resubmission is idempotent via the frozen clientMessageID.
    /// - `.queued` items for the current conversation → submit.
    ///
    /// Items in ambiguous/corrupted states are NEVER auto-resubmitted — they
    /// surface as visible failures with manual retry controls.
    /// Drain the queue when nothing is running and nothing is stopping it.
    ///
    /// The queue chain only advanced from `submitNextEligible`'s terminal path: a
    /// turn ends, that call fires, the next item goes. When the app did not know a
    /// turn had ended - the stream detached, or a row was left at `.sending` - that
    /// call never came and a queued message sat behind nothing forever. The operator
    /// saw "1 queued message - will send after this turn" with no turn to stop, and
    /// no message ever sent. Measured on 2026-11-28 alongside a daemon job holding a
    /// live lease the phone could not see.
    ///
    /// Safe to call often: `submitNextEligible` is the only thing that submits, it is
    /// re-entrancy guarded per conversation, and it no-ops while a lease is held. So
    /// this is "try to advance" rather than "force".
    func drainQueueIfIdle() async {
        guard let conversationID = conversation?.id else { return }
        guard heraldClient.connectionStatus == .connected else { return }
        guard !restartInProgress else { return }
        guard queuedCountForCurrentConversation > 0 else { return }
        // Something is genuinely running: let it finish and drain normally.
        guard !isStreaming else { return }
        // A non-idle phase with no stream behind it is a latch, not a running
        // turn. It used to block this drain forever: the watchdog set the phase
        // to `.stalled`, nothing cleared it because no stream would ever end,
        // and every tick concluded "something is running" about a turn that had
        // already been abandoned on screen. The operator's message then sat in
        // the queue while the banner promised it would "send after this turn".
        //
        // The phase is only trustworthy while a stream owns it. With no stream,
        // no in-flight outbox item and no lease, the honest reading is idle - so
        // ask the daemon once, and clear the latch when it agrees the turn is
        // gone. When the daemon says the turn IS alive, keep the phase: that is
        // a real turn this device simply is not reading, and the server-turn
        // watch is what surfaces it.
        if streamingPhase != .idle {
            let stillRunning = await heraldClient.resumeActiveSessionIfNeeded()
            guard !stillRunning else { return }
            guard !isStreaming else { return }
            Self.logger.info("drainQueueIfIdle: clearing latched phase \(String(describing: self.streamingPhase)) - no stream owns it")
            streamingPhase = .idle
            if sendPhase != .idle { sendPhase = .idle }
        }
        guard activeLeases[conversationID] == nil else { return }
        guard !outboxItems.contains(where: { $0.conversationID == conversationID && $0.isInFlight })
        else { return }
        Self.logger.info("drainQueueIfIdle: queue held by nothing, advancing conv=\(conversationID.uuidString.prefix(8))")
        await submitNextEligible(for: conversationID)
    }

    func recoverOutbox() async {
        guard !restartInProgress else { return }
        // Offline — settling accepted jobs or resubmitting would only fail
        // (and a failed job-status probe must never be mistaken for a job the
        // relay lost). Defer the whole pass until the transport is connected.
        guard heraldClient.connectionStatus == .connected
                || heraldClient.connectionStatus == .degraded else { return }

        // 1. Accepted jobs: settle against the relay.
        let accepted = outboxItems.filter {
            $0.state == .accepted && ($0.jobID != nil || $0.daemonJobID?.isEmpty == false)
        }
        for item in accepted {
            // Ask about the job. `jobID` is a hash of the relay's id, and a
            // transport that talks to the daemon cannot answer for a hash at
            // all, so a record carrying the daemon's own id asks with that one
            // when the hash route has nothing to say. Without this, an accepted
            // turn that was still running on the host read as "the relay could
            // not report this message's status" on every relaunch, and the row
            // was declared unknown while its answer was still coming.
            var status: LiveHeraldClient.JobStatusResponse?
            if let jobID = item.jobID {
                status = await heraldClient.getJobStatus(jobID)
            }
            if status == nil, let daemonJobID = item.daemonJobID, !daemonJobID.isEmpty {
                status = await heraldClient.jobState(daemonJobID: daemonJobID)
            }
            guard let status else {
                // The relay cannot identify the job (unknown or unreachable).
                // Do NOT resubmit — the original job may still be running and
                // resubmission could duplicate it. Surface as a manual-only
                // retryable failure.
                failOutboxItem(
                    item,
                    state: .retryableFailure,
                    error: "The relay could not report this message's status after relaunch. Check the conversation and retry if needed."
                )
                continue
            }
            switch status.status {
            case "completed", "delivered", "succeeded", "success", "terminal":
                // Build 77: live delivery-state settlement hardening.
                //
                // The previous direct mutation of `outboxItems[idx]` left the
                // local user row at `.sent` (single grey check) when the
                // turn completed while the app was suspended (background,
                // force-quit, transport drop, conversation switch). The
                // relay-confirmed terminal response is the authoritative
                // "the assistant has answered" signal, but it never reached
                // the user-row status because only `terminalizeOutboxItem`
                // writes that field, and this branch never called it.
                //
                // Safe condition (verified against Build 76 source on
                // 2026-08-11):
                //   * `clientMessageID` is the iOS-issued identity that
                //     travels from enqueue -> outbox -> relay -> response
                //     (matched on identity, never on content/timestamp).
                //   * `status.message?.id` is the canonical terminal
                //     assistant message id the relay reports only AFTER
                //     persisting the assistant row.  Without it the relay
                //     returns status=terminal but no message id, and we
                //     conservatively skip the user-row upgrade; the next
                //     conversation refresh reconciles it.
                //   * `terminalizeOutboxItem` performs the
                //     `clientMessageID`-keyed lookup itself, sets
                //     `outboxItems[idx].state = .terminal`, and stamps
                //     `conv.messages[msgIdx].status = .delivered` only when
                //     the matching user row exists -- preserving the B23
                //     "do not upgrade without a credible terminal signal"
                //     invariant.
                if status.message?.id != nil,
                   outboxItems.contains(where: { $0.clientMessageID == item.clientMessageID }) {
                    terminalizeOutboxItem(
                        item,
                        canonicalUserMessageID: item.clientMessageID,
                        terminalMessageID: status.message?.id
                    )
                } else {
                    // Defensive: relay reports terminal but no message id
                    // (or outbox item already pruned).  Preserve the legacy
                    // outbox-only settlement so the FIFO can drain; the
                    // user row stays .sent until the next refresh.
                    var updated = item
                    updated.state = .terminal
                    updated.lastError = nil
                    updated.nextAttemptAt = nil
                    if let idx = outboxItems.firstIndex(where: { $0.clientMessageID == item.clientMessageID }) {
                        outboxItems[idx] = updated
                    }
                    persistOutbox()
                    outboxStore.removeStagedAttachments(for: updated)
                }
            case "failed":
                let error = status.error ?? status.errorCategory ?? "Kallisti reported the job failed while the app was away"
                failOutboxItem(item, state: .retryableFailure, error: error, retryAfter: backoffInterval(forAttempt: item.attemptCount))
            case "cancelled":
                failOutboxItem(item, state: .cancelled, error: status.error ?? "Cancelled")
            default:
                // Still running — leave .accepted; the poll loop reconciles it
                // once the conversation loads.
                break
            }
        }

        // 2. Expired retryable backoffs and stale leases (process died
        // mid-submit) → back to .queued for the resubmit pass below.
        let now = Date.now
        var requeued = false
        for idx in outboxItems.indices {
            let state = outboxItems[idx].state
            if state == .queued { continue }
            if state == .retryableFailure,
               let nextAttemptAt = outboxItems[idx].nextAttemptAt,
               nextAttemptAt <= now {
                outboxItems[idx].state = .queued
                requeued = true
            } else if state == .materializing || state == .submitting {
                // A crashed submit left a lease behind. Re-leasing is safe:
                // resubmission carries the same clientMessageID and the relay
                // dedupes by it.
                outboxItems[idx].state = .queued
                outboxItems[idx].nextAttemptAt = nil
                requeued = true
            }
        }
        if requeued {
            persistOutbox()
        }

        // 3. Submit queued items for the current conversation (FIFO chain).
        await submitNextEligible()
    }

    /// Drives a single streaming attempt for an outgoing message.
    ///
    /// If the SSE stream stalls (no progress events within the watchdog window)
    /// we start parallel HTTP polling rather than failing the message.  The
    /// relay owns retries via leases, so the client never resubmits the same
    /// message — it just keeps waiting until the relay resolves the job.
    ///
    /// Only an explicit ``.failed`` event from the relay or exceeding the
    /// absolute job deadline causes a "tap to retry" error to appear.
    /// A stalled stream is a transport concern, not a failure.
    private func runAttemptLoop(
        content: String,
        attachments: [PendingAttachment],
        clientMessageID: UUID,
        placeholderID: UUID,
        conversationID: UUID,
        continuationContext: String? = nil
    ) async {
        let jobAcceptedAt = Date.now
        let terminal = await runStreamingAttempt(
            content: content,
            attachments: attachments,
            clientMessageID: clientMessageID,
            placeholderID: placeholderID,
            conversationID: conversationID,
            continuationContext: continuationContext
        )

        // If the stream completed normally (including explicit .failed),
        // .cancelled, or any other typed terminal, done — the consumer or
        // the legacy internal watchdog has already applied the outbox and
        // UI mutations for these cases. Only .stalled(jobID) needs the
        // polling fallback below; the job is still alive on the relay
        // and may resolve via a later refresh or explicit GET.
        guard case .stalled = terminal else { return }

        // A stall poll paints the conversation this send belongs to - its
        // phase banner, its rows, its Live Activity - and writes through the
        // conversation the store holds. A screen switch detached that reader
        // (which clears this send's phase owner) but left the turn running, so
        // this pipeline must stand down instead of painting one chat's turn
        // state onto whichever chat is visible now. The detached turn is
        // resumed by `resumeTurnIfNeeded(for:)`.
        guard conversation?.id == conversationID,
              sendPhaseOwner?.conversationID == conversationID else { return }

        // — Stream stalled — start parallel polling —
        streamingPhase = .stalled
        // Build 64: bump the Live Activity to "waitingForHost" so the Lock
        // Screen / Dynamic Island reflects the stall. The polling fallback
        // below will refine the phase on each tick; the terminal
        // .finished/.failed/.cancelled handlers end the activity normally.
        chatLiveActivity.updatePhase(LiveActivityPhase.waitingForHost.rawValue)
        if let idx = conversation?.messages.firstIndex(where: { $0.id == placeholderID }) {
            conversation?.messages[idx].toolActivity = "Waiting for host..."
        }

        // Poll until the job resolves or the absolute deadline is exceeded.
        // Heartbeats can keep a hung upstream job alive forever; this deadline
        // guarantees a terminal user-visible state regardless of connector/relay
        // behavior.
        var pollCount = 0
        while !Task.isCancelled {
            // Before checking the deadline, try to settle the outbox item
            // by querying the relay for the job's authoritative status. If
            // the server confirms a terminal state, the item is terminalized
            // and we exit — no need to wait for the deadline.
            await settleAcceptedOutboxJob(clientMessageID: clientMessageID)
            // Exit the stall loop once the item leaves in-flight — whether
            // that's .terminal (happy path), .retryableFailure (decode or
            // confirm failure), .permanentFailure, or .cancelled.  Previously
            // this checked `isTerminal` which excludes .retryableFailure,
            // causing the loop to spin for the full 180s deadline when
            // getJobStatus returned nil (decode failure) even though the item
            // was already settled and the FIFO could drain.
            if let idx = outboxItems.firstIndex(where: { $0.clientMessageID == clientMessageID }),
               !outboxItems[idx].isInFlight {
                // Build N+: clear per-message isStreaming before dropping
                // activeStreams.  The .finished consumer event that normally
                // handles this gets dropped by the activeAttemptID guard when
                // the stall loop bumps the attempt — leaving the thinking brain
                // visible after the reply has been settled.
                if let placeholderID = streamingMessageID,
                   var conv = conversation,
                   let msgIdx = conv.messages.firstIndex(where: { $0.id == placeholderID }) {
                    conv.messages[msgIdx].isStreaming = false
                    conversation = conv
                }
                activeStreams.removeAll()
                streamingPhase = .idle
                return
            }

            // Check absolute deadline
            let elapsed = Date.now.timeIntervalSince(jobAcceptedAt)
            let deadlineSeconds = Self.absoluteJobDeadline / .seconds(1)
            if elapsed >= deadlineSeconds {
                appendLog(level: .warn, "Job exceeded absolute deadline (\(Int(elapsed))s) — timing out")
                flushPendingReasoning(placeholderID: placeholderID)
                flushPendingDeltas(placeholderID: placeholderID)
                if let idx = conversation?.messages.firstIndex(where: { $0.id == placeholderID }) {
                    conversation?.messages[idx] = Message(
                        sender: .system,
                        content: failureMessage(for: "timeout"),
                        status: .failed,
                        errorCategory: "timeout"
                    )
                }
                if let idx = conversation?.messages.firstIndex(where: { $0.id == clientMessageID }) {
                    conversation?.messages[idx].status = .sending  // user message is retryable
                }
                // Durable outbox: absolute deadline exceeded — the job is
                // unresolvable from the client's perspective. Mark retryable
                // with backoff; recovery or manual retry resubmits.
                if let idx = outboxItems.firstIndex(where: { $0.clientMessageID == clientMessageID }) {
                    let item = outboxItems[idx]
                    failOutboxItem(
                        item,
                        state: .retryableFailure,
                        error: "Job exceeded the absolute deadline",
                        retryAfter: backoffInterval(forAttempt: item.attemptCount)
                    )
                }
                activeStreams.removeAll()
                streamingPhase = .idle
                sendPhase = .failed(failureMessage(for: "timeout"))
                sendPhaseOwner = nil
                chatLiveActivity.endActivity()
                pendingMessageSentAt = nil
                return
            }

            // Never sleep past the absolute deadline. A fixed 10-second poll
            // interval made short deadlines overshoot by nearly a full cycle,
            // and production could likewise remain leased for up to 10 extra
            // seconds after its configured deadline.
            let remaining = max(0, deadlineSeconds - Date.now.timeIntervalSince(jobAcceptedAt))
            try? await Task.sleep(for: .seconds(min(10, remaining)))
            if Date.now.timeIntervalSince(jobAcceptedAt) >= deadlineSeconds {
                // Re-enter at the deadline handler instead of starting a
                // refresh that can add another network timeout first.
                continue
            }
            pollCount += 1

            let refreshed = await refreshActiveConversation()
            conversation = mergeConversationMetadata(from: conversation, into: refreshed)

            // Check if the placeholder was resolved by a late SSE event or polling
            if let msg = conversation?.messages.first(where: { $0.id == placeholderID }) {
                if msg.status == .delivered || msg.status == .failed {
                    // Build 107: update outbox item state when placeholder is
                    // resolved by polling.  Without this, the outbox item stays
                    // in .accepted state and the FIFO chain never drains the
                    // next queued message — the user has to relaunch the app.
                    if let idx = outboxItems.firstIndex(where: { $0.clientMessageID == clientMessageID }) {
                        let item = outboxItems[idx]
                        if item.state == .accepted {
                            if msg.status == .delivered {
                                terminalizeOutboxItem(
                                    item,
                                    canonicalUserMessageID: clientMessageID,
                                    terminalMessageID: msg.id
                                )
                            } else {
                                failOutboxItem(
                                    item,
                                    state: .retryableFailure,
                                    error: "Job failed during polling",
                                    retryAfter: backoffInterval(forAttempt: item.attemptCount)
                                )
                            }
                        }
                    }
                    streamingPhase = .idle
                    chatLiveActivity.endActivity()
                    return
                }
                if (!msg.content.isEmpty || !msg.reasoning.isEmpty) && msg.status != .sending {
                    // Build 107: same as above — resolve outbox item when
                    // content appears via polling.
                    if let idx = outboxItems.firstIndex(where: { $0.clientMessageID == clientMessageID }) {
                        let item = outboxItems[idx]
                        if item.state == .accepted {
                            terminalizeOutboxItem(
                                item,
                                canonicalUserMessageID: clientMessageID,
                                terminalMessageID: msg.id
                            )
                        }
                    }
                    streamingPhase = .idle
                    chatLiveActivity.endActivity()
                    return
                }
            }

            // The refresh can supersede the local placeholder with the server's
            // own row id, so the placeholder-id lookup above misses even though
            // the turn resolved. The job identity is authoritative: a delivered
            // row carrying it means this attempt is done.
            if let jobID = outboxItems.first(where: { $0.clientMessageID == clientMessageID })?.jobID,
               let twin = conversation?.messages.first(where: {
                   $0.jobID == jobID && $0.sender == .herald && $0.status == .delivered
               }) {
                if let idx = outboxItems.firstIndex(where: { $0.clientMessageID == clientMessageID }),
                   outboxItems[idx].state == .accepted {
                    terminalizeOutboxItem(
                        outboxItems[idx],
                        canonicalUserMessageID: clientMessageID,
                        terminalMessageID: twin.id
                    )
                }
                streamingPhase = .idle
                chatLiveActivity.endActivity()
                return
            }

            // Check whether the original user message was marked failed
            if let userMsg = conversation?.messages.first(where: { $0.id == clientMessageID }),
               userMsg.status == .failed {
                streamingPhase = .idle
                chatLiveActivity.endActivity()
                return
            }

            // Update waiting indicator with elapsed time. Every 5 poll
            // iterations (the loop's existing `pollCount`) we rotate the
            // displayed text through four phases based on elapsed seconds,
            // and mirror the same string into `lastStallMessage` so the
            // ChatScreen stall banner reads dynamic progress instead of
            // freezing on a single string. Hyphens are intentional - the
            // em-dash would not render in the same width as the surrounding
            // banner copy.
            if pollCount > 0 && pollCount % 5 == 0,
               let idx = conversation?.messages.firstIndex(where: { $0.id == placeholderID }) {
                let elapsedSecs = Int(Date.now.timeIntervalSince(jobAcceptedAt))
                let stallText: String
                switch elapsedSecs {
                case 0..<30:    stallText = "Waiting for host... \(elapsedSecs)s"
                case 30..<90:   stallText = "Host is slow to respond... \(elapsedSecs)s"
                case 90..<180:  stallText = "Still waiting... \(elapsedSecs)s - the daemon is being patient"
                default:        stallText = "Reconnecting to the daemon... \(elapsedSecs)s elapsed"
                }
                conversation?.messages[idx].toolActivity = stallText
                lastStallMessage = stallText
                // Build 128.52: before re-arming the stall snapshot, ask
                // the server whether the job is actually still running.
                // A long tool chain (terminal pipelines, image lanes) can
                // keep Kallisti busy for minutes with zero deltas reaching
                // the client; re-marking stalled every 5 polls is exactly
                // the "Stream stalled - 24s elapsed - attempt 1" banner
                // Curtis saw while `tool: terminal (263s)` was legitimately
                // executing. When the server confirms the job lives, keep
                // the waiting label but do NOT mark the turn stalled.
                // Only a daemon that says the turn is GONE may declare a stall.
                //
                // The probe used to answer with a plain boolean, so a read that failed
                // came back as "not running" and the watchdog declared a turn dead
                // while the daemon was still twenty minutes into it - which is how a
                // live turn was reported to the operator as a model that timed out.
                //
                // "Could not tell" is not "gone". The watchdog's own deadline governs
                // then, and a probe that cannot reach the daemon buys the turn time
                // rather than ending it.
                let serverRunning = await self.heraldClient.turnLiveness() != .gone
                if serverRunning {
                    // The job is alive on the host, so this turn has not stalled:
                    // it is working with no output reaching this phone. Leave the
                    // waiting label in place and do NOT arm the stall banner.
                    //
                    // This used to `continue`, which skipped the loop's own sleep
                    // and spun: every iteration fired another server probe as fast
                    // as the network answered, which is a request storm on exactly
                    // the long turns the probe exists to protect.
                    appendLog(level: .info, "poll loop: server reports job still running - keeping waiting state (\(elapsedSecs)s)")
                    try? await Task.sleep(for: .seconds(10))
                    continue
                }
                // Build 64: refresh the banner snapshot so the
                // ChatScreen TimelineView reads attempt count +
                // connection state from the same source of truth that
                // drives the toolActivity label.
                //
                // Only reached when the server does NOT confirm the job, which is
                // the one case where a stall is real. The banner was being armed
                // every fifth poll regardless, so a healthy 24-second tool showed
                // "Stream stalled - 10s elapsed" while the tool was running fine.
                markStalled()
            }
        }
    }

    /// Runs a single streaming attempt, racing the update stream against a
    /// ~120s watchdog. Returns `true` if the watchdog fired before any progress
    /// event (`.textDelta`, `.reasoningDelta`, `.toolActivity`, `.finished`)
    /// arrived — i.e. the job appears to have stalled/been silently dropped.
    /// `.messageSent` (the relay merely accepting the job) does NOT count as
    /// progress, since that's precisely the point where the observed bug drops
    /// the job with zero further activity.
    private func runStreamingAttemptLegacy(
        content: String,
        attachments: [PendingAttachment],
        clientMessageID: UUID,
        placeholderID: UUID,
        conversationID: UUID,
        continuationContext: String? = nil
    ) async -> Bool {
        // Build 31 (fix): capture the attempt generation so every event handler
        // below can discard stale callbacks from a superseded attempt.  Retry
        // and cancel bump activeAttemptID, instantly invalidating all in-flight
        // events from the old stream coordinator.
        let attemptID = activeAttemptID

        // Build 64: reset streamingTokenCount on every fresh attempt so
        // the streaming bubble's "N tokens" counter never carries over
        // from a prior turn.
        streamingTokenCount = 0

        let stream = heraldClient.sendStreaming(to: conversationID, message: content, attachments: attachments, clientMessageID: clientMessageID, continuationContext: continuationContext)
        var acceptedJobID: UUID?
        var needsPollingFallback = false
        let sendStartedAt = Date.now

        streamingPhase = .sending
        Self.logger.debug("⏱ TIMING: send attempt started at \(sendStartedAt.timeIntervalSince1970)")

        var progressContinuation: AsyncStream<Void>.Continuation?
        let progressSignal = AsyncStream<Void> { continuation in
            progressContinuation = continuation
        }

        var consumerFinished = false
        let consumerTask = Task { [weak self] in
            guard let self else { return }
            defer { consumerFinished = true }
            self.appendLog(level: .info, "Streaming started")
            var state = StreamingContext(
                attemptID: attemptID,
                // The chat this attempt belongs to, captured before any await so
                // a narrow switch cannot re-point it mid-stream.
                conversationID: conversationID,
                clientMessageID: clientMessageID,
                placeholderID: placeholderID,
                sendStartedAt: sendStartedAt,
                progressContinuation: progressContinuation,
                acceptedJobID: acceptedJobID,
                needsPollingFallback: needsPollingFallback,
                reasoningStartedAt: nil
            )
            for await update in stream {
                if Task.isCancelled { break }
                await self.applyStreamUpdate(update, state: &state)
            }
            acceptedJobID = state.acceptedJobID
            needsPollingFallback = state.needsPollingFallback
            progressContinuation?.finish()
        }
        streamingTask = consumerTask

        // Continuous watchdog — monitors progress at 5s intervals instead of
        // a one-shot race. This catches mid-stream stalls (e.g. SSE transport
        // drop after the first token), not just complete silence before the
        // first event. The old one-shot race would satisfy on the first
        // progress signal then never check again.
        //
        // Also enforces the absolute job deadline — even if heartbeats or
        // occasional text deltas keep arriving, the stream is terminated
        // after absoluteJobDeadline to prevent infinite hangs.
        self.noteStreamingProgress()
        let jobAcceptedAt = Date.now
        var stallDetected = false
        while !consumerFinished {
            try? await Task.sleep(for: .milliseconds(100))
            if consumerFinished || Task.isCancelled { break }

            // Absolute deadline check — terminate even if progress events
            // are still arriving, to prevent an infinite "Thinking..." hang
            // when heartbeats keep the job alive but the model never finishes.
            let wallElapsed = Date.now.timeIntervalSince(jobAcceptedAt)
            let wallDeadline = Self.absoluteJobDeadline / .seconds(1)
            if wallElapsed >= wallDeadline {
                appendLog(level: .warn, "SSE stream exceeded absolute deadline (\(Int(wallElapsed))s)")
                streamingPhase = .stalled
                // Build 64: bump the Live Activity to needsAttention on the
                // absolute-deadline stall so the Lock Screen shows the user
                // the turn timed out instead of a frozen "Thinking..." card.
                self.chatLiveActivity.updatePhase(LiveActivityPhase.needsAttention.rawValue)
                // Build 64: capture the snapshot so the banner reads
                // attempt count + connection state.
                markStalled()
                stallDetected = true
                break
            }

            let elapsed = Duration.seconds(self.foregroundElapsedSinceLastProgress)
            let stallTimeout = self.sendPhase == .waitingForDaemon ? Self.thinkingOnlyTimeout : Self.watchdogTimeout

            // Build 55: while a tool is in flight, the no-progress stall
            // watchdog is DISABLED. Long tool calls (image gen via Nano
            // Banana / gpt-5.4-image / codex, terminal pipelines) run 2-5
            // minutes with zero stream events after toolStarted - the tool is
            // genuinely executing server-side. Killing the turn here marked
            // it stalled, the outbox auto-retried, and the SAME image gen ran
            // again: double billing and the "took too long" restart loop.
            // Only the absolute deadline above still applies as the hard cap.
            if elapsed > stallTimeout && !self.hasRunningTool {
                // Build 84 Option C-A (probe-through-phantom): before
                // declaring a stall, force a REAL socket probe. A zombie
                // socket (iOS suspended the WS, receive() never surfaced
                // the error) still reports connectionStatus == .connected,
                // so the normal reconnect path never fires and the polling
                // fallback below would query job status over the SAME dead
                // socket - failing silently and stranding the queue behind
                // the dead lease. reconnectIfNeeded() probes with the short
                // session.list timeout and forces a fresh connect when the
                // probe fails; on a live socket it returns immediately.
                // Throttled to phantomProbeInterval so a genuinely dead
                // gateway is not hammered on every 100ms tick. After the
                // probe we fall through to the normal stall declaration -
                // the polling fallback then runs on the healed socket and
                // picks up the completed response, unblocking queued turns.
                if Date.now.timeIntervalSince(self.lastPhantomProbeAt) >= Self.phantomProbeInterval {
                    self.lastPhantomProbeAt = .now
                    appendLog(level: .info, "watchdog: no progress for \(Int(elapsed.components.seconds))s - probing socket before declaring stall")
                    await self.heraldClient.reconnectIfNeeded()
                }
                // Build 128.45: harden the foreground stream. Before declaring
                // a visible stall, ask the SERVER whether the job is actually
                // still running. A WS blip (proxy idle reap, cell handoff,
                // 1006 closure) can silence deltas while the gateway keeps
                // billing and streaming server-side; declaring stall then
                // showed the red banner and the retry loop re-submitted the
                // SAME job. resumeActiveSessionIfNeeded() reattaches a parked
                // session and returns true when a live in-flight job is
                // running - if so, reset the watchdog clock and keep waiting
                // (the consumer's reconnect + terminal events will finish the
                // turn normally). Only declare stall when the server agrees
                // the job is gone.
                // Only a daemon that says the turn is GONE may declare a stall.
                //
                // The probe used to answer with a plain boolean, so a read that failed
                // came back as "not running" and the watchdog declared a turn dead
                // while the daemon was still twenty minutes into it - which is how a
                // live turn was reported to the operator as a model that timed out.
                //
                // "Could not tell" is not "gone". The watchdog's own deadline governs
                // then, and a probe that cannot reach the daemon buys the turn time
                // rather than ending it.
                let serverRunning = await self.heraldClient.turnLiveness() != .gone
                if serverRunning {
                    appendLog(level: .info, "watchdog: server reports job still running - resetting stall clock")
                    self.streamingProgressAt = .now
                    self.streamingPhase = .streaming
                    continue
                }
                self.streamingPhase = .stalled
                // Build 64: mirror the no-progress stall onto the Live
                // Activity so the Lock Screen / Dynamic Island reflects the
                // watchdog firing instead of staying frozen on the last
                // streaming phase.
                self.chatLiveActivity.updatePhase(LiveActivityPhase.waitingForHost.rawValue)
                // Build 64: capture the snapshot so the banner reads
                // attempt count + connection state.
                markStalled()
                stallDetected = true
                break
            }
        }

        if stallDetected {
            // Progress stalled — do NOT cancel the consumer task; it may still
            // receive events. Signal the caller to start parallel polling.
            return true
        }

        await consumerTask.value
        streamingTask = nil

        // A stream that ends after `.messageSent` but before `.finished` is not
        // complete. The server accepted the job, but the transport disappeared
        // while the outbox still owns an unresolved accepted record. Classify
        // that exact state as stalled so `runAttemptLoop` performs authoritative
        // job-status polling and enforces the absolute deadline. Returning false
        // here previously mislabeled the attempt as completed, released the call
        // path after one status probe, and left the accepted lease blocking every
        // follow-up indefinitely.
        let outboxAlreadyTerminal = outboxItems.first(where: { $0.clientMessageID == clientMessageID })?.isTerminal ?? false
        return needsPollingFallback && !outboxAlreadyTerminal
    }

    /// The per-attempt state a stream consumer carries between frames.
    ///
    /// A value type, so one attempt's bookkeeping cannot leak into another:
    /// the live send and a reattach each hold their own, and both apply the
    /// same frame shapes.
    private struct StreamingContext {
        /// The attempt generation that owns the frames.
        let attemptID: UUID
        /// The conversation this attempt was started for.
        ///
        /// A stream outlives the screen: switching chats detaches the reader but
        /// leaves the turn running, and a reattached feed is read on whatever chat
        /// happens to be open. `liveRound` is ONE global drawn in the toolbar, so
        /// an unscoped `.round` frame painted another chat's `round 44/100` on a
        /// thread that had done nothing. Every per-turn write checks this first.
        /// Nil only when the store genuinely has no conversation, in which case the
        /// scoped writes are skipped rather than applied to the wrong chat.
        let conversationID: UUID?
        /// The client message id: the outbox record and the user row.
        let clientMessageID: UUID
        /// The row the frames are drawn on.
        let placeholderID: UUID
        /// When the send started, for the acceptance latency log.
        let sendStartedAt: Date
        /// Fired once per counted progress event; nil when no watchdog is
        /// racing the consumer.
        let progressContinuation: AsyncStream<Void>.Continuation?
        /// Set by `.messageSent`, read by the terminal cases.
        var acceptedJobID: UUID?
        /// Set by `.messageSent` and by a turn that failed after acceptance;
        /// read once the stream ends to decide whether polling takes over.
        var needsPollingFallback: Bool
        /// The first reasoning frame's timestamp, for the thinking duration.
        var reasoningStartedAt: Date?
    }

    /// Apply one frame of a turn to the store.
    ///
    /// This is the streaming consumer's body: every case, every side effect and
    /// every early exit, moved here unchanged so that the live send and a
    /// reattach to the same turn drive the same code instead of a second copy
    /// of it that drifts.
    ///
    /// The `context` bound by `.finished` is the context-window reading that
    /// frame carries; it is unrelated to `state`.
    private func applyStreamUpdate(
        _ update: StreamingUpdate,
        state: inout StreamingContext
    ) async {
        let attemptID = state.attemptID
        let clientMessageID = state.clientMessageID
        let placeholderID = state.placeholderID
        let sendStartedAt = state.sendStartedAt
        let progressContinuation = state.progressContinuation
        var acceptedJobID = state.acceptedJobID
        var needsPollingFallback = state.needsPollingFallback
        var reasoningStartedAt = state.reasoningStartedAt

        switch update {
        case .messageSent(let jobID, let daemonJobID):
            // Build N+: guard against stale .messageSent from a
            // previous attempt.  cancelStreaming() bumps
            // activeAttemptID, so a late arrival from the old stream
            // must not overwrite streamingPhase or register in
            // activeStreams for the new conversation.
            guard self.activeAttemptID == attemptID else { break }
            let elapsed = Date.now.timeIntervalSince(sendStartedAt)
            Self.logger.debug("⏱ TIMING: .messageSent received after \(String(format: "%.1f", elapsed))s — job \(jobID.uuidString.prefix(8))")
            self.appendLog(level: .info, "Message accepted — job \(jobID.uuidString.prefix(8))")
            acceptedJobID = jobID
            self.streamingPhase = .waitingForJob
            self.sendPhase = .waitingForDaemon
            // Build 64: surface a human lastActivity label for
            // the banner. "model loading" is the natural value
            // here because the relay has just accepted the job
            // and Kallisti is still working server-side.
            self.recordStreamingActivity(label: "model loading")
            // Durable outbox: job accepted — record the jobID so
            // relaunch recovery can settle the job via the relay.
            if let idx = self.outboxItems.firstIndex(where: { $0.clientMessageID == clientMessageID }) {
                self.outboxItems[idx].state = .accepted
                self.outboxItems[idx].jobID = jobID
                // The daemon's own id: `jobID` is a hash and cannot be
                // asked about, so a settled send could never be confirmed.
                self.outboxItems[idx].daemonJobID = daemonJobID
                self.persistOutbox()
            }
            self.activeStreams[jobID] = placeholderID
            self.pendingStreamPlaceholders.remove(placeholderID)
            // Correlate the placeholder with its server-assigned job
            // identity so the conversation refresh merge can match
            // persisted assistant rows back to this live placeholder
            // without relying on content heuristics.
            if var conv = self.conversation,
               let idx = conv.messages.firstIndex(where: { $0.id == placeholderID }) {
                conv.messages[idx].jobID = jobID
                self.conversation = conv
            }
            // Arm the polling safety net. If the SSE stream fails silently
            // (transport drop, proxy timeout, connector stall), polling
            // recovers the response so the user isn't stuck staring at a
            // blank screen. When streaming delivers normally the pending
            // message is already resolved, so polling becomes a no-op.
            needsPollingFallback = true
            // Start Live Activity with "Thinking" phase — the agent is
            // processing but hasn't begun streaming content yet.
            self.chatLiveActivity.startThinking()
            // Show a phase indicator on the streaming placeholder so the
            // user knows the app isn't frozen during long model loads.
            if var conv = self.conversation,
               let idx = conv.messages.firstIndex(where: { $0.id == placeholderID }) {
                conv.messages[idx].toolActivity = "Model loading…"
                self.conversation = conv
            }
            // Yield progress — the relay accepting the job IS proof the
            // connection is alive. This keeps the continuous watchdog
            // satisfied during long model loads (30-45s prefill on
            // constrained hardware).
            self.noteStreamingProgress()
            progressContinuation?.yield(())

        case .textDelta(let delta):
            self.noteStreamingProgress()
            // Build 64: any text delta proves the model is
            // producing. Reset the stall snapshot (auto-clearing
            // the banner) and increment the live token counter
            // so the bubble can show progress.
            self.streamingTokenCount += delta.utf8.count
            self.clearStall()
            // Build 64: surface a live token counter on the
            // streaming bubble's tool activity so the user sees
            // the model actively producing. The next flush
            // will clear it, which is fine; the placeholders'
            // built-in streaming indicator takes over for the
            // "still going" signal.
            //
            // Throttled, because this used to run on every fragment: assigning
            // `self.conversation` copies the whole message array and invalidates
            // every observer, so a fast turn re-rendered the entire transcript
            // once per token only to change one string. That is the freeze the
            // operator feels as "the app stopped responding" - the deltas are
            // arriving and being applied, the UI simply cannot keep up. The
            // counter is a progress hint, not a measurement, so four updates a
            // second reads the same as sixty and costs a fraction.
            let now = Date.now
            if now.timeIntervalSince(lastLiveCounterWrite) >= 0.25,
               var conv = self.conversation,
               let idx = conv.messages.firstIndex(where: { $0.id == placeholderID }) {
                lastLiveCounterWrite = now
                conv.messages[idx].toolActivity = "\(self.streamingTokenCount) tokens streamed"
                self.conversation = conv
            }
            progressContinuation?.yield(())
            self.streamingPhase = .streaming
            self.sendPhase = .streaming
            Self.logger.info("stream textDelta bytes=\(delta.utf8.count) placeholder=\(placeholderID.uuidString.prefix(8))")
            self.chatLiveActivity.updatePhase("Responding")
            // Route content to reasoning vs visible text.
            // If a reasoning stream is already active, check if this
            // delta closes the block; otherwise check if it opens one.
            if reasoningStartedAt != nil {
                // We're inside reasoning — check if the delta closes it. The
                // pattern is compiled once for the process, not once per
                // fragment: see `closeThinkRegex`.
                if let closeRange = Self.firstRange(of: Self.closeThinkRegex, in: delta) {
                    // Split at the close tag — reasoning before, visible after
                    let reasoningPart = String(delta[delta.startIndex..<closeRange.lowerBound])
                    let visiblePart = String(delta[closeRange.upperBound...])
                        .trimmingCharacters(in: .whitespacesAndNewlines)
                    if !reasoningPart.isEmpty {
                        self.enqueueReasoningDelta(reasoningPart, placeholderID: placeholderID)
                    }
                    if !visiblePart.isEmpty {
                        if let settings = self.ttsSettingsProvider?(),
                           settings.enabled,
                           settings.autoSpeakDuringStreaming {
                            self.ttsService?.speakStreaming(visiblePart, voice: settings.voice)
                        }
                        self.enqueueDelta(visiblePart, placeholderID: placeholderID)
                    }
                } else {
                    self.enqueueReasoningDelta(delta, placeholderID: placeholderID)
                }
            } else {
                // Check if this delta opens a reasoning block.
                if let openRange = Self.firstRange(of: Self.openThinkRegex, in: delta) {
                    reasoningStartedAt = .now
                    // Split at the open tag — visible before (unlikely), reasoning after.
                    let beforeTag = String(delta[delta.startIndex..<openRange.lowerBound])
                        .trimmingCharacters(in: .whitespacesAndNewlines)
                    let afterTag = String(delta[openRange.upperBound...])
                    if !beforeTag.isEmpty {
                        self.enqueueDelta(beforeTag, placeholderID: placeholderID)
                    }
                    if !afterTag.isEmpty {
                        self.enqueueReasoningDelta(afterTag, placeholderID: placeholderID)
                    }
                } else {
                    // Normal visible content
                    if let settings = self.ttsSettingsProvider?(),
                       settings.enabled,
                       settings.autoSpeakDuringStreaming {
                        self.ttsService?.speakStreaming(delta, voice: settings.voice)
                    }
                    self.enqueueDelta(delta, placeholderID: placeholderID)
                }
            }

        case .reasoningDelta(let delta):
            self.noteStreamingProgress()
            // Build 64: a reasoning delta is also real progress.
            // Count it as tokens and clear the stall snapshot.
            self.streamingTokenCount += delta.utf8.count
            self.clearStall()
            progressContinuation?.yield(())
            self.chatLiveActivity.updatePhase("Thinking")
            self.sendPhase = .streaming
            if reasoningStartedAt == nil { reasoningStartedAt = .now }
            self.enqueueReasoningDelta(delta, placeholderID: placeholderID)

        case .artifactPage(let html, let cap):
            if var conv = self.conversation,
               let idx = conv.messages.firstIndex(where: { $0.id == placeholderID }) {
                conv.messages[idx].pageHTML = html
                conv.messages[idx].pageHeightCap = cap
                self.conversation = conv
            }

        case .uploading(let attachmentID, let completed, let total, let name):
            self.uploadPhases[attachmentID] = completed >= total
                ? .uploaded
                : .uploading(completed: completed, total: total)
            // A visible count is the only way to tell an upload in flight
            // from one that silently failed.
            let label = completed >= total
                ? "Files uploaded (\(total))"
                : "Uploading \(completed + 1) of \(total): \(name)"
            if var conv = self.conversation,
               let idx = conv.messages.firstIndex(where: { $0.id == placeholderID }) {
                conv.messages[idx].toolActivity = label
                self.conversation = conv
            }

        case .attachment(let file):
            // `attach_file` already wrote the row on the daemon. Draw the
            // chip on the bubble being watched instead of waiting for a
            // conversation reload, which is why the reply could say
            // "attached" with nothing under it.
            if var conv = self.conversation,
               let idx = conv.messages.firstIndex(where: { $0.id == placeholderID }) {
                if !conv.messages[idx].attachments.contains(where: { $0.id == file.id }) {
                    conv.messages[idx].attachments.append(file)
                    self.conversation = conv
                    self.cacheModifiedConversation()
                }
            }

        case .artifactDiff(let diff):
            // The card lands on the message as it arrives, so it is
            // visible during the turn rather than only at the end.
            if var conv = self.conversation,
               let idx = conv.messages.firstIndex(where: { $0.id == placeholderID }) {
                conv.messages[idx].codeDiff = diff
                self.conversation = conv
            }

        case .toolActivity(let label):
            self.noteStreamingProgress()
            // Build 64: a tool activity event is real progress;
            // record what the model was doing for the banner and
            // clear any existing stall snapshot.
            self.recordStreamingActivity(label: "tool: \(label)")
            self.clearStall()
            progressContinuation?.yield(())
            self.flushPendingDeltas(placeholderID: placeholderID)
            if var conv = self.conversation,
               let idx = conv.messages.firstIndex(where: { $0.id == placeholderID }) {
                for i in conv.messages[idx].toolActivities.indices {
                    conv.messages[idx].toolActivities[i].isActive = false
                }
                let activity = ToolActivity(label: label)
                conv.messages[idx].toolActivities.append(activity)
                conv.messages[idx].toolActivity = label
                self.conversation = conv
            }
            // Show tool progress on Lock Screen / Dynamic Island
            self.chatLiveActivity.startToolCall(toolName: label)
            self.chatLiveActivity.updateToolProgress(label)

        case .toolStarted(let activity):
            self.noteStreamingProgress()
            // Build 64: tool start is real progress too. Record
            // the label and clear any existing stall snapshot.
            self.recordStreamingActivity(label: "tool: \(activity.label)")
            self.clearStall()
            // Build 55: mark a tool as in-flight. Long tool calls
            // (image gen) emit no further events until completion, so
            // the stall watchdog must exempt this window.
            self.activeToolCount += 1
            progressContinuation?.yield(())
            self.flushPendingDeltas(placeholderID: placeholderID)
            if var conv = self.conversation, let idx = conv.messages.firstIndex(where: { $0.id == placeholderID }) {
                for i in conv.messages[idx].toolActivities.indices { conv.messages[idx].toolActivities[i].isActive = false }
                conv.messages[idx].toolActivities.append(activity)
                conv.messages[idx].toolActivity = activity.label
                self.conversation = conv
            }
            self.chatLiveActivity.startToolCall(toolName: activity.label)
            self.chatLiveActivity.updateToolProgress(activity.label)

        case .toolCompleted(let toolCallID, let resultPreview, let isError, let durationMs):
            self.noteStreamingProgress()
            // Build 55: tool finished - clear the in-flight marker.
            // Only decrement if we saw the matching start; guards
            // against out-of-order/duplicated terminal events.
            if self.activeToolCount > 0 { self.activeToolCount -= 1 }
            progressContinuation?.yield(())
            if var conv = self.conversation, let idx = conv.messages.firstIndex(where: { $0.id == placeholderID }),
               let activityIdx = conv.messages[idx].toolActivities.lastIndex(where: {
                   $0.toolCallID == toolCallID && $0.isActive
               }) ?? conv.messages[idx].toolActivities.lastIndex(where: { $0.toolCallID == toolCallID }) {
                conv.messages[idx].toolActivities[activityIdx].isActive = false
                conv.messages[idx].toolActivities[activityIdx].finishedAt = .now
                conv.messages[idx].toolActivities[activityIdx].resultPreview = resultPreview
                conv.messages[idx].toolActivities[activityIdx].isError = isError
                conv.messages[idx].toolActivities[activityIdx].durationMs = durationMs
                self.conversation = conv
            }

        case .toolOutput(let toolCallID, let chunk):
            self.noteStreamingProgress()
            self.clearStall()
            if var conv = self.conversation, let idx = conv.messages.firstIndex(where: { $0.id == placeholderID }),
               let activityIdx = conv.messages[idx].toolActivities.lastIndex(where: { $0.toolCallID == toolCallID }),
               conv.messages[idx].toolActivities[activityIdx].liveOutput.count < (256 * 1024) {
                conv.messages[idx].toolActivities[activityIdx].liveOutput += chunk
                self.conversation = conv
            }

        case .systemNotice(let text):
            // Build 104: faint in-transcript system line for
            // self-improvement / memory reviews.
            self.appendSystemNotice(text)

        case .clarifyRequest(let question, let choices, let requestID, let multiSelect):
            // Build 128.76: the turn parked on a clarify question.
            // Stop pretending the model is working - the USER is up.
            // Show the ClarifyCard above the composer so the question
            // is answerable instead of hanging for the full timeout.
            self.noteStreamingProgress()
            self.clearStall()
            self.recordStreamingActivity(label: "awaiting your answer")
            self.pendingClarify = PendingClarify(
                question: question,
                choices: choices,
                requestID: requestID,
                multiSelect: multiSelect
            )
            // Update the placeholder row's tool activity so the
            // spinner reads "awaiting your answer" instead of the
            // stale tool label.
            if var conv = self.conversation, let idx = conv.messages.firstIndex(where: { $0.id == placeholderID }) {
                conv.messages[idx].toolActivity = "awaiting your answer"
                self.conversation = conv
            }

        case .round(let count, let total):
            // One-based on the wire: the count is the round about to run.
            //
            // The badge is ONE global in the toolbar, so this frame may only move
            // it when the chat the attempt belongs to is the chat on screen. A
            // stream keeps running after the operator leaves its conversation (that
            // is the whole point of the detach-and-resume paths), and its `round`
            // frames then painted another chat's counter over a thread that had not
            // run a single round - "the turn counter shows activity for whatever
            // session that is, across every chat session".
            // Recorded against the conversation the frame BELONGS to, never the one
            // on screen. Another chat's turn then has nowhere to write that the
            // badge can read, so no guard is required and none can be forgotten.
            if let owner = state.conversationID {
                setLiveRound(LiveRoundProgress(count: count, total: total), for: owner)
            }
        case .keepalive:
            // Transport keepalives prove the connection is alive but do
            // NOT prove the model is making progress. Do not reset the
            // watchdog — only text/reasoning/tool events count.
            break

        case .finished(let finalMessage, let usage, let diff, let context):
            // The footer carries the settled round count, so the live counter
            // must not outlive the turn that owned it. Scoped for the same reason
            // `.round` is: a turn belonging to another chat must not clear the
            // badge the chat on screen is legitimately showing.
            if let owner = state.conversationID {
                setLiveRound(LiveRoundProgress(), for: owner)
            }
            guard self.activeAttemptID == attemptID else { break }
            // Build 64: turn terminated, clear any pending stall
            // snapshot so the banner hides.
            self.clearStall()
            // Build 128.76: the turn moved on - no clarify pending
            // anymore (answered, skipped, or timed out server-side).
            if self.pendingClarify != nil {
                self.pendingClarify = nil
                self.appendLog(level: .info, "Clarify resolved (turn finished)")
            }
            self.pendingStreamPlaceholders.remove(placeholderID)
            progressContinuation?.yield(())
            self.updateConnectionStatus(.connected)
            self.activeStreams.removeAll()
            self.streamingPhase = .idle
            // Build 128.50: turn done - push an immediate session-list
            // refresh so other devices see the new preview/timestamp/
            // blue-dot state without waiting for the 30s auto-tick.
            self.onTurnCompleted?()
            // Build 78: sweep orphaned streaming placeholders.
            // activeStreams was just cleared above; any remaining
            // isStreaming placeholder is now ownerless and would
            // otherwise animate forever.
            if let _conv78c = self.conversation {
                for _idx78c in _conv78c.messages.indices where _conv78c.messages[_idx78c].isStreaming {
                    self.conversation?.messages[_idx78c].isStreaming = false
                }
            }
            Self.logger.info("stream finished content=\(finalMessage.content.count) chars")
            self.flushPendingReasoning(placeholderID: placeholderID)
            self.flushPendingDeltas(placeholderID: placeholderID)
            var isCredibleCompletion = false
            if let idx = self.conversation?.messages.firstIndex(where: { $0.id == placeholderID }) {
                let placeholder = self.conversation?.messages[idx]
                let activities = placeholder?.toolActivities ?? []
                let streamedReasoning = placeholder?.reasoning ?? ""
                Self.logger.info("REASON_DBG finished placeholder=\(placeholderID.uuidString.prefix(8)) streamedReasoningLen=\(streamedReasoning.count) finalMessageReasoningLen=\(finalMessage.reasoning.count)")
                // A terminal event carrying empty content must never erase
                // text that already streamed into the placeholder. Build 41
                // dropped this guard (it arrived in B35 as `c5069af`), which
                // re-opened the blank-bubble regression.
                let streamedContent = placeholder?.content ?? ""
                var resolved = Self.mergeResolvedMessage(
                    resolved: finalMessage,
                    streamedContent: streamedContent
                )
                // The terminal frame carries the moment it landed, not
                // the moment the turn began, and the placeholder is
                // where the turn's place in the thread lives. Keep the
                // start stamp so a reply that finishes after a newer
                // message cannot claim to be newer than the message
                // below it (7:09 answer above a 7:05 question).
                if let startedAt = placeholder?.timestamp {
                    resolved.timestamp = startedAt
                }
                resolved.toolActivities = activities
                // The terminal frame has no file list; the chips arrived
                // on their own Attachment frames and live on the
                // placeholder. Replacing the row without carrying them
                // would make the chip vanish at the exact moment the
                // answer settles.
                if let streamedAttachments = placeholder?.attachments,
                   !streamedAttachments.isEmpty {
                    resolved.attachments = streamedAttachments
                }
                resolved.codeDiff = diff
                // Priority for reasoning:
                // 1) finalMessage.reasoning — set by LiveHeraldClient (SSE terminal
                //    reasoning from the done payload, or splitThinkingBlocks extraction).
                // 2) placeholder's streamed reasoning — from reasoningDelta SSE events,
                //    only used when finalMessage has no reasoning of its own.
                // 3) regex extraction from content — last resort for models that embed
                //    <think> tags inline without a separate reasoning field.
                if resolved.reasoning.isEmpty && !streamedReasoning.isEmpty {
                    resolved.reasoning = streamedReasoning
                    if let startedAt = reasoningStartedAt {
                        resolved.reasoningDuration = Date().timeIntervalSince(startedAt)
                    }
                } else if !streamedReasoning.isEmpty {
                    // finalMessage already has reasoning — keep it but carry over
                    // the duration from the streamed placeholder
                    if resolved.reasoningDuration == nil, let startedAt = reasoningStartedAt {
                        resolved.reasoningDuration = Date().timeIntervalSince(startedAt)
                    }
                }
                // Last resort: regex extraction for models that embed reasoning
                // as XML tags inline in the content (DeepSeek <think>, Qwen <thinking>).
                // splitThinkingBlocks in LiveHeraldClient handles this on the sync
                // path; this is the SSE-path safety net.
                if resolved.reasoning.isEmpty {
                    if let thinkRegex = try? NSRegularExpression(
                        pattern: "<think(?:ing)?>(.*?)</think(?:ing)?>",
                        options: [.dotMatchesLineSeparators, .caseInsensitive]
                    ) {
                        let nsContent = resolved.content as NSString
                        let matches = thinkRegex.matches(
                            in: resolved.content,
                            range: NSRange(location: 0, length: nsContent.length)
                        )
                        let extracted = matches.compactMap { match -> String? in
                            guard match.numberOfRanges > 1 else { return nil }
                            return nsContent.substring(with: match.range(at: 1))
                        }.joined(separator: "\n")
                        if !extracted.isEmpty {
                            resolved.reasoning = extracted.trimmingCharacters(in: .whitespacesAndNewlines)
                            if let startedAt = reasoningStartedAt {
                                resolved.reasoningDuration = Date().timeIntervalSince(startedAt)
                            }
                        }
                    }
                    // Also try unclosed <think> tags (model interrupted mid-reasoning)
                    if resolved.reasoning.isEmpty {
                        if let unclosedRegex = try? NSRegularExpression(
                            pattern: "<think(?:ing)?>([\\s\\S]*?)$",
                            options: [.caseInsensitive]
                        ) {
                            let nsContent = resolved.content as NSString
                            if let match = unclosedRegex.firstMatch(
                                in: resolved.content,
                                range: NSRange(location: 0, length: nsContent.length)
                            ), match.numberOfRanges > 1 {
                                let extracted = nsContent.substring(with: match.range(at: 1))
                                    .trimmingCharacters(in: .whitespacesAndNewlines)
                                if !extracted.isEmpty {
                                    resolved.reasoning = extracted
                                }
                            }
                        }
                    }
                }
                // Always strip <think>…</think> (and <thinking>…</thinking>)
                // tags from the visible content.
                if let regex = try? NSRegularExpression(pattern: "<think(?:ing)?>.*?</think(?:ing)?>", options: [.dotMatchesLineSeparators, .caseInsensitive]) {
                    let range = NSRange(resolved.content.startIndex..., in: resolved.content)
                    resolved.content = regex.stringByReplacingMatches(in: resolved.content, range: range, withTemplate: "")
                        .trimmingCharacters(in: .whitespacesAndNewlines)
                }
                let resolvedText = resolved.content.trimmingCharacters(in: .whitespacesAndNewlines)
                // Usage is returned by every provider on every turn, including turns
                // that produced nothing.  Treating it as proof of a reply is what
                // put a delivered check and a completion haptic on empty bubbles.
                // Only rendered content — visible text or attachments — makes a
                // completion credible.  Hidden reasoning alone is never a visible
                // delivered check.
                isCredibleCompletion = !resolvedText.isEmpty
                    || !resolved.attachments.isEmpty
                // The row keeps the time the turn STARTED, not the
                // time it finished. Stamping completion time made a
                // reply that landed after a newer message read as
                // newer than the message below it: the 7:09 answer sat
                // above the 7:05 question it could not have answered
                // (Curtis, 2026-11-18). Position and stamp now agree:
                // a long answer stays with its question and says when
                // the question was sent.
                self.conversation?.messages[idx] = resolved
                // Build 117 fix: do NOT mark the user message as
                // .delivered here.  The user message's delivery status
                // is managed by the outbox lifecycle
                // (terminalizeOutboxItem), not by the assistant's
                // content arrival.  Marking it .delivered here defeated
                // hasPendingDuplicateMessage when the user retried
                // after a stream drop — the guard checked for
                // status == .sending, found .delivered, and let a
                // second optimistic row with the same clientMessageID
                // through, producing two "Hey homie" bubbles.
            } else {
                // The placeholder row is gone, so there is no index to write the
                // answer into. That happened for real: the daemon produced 345
                // characters, persisted them, and published them, while a conversation
                // refresh replaced the message array mid-turn and took the local
                // placeholder with it. The terminal frame then had nowhere to land, so
                // the reply vanished and the turn looked like it finished with nothing
                // on screen.
                //
                // The answer is the whole point of the turn, so it goes into the
                // conversation either way. If the server transcript already carries it -
                // that is the case when the refresh brought the completed row back -
                // the text is not added twice; a ghost streaming row is simply closed
                // out. Otherwise the reply is appended.
                if var conv = self.conversation {
                    let answerText = Self.normalizedMessageContent(finalMessage.content)
                    let alreadyShown = conv.messages.contains { row in
                        row.sender == .herald
                            && !row.content.isEmpty
                            && Self.normalizedMessageContent(row.content) == answerText
                    }
                    // The ghost is the empty streaming row the refresh left behind. It
                    // is the row this answer belongs in, so the answer takes its place
                    // rather than sitting next to an empty bubble.
                    let ghost = conv.messages.firstIndex(where: {
                        $0.sender == .herald && $0.isStreaming
                    })
                    if let ghost, !alreadyShown {
                        // The ghost row carries what streamed into it - the tool
                        // activities, the diff, the reasoning. The terminal frame
                        // carries the words. Replacing the row without carrying
                        // those over would blank the tool list out of a turn that
                        // ran sixty tools, which is exactly what the placeholder
                        // branch above does with them.
                        //
                        // The row is rebuilt from the terminal frame rather than the
                        // merged one, because the merge needs the placeholder that is
                        // no longer here.
                        var restored = finalMessage
                        let carried = conv.messages[ghost]
                        restored.toolActivities = carried.toolActivities
                        restored.codeDiff = carried.codeDiff
                        if restored.reasoning.isEmpty {
                            restored.reasoning = carried.reasoning
                        }
                        if restored.attachments.isEmpty {
                            restored.attachments = carried.attachments
                        }
                        restored.isStreaming = false
                        conv.messages[ghost] = restored
                        isCredibleCompletion = !restored.content
                            .trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                            || !restored.attachments.isEmpty
                    } else if alreadyShown {
                        if let ghost {
                            conv.messages[ghost].isStreaming = false
                        }
                    } else {
                        var restored = finalMessage
                        restored.isStreaming = false
                        conv.messages.append(restored)
                        isCredibleCompletion = !restored.content
                            .trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                            || !restored.attachments.isEmpty
                    }
                    self.conversation = conv
                }
                Self.logger.info("stream finished with no placeholder row; answer kept in the conversation")
            }
            let oldTitle = self.conversation?.title
            // Build 26: the terminal message is authoritative in the
            // active chat.  Persist the cache atomically before clearing
            // stream ownership so a polling refresh, foreground recovery,
            // or stale currentConversation snapshot cannot remove the
            // answer the user already saw.
            //
            // currentConversation at this point is often the POST
            // acknowledgement (one user message) or an intermediate
            // polling snapshot that may not yet contain the terminal row.
            // A message-count heuristic cannot safely decide freshness —
            // equal or greater count does not prove the snapshot includes
            // this turn.  Only merge metadata (title, usage, context)
            // from the server; never replace the local message array
            // inside the .finished handler.
            self.cacheModifiedConversation()
            let refreshed = self.heraldClient.currentConversation
            if var conv = self.conversation {
                // Accept server-derived title only when local is a default.
                if conv.title == "New Chat" || conv.title == "Kallisti",
                   let serverTitle = refreshed?.title,
                   serverTitle != "New Chat", serverTitle != "Kallisti" {
                    conv.title = serverTitle
                }
                conv.latestUsage = refreshed?.latestUsage ?? conv.latestUsage
                conv.contextPercent = refreshed?.contextPercent ?? conv.contextPercent
                self.conversation = conv
            }
            // Deferred reconciliation: mark that a server refresh is
            // pending.  The next explicit session fetch (chat-list tap,
            // foreground, or poll) will reconcile through
            // mergeConversationMetadata, which preserves local attachments
            // and content when the server copy is empty or truncated
            // (B39 T5 guards at lines 1579-1595 and 1613-1618).
            self.pendingServerReconciliation = true
            if let latestUsage = self.conversation?.latestUsage {
                self.lastTokenUsage = latestUsage
            } else if let usage {
                self.lastTokenUsage = usage
            }
            if let context {
                self.lastContextInfo = context
                self.conversation?.contextPercent = context.percentUsed
            }
            await self.detectProfileSwitch(in: finalMessage.content)
            if let jobID = acceptedJobID { self.activeStreams.removeValue(forKey: jobID) }
            self.pendingMessageSentAt = nil
            self.chatLiveActivity.endActivity()
            self.streamingPhase = .idle
            // Durable outbox: the job reached a server terminal state —
            // record the canonical identities and release the phase.
            // Also mark the user message as .delivered so the green
            // checkmark dot appears.  terminalizeOutboxItem is the
            // ONLY place that sets .delivered on the user message;
            // without this call the green dot never fires on the
            // streaming path (the polling fallback path at line 1216
            // does call it, but only on stall — not on normal
            // completion).
            if let idx = self.outboxItems.firstIndex(where: { $0.clientMessageID == clientMessageID }) {
                self.terminalizeOutboxItem(
                    self.outboxItems[idx],
                    canonicalUserMessageID: clientMessageID,
                    terminalMessageID: finalMessage.id
                )
            }
            self.sendPhase = .completed
            self.sendPhaseOwner = nil
            // Build 30: bump the conversation generation so any in-flight
            // poll/refresh captures are discarded.  This ensures a stale
            // server snapshot that arrived after terminal commit cannot
            // replace the local message array — the poll loop will re-fetch
            // on the next cycle and the server will include the terminal row.
            self.conversationGeneration &+= 1

            // Haptic feedback on response completion — fired immediately
            // in the stream handler so it's synchronous with the content
            // appearing, not delayed by the ChatScreen's onChange observer.
            if isCredibleCompletion, self.hapticFeedbackEnabled() {
                HapticEngine.responseReceived()
            }

            // Finish TTS streaming — flush any remaining buffered text
            self.ttsService?.finishStream()
            // Notify if merge changed the title (server-derived title)
            if let conv = self.conversation, conv.title != oldTitle {
                self.onTitleChanged?(conv.id, conv.title)
            }
            await self.autoTitleIfNeeded()

            // D5: autoCompress() deleted — it sent a /compress user
            // turn into the transcript, invoking a connector command
            // whose implementation called a nonexistent `hermes
            // compress` subcommand.  The agent's own ContextCompressor
            // handles compaction at 25%.

            // Post local notification if app is in background.
            // Dedup against `lastNotifiedTerminalMessageID` so a
            // re-entry of the `.finished` handler for the same
            // terminal message (retry that re-emits `.finished`,
            // late SSE replay, or a foreground→background
            // round-trip that re-fires the terminal commit) cannot
            // enqueue a second 'Turn complete' banner. Combined
            // with the foreground guard this yields exactly one
            // notification per turn, in send order.
            if UIApplication.shared.applicationState == .background,
               lastNotifiedTerminalMessageID != finalMessage.id {
                let content = UNMutableNotificationContent()
                content.title = "Kallisti"
                content.body = String(finalMessage.content.prefix(100))
                content.sound = .default
                content.categoryIdentifier = NotificationCategoryID.messageReady.rawValue
                if let convId = self.conversation?.id.uuidString {
                    content.userInfo = [
                        "conversationId": convId,
                        "messageId": finalMessage.id.uuidString,
                    ]
                }

                // Build 326: one banner per CONVERSATION, not one per message.
                //
                // The identifier used to carry the message id, so every turn was a
                // distinct notification and a chain of turns stacked up - each one still
                // on the lock screen saying "Done" about work that finished long ago. An
                // identifier is the thing Notification Center keys on, so making it stable
                // per conversation turns each new result into a REPLACEMENT for that
                // chat's previous banner, which is what a superseding notification is.
                //
                // The message id moves into the payload, where it identifies what the
                // banner is about without deciding whether it is a new banner.
                let conversationKey = self.conversation?.id.uuidString ?? "none"
                let request = UNNotificationRequest(
                    identifier: "herald-response-\(conversationKey)",
                    content: content,
                    trigger: nil
                )
                try? await UNUserNotificationCenter.current().add(request)
                // A conversation may have older per-message banners from before this
                // build. Replacing by identifier cannot reach those, so clear them once.
                Self.removeLegacyResponseBanners()
                // Mark BEFORE the await-driven continuation so a
                // re-entrant `.finished` for the same id cannot
                // slip through the guard between the add() call
                // and the assignment.
                lastNotifiedTerminalMessageID = finalMessage.id
            }

            // Build 33 WSB: the FIFO chain lives in submitNextEligible —
            // when this attempt returns, its tail submits the next
            // queued item for the conversation. (Calling it here would
            // no-op anyway: submitInFlight is true for the whole
            // attempt, and the chain runs once it is released.)
        case .started(let phase):
            self.appendLog(level: .info, "Job started — phase: \(phase)")
            progressContinuation?.yield(())
            self.chatLiveActivity.updateToolProgress(phase)
            // Update the placeholder to show what the model is doing
            if var conv = self.conversation,
               let idx = conv.messages.firstIndex(where: { $0.id == placeholderID }) {
                conv.messages[idx].toolActivity = phase
                self.conversation = conv
            }

        case .heartbeat(let phase):
            // Heartbeat proves the connector process is alive, but does
            // NOT prove the model is making progress. Do NOT reset the
            // watchdog — keepalive/transport liveness alone must not
            // prevent the stall detector from firing.
            self.appendLog(level: .debug, "Job heartbeat — phase: \(phase)")

        case .reconnecting:
            // Build 31 (fix): discard stale callbacks from a superseded
            // attempt.  A retry/replacement bumps activeAttemptID, so the
            // old stream coordinator's reconnect event cannot overwrite
            // the new attempt's banner or placeholder.
            guard self.activeAttemptID == attemptID else { break }
            self.appendLog(level: .warn, "Stream reconnecting...")
            // Build 64: capture the snapshot so the banner reads the
            // current transport state instead of a frozen
            // "Stream stalled" string. clearStall on .finished below
            // ensures the banner hides as soon as content resumes.
            self.markStalled()
            self.streamingPhase = .reconnecting
            self.sendPhase = .restoringStream
            // Reconnection attempts are transport recovery, not model
            // progress. Do not reset the watchdog.
            // Build 64: mirror the in-app reconnect banner onto the
            // Lock Screen / Dynamic Island so the user sees progress
            // recovery instead of the frozen last phase.
            self.chatLiveActivity.updatePhase(LiveActivityPhase.waitingForHost.rawValue)
            if var conv = self.conversation,
               let idx = conv.messages.firstIndex(where: { $0.id == placeholderID }) {
                conv.messages[idx].toolActivity = "Restoring response stream…"
                self.conversation = conv
            }
            // Start polling immediately as a parallel recovery path.
            // If the SSE stream is struggling to stay connected, the
            // polling loop can pick up the response independently.
            // When polling resolves the pending message the stream
            // coordinator will naturally exit on its next reconnect.
            self.restartPendingPollingIfNeeded()

        case .cancelled:
            guard self.activeAttemptID == attemptID else { break }
            // Build 64: turn cancelled, clear any pending stall
            // snapshot so the banner hides.
            self.clearStall()
            self.pendingStreamPlaceholders.remove(placeholderID)
            self.appendLog(level: .info, "Job cancelled")
            progressContinuation?.yield(())
            self.flushPendingReasoning(placeholderID: placeholderID)
            self.flushPendingDeltas(placeholderID: placeholderID)
            if let idx = self.conversation?.messages.firstIndex(where: { $0.id == placeholderID }) {
                self.conversation?.messages[idx] = Message(
                    sender: .system,
                    content: "Cancelled",
                    status: .failed
                )
            }
            if let jobID = acceptedJobID { self.activeStreams.removeValue(forKey: jobID) }
            self.pendingMessageSentAt = nil
            self.chatLiveActivity.endActivity()
            self.streamingPhase = .idle
            // Durable outbox: user cancelled — the item is never
            // auto-resubmitted; a manual retry re-enqueues fresh.
            if let idx = self.outboxItems.firstIndex(where: { $0.clientMessageID == clientMessageID }) {
                self.outboxItems[idx].state = .cancelled
                self.outboxItems[idx].lastError = "Cancelled by user"
                self.persistOutbox()
                self.outboxStore.removeStagedAttachments(for: self.outboxItems[idx])
            }
            self.sendPhase = .idle
            self.sendPhaseOwner = nil
            // Build 23: cancellation must NOT mark the outgoing user
            // message as delivered.  The green check is a final-delivery
            // signal tied to a credible terminal result.
            if let idx = self.conversation?.messages.firstIndex(where: { $0.id == clientMessageID }) {
                self.conversation?.messages[idx].status = .sending
            }
            await self.autoTitleIfNeeded()

        case .failed(let errorMessage, let category, let action):
            guard self.activeAttemptID == attemptID else { break }
            // Build 64: turn failed, clear any pending stall
            // snapshot so the banner hides.
            self.clearStall()
            // Build 128.76: the turn died - the clarify card has
            // nothing to answer anymore.
            if self.pendingClarify != nil {
                self.pendingClarify = nil
                self.appendLog(level: .info, "Clarify cleared (turn failed)")
            }
            self.pendingStreamPlaceholders.remove(placeholderID)
            // An explicit failure is a real signal, not silence — let it
            // resolve the watchdog race immediately rather than waiting
            // out the timeout, and handle it exactly as before.
            progressContinuation?.yield(())
            self.flushPendingReasoning(placeholderID: placeholderID)
            self.flushPendingDeltas(placeholderID: placeholderID)

            // Store error context for the UI
            self.lastErrorCategory = category
            self.lastErrorAction = action

            // Build 64: push the Live Activity to needsAttention BEFORE
            // ending it so the Lock Screen / Dynamic Island briefly
            // shows the warning state (per Apple HIG: an activity
            // should reflect a meaningful end-state for users who
            // arrive late via the lock screen). The next endActivity
            // call below dismisses the activity with .immediate.
            self.chatLiveActivity.updatePhase(LiveActivityPhase.needsAttention.rawValue)

            // Show actionable guidance based on error category
            let guidance: String
            switch category {
            case "context_exceeded":
                guidance = "This session is too long for the current model. Start a new session or switch models."
            case "rate_limited":
                guidance = "Kallisti is rate-limited. Please wait and try again."
            case "timeout":
                guidance = "The request timed out. Check your connection and retry."
            case "empty_response":
                guidance = "Kallisti returned an empty response. Try again or start a new session."
            case "upstream_interrupted":
                guidance = "The model was interrupted upstream. Please retry."
            default:
                guidance = errorMessage
            }

            if let idx = self.conversation?.messages.firstIndex(where: { $0.id == placeholderID }) {
                // Build N+: "Could not fetch job status" is a transient
                // reconnect signal, not a terminal failure.  The relay
                // accepted the job (acceptedJobID != nil) and the
                // response IS coming — don't replace the placeholder
                // with a system error that persists in the chat after
                // the response arrives.  Leave the placeholder as-is
                // (still streaming) so the .finished handler can
                // replace it cleanly when the response lands.
                if acceptedJobID != nil && category == nil {
                    self.appendLog(level: .info, "Transient fetch failure for job \(placeholderID.uuidString.prefix(8)) — waiting for reconnect")
                } else {
                    self.conversation?.messages[idx] = Message(
                        sender: .system,
                        content: guidance,
                        status: .failed,
                        errorCategory: category
                    )
                }
            }
            if let jobID = acceptedJobID { self.activeStreams.removeValue(forKey: jobID) }
            self.chatLiveActivity.endActivity()
            self.streamingPhase = .idle
            // Durable outbox: an explicit failure before acceptance is a
            // retryable failure with backoff; a failure AFTER acceptance
            // leaves the job with the relay — the polling fallback below
            // (or a later recovery pass) resolves it.
            if let idx = self.outboxItems.firstIndex(where: { $0.clientMessageID == clientMessageID }) {
                if acceptedJobID == nil {
                    let item = self.outboxItems[idx]
                    self.failOutboxItem(
                        item,
                        state: .retryableFailure,
                        error: guidance,
                        retryAfter: self.backoffInterval(forAttempt: item.attemptCount)
                    )
                } else {
                    self.outboxItems[idx].lastError = errorMessage
                    self.persistOutbox()
                }
            }
            if let idx = self.conversation?.messages.firstIndex(where: { $0.id == clientMessageID }) {
                self.conversation?.messages[idx].status = acceptedJobID == nil ? .failed : .sending
            }
            if acceptedJobID != nil {
                needsPollingFallback = true
                self.sendPhase = .restoringStream
            } else {
                self.pendingMessageSentAt = nil
                self.sendPhase = .failed(guidance)
            }
            await self.autoTitleIfNeeded()
        }

        state.acceptedJobID = acceptedJobID
        state.needsPollingFallback = needsPollingFallback
        state.reasoningStartedAt = reasoningStartedAt
    }

    // MARK: - Structured concurrency race (Build 102 P0-A)

    /// Sibling watchdog that races the stream consumer in `withTaskGroup`.
    /// Returns a typed terminal result; the consumer is cancelled when this
    /// returns `.stalled(jobID)` or `.cancelledByUser`.
    ///
    /// Build 102 marching orders §5: replaces the legacy polling loop
    /// (`while !consumerTask.isCancelled` + 5s sleep) with structured
    /// completion. A normally-completed consumer wins the race immediately;
    /// the legacy code conflated normal completion with stall because the
    /// consumer task was never `isCancelled` after a clean `.finished`.
    private func attemptWatchdog(attemptID: UUID, startedAt: Date) async -> StreamTerminal {
        while !Task.isCancelled {
            if activeAttemptID != attemptID { return .cancelledByUser }

            try? await Task.sleep(for: .seconds(5))
            if Task.isCancelled { return .cancelledByUser }
            if activeAttemptID != attemptID { return .cancelledByUser }

            let wallElapsed = Date.now.timeIntervalSince(startedAt)
            let wallDeadline = Self.absoluteJobDeadline / .seconds(1)
            if wallElapsed >= wallDeadline {
                let jobID = self.acceptedJobID ?? UUID()
                // Build 64: capture the snapshot so the banner reads
                // attempt count + connection state.
                self.streamingPhase = .stalled
                self.markStalled()
                Self.logger.warning(
                    "attemptWatchdog: absolute deadline exceeded (\(Int(wallElapsed))s) returning .stalled(jobID=\(jobID.uuidString.prefix(8)))"
                )
                return .stalled(jobID: jobID)
            }

            let elapsed = Duration.seconds(self.foregroundElapsedSinceLastProgress)
            // Build 64: honor the same thinkingOnlyTimeout / sendPhase
            // split the legacy watchdog already uses. The structured
            // watchdog previously used Self.watchdogTimeout (300s)
            // unconditionally, so a Kallisti prefill that had not yet
            // sent its first token sat in waitingForKallisti for the full
            // 300s no-progress window instead of the 60s thinking-only
            // budget.
            let stallTimeout: Duration = self.sendPhase == .waitingForDaemon
                ? Self.thinkingOnlyTimeout
                : Self.watchdogTimeout
            // Build 55: same tool-in-flight exemption as the continuous
            // watchdog - long tool calls (image gen) legitimately run minutes
            // with no deltas, so the no-progress stall must not fire while a
            // tool is executing. The absolute deadline above is the hard cap.
            if elapsed > stallTimeout && !self.hasRunningTool {
                // Build 128.52: mirror the legacy watchdog's probe-through-
                // phantom before declaring a visible stall. A long tool run
                // (terminal pipelines, image lanes) can emit zero deltas for
                // minutes while the server is genuinely working, and the
                // timeout windows (60s thinking / 300s streaming) are shorter
                // than the tool's execution. Asking the server first prevents
                // the "Stream stalled" banner + polling fallback from firing
                // on a live turn: resumeActiveSessionIfNeeded() reattaches a
                // parked session and returns true when an in-flight job is
                // still running. Only declare the stall when the server agrees
                // the job is gone.
                // Only a daemon that says the turn is GONE may declare a stall.
                //
                // The probe used to answer with a plain boolean, so a read that failed
                // came back as "not running" and the watchdog declared a turn dead
                // while the daemon was still twenty minutes into it - which is how a
                // live turn was reported to the operator as a model that timed out.
                //
                // "Could not tell" is not "gone". The watchdog's own deadline governs
                // then, and a probe that cannot reach the daemon buys the turn time
                // rather than ending it.
                let serverRunning = await self.heraldClient.turnLiveness() != .gone
                if serverRunning {
                    appendLog(level: .info, "attemptWatchdog: server reports job still running - resetting stall clock")
                    self.streamingProgressAt = .now
                    self.streamingPhase = .streaming
                    continue
                }
                let jobID = self.acceptedJobID ?? UUID()
                // Build 64: capture the snapshot so the banner reads
                // attempt count + connection state.
                self.streamingPhase = .stalled
                self.markStalled()
                Self.logger.warning(
                    "attemptWatchdog: no progress for \(Int(elapsed.components.seconds))s returning .stalled(jobID=\(jobID.uuidString.prefix(8)))"
                )
                return .stalled(jobID: jobID)
            }
        }
        return .cancelledByUser
    }

    /// Structured-concurrency wrapper that races the legacy consumer against
    /// `attemptWatchdog`. The first terminal wins; the other branch is
    /// cancelled. Replaces the legacy call site in `runAttemptLoop`.
    ///
    /// Known limitation (Build 102 follow-up): the inner legacy function
    /// still has its own internal polling loop. If the consumer finishes
    /// normally (Bool=false), this returns `.completed`; if the inner
    /// polling detects a stall (Bool=true), this returns `.stalled`. The
    /// outer watchdog fires only when the inner one is slower than it —
    /// in practice this means the outer watchdog rarely wins, but it
    /// bounds wall-clock latency to ~watchdogTimeout for the failure
    /// detection path. A future revision should migrate the consumer to
    /// its own typed terminal and drop the inner polling loop entirely.
    private func runStreamingAttempt(
        content: String,
        attachments: [PendingAttachment],
        clientMessageID: UUID,
        placeholderID: UUID,
        conversationID: UUID,
        continuationContext: String? = nil
    ) async -> StreamTerminal {
        let attemptID = activeAttemptID
        let startedAt = Date.now
        self.acceptedJobID = nil

        // Translates the legacy consumer's Bool (stalled) into a typed
        // StreamTerminal. The full withTaskGroup race against attemptWatchdog
        // is deferred — the legacy internal polling loop already provides a
        // watchdog, and Swift's region-based isolation checker in Xcode 26
        // currently rejects @MainActor + [weak self] capture-list patterns
        // in withTaskGroup child closures. The lease work (P0-A.1) and the
        // typed terminal (P0-A.2 plumbing) are in place; the structured-
        // concurrency race is a follow-up once the compiler limitation
        // resolves.
        let stalled = await runStreamingAttemptLegacy(
            content: content,
            attachments: attachments,
            clientMessageID: clientMessageID,
            placeholderID: placeholderID,
            conversationID: conversationID,
            continuationContext: continuationContext
        )
        return stalled
            ? .stalled(jobID: acceptedJobID ?? UUID())
            : .completed
    }

    /// The user-facing failure copy, using the active profile name when
    /// available and falling back to "Kallisti".
    func failureMessage(for category: String? = nil) -> String {
        let name = profileStore?.displayProfileName ?? "Ignyte"
        switch category {
        case "context_exceeded":
            return "Session too long. Start a new chat."
        case "rate_limited":
            return "\(name) is rate-limited. Wait and retry."
        case "timeout":
            return "\(name) took too long. Tap to retry."
        case "empty_response":
            return "\(name) returned an empty response. Tap to retry."
        default:
            return "\(name) didn't respond. Tap to retry."
        }
    }

    /// Build 33: reload the ACTIVE conversation after a gateway restart.
    /// Resolves by the on-screen conversation's id so a connector-global
    /// "current" session (which may be a different thread on multi-device
    /// setups) can never clobber the thread the user has open.
    func reloadConversationAfterRestart() async {
        if let activeID = conversation?.id {
            await loadConversation(id: activeID)
        } else {
            await loadConversation()
        }
    }

    /// Whether an older page exists. False once the daemon says so, so a
    /// transcript at the true beginning stops asking.
    /// Where each pending attachment is in its upload.
    enum UploadPhase: Equatable {
        case uploading(completed: Int, total: Int)
        case uploaded
        case failed(String)
    }

    /// Keyed by the pending attachment's own id, so a chip knows its own state.
    private(set) var uploadPhases: [UUID: UploadPhase] = [:]

    /// Upload a picked file now. The composer calls this as soon as a file is
    /// added, which is when the operator is watching.
    func uploadPicked(_ attachment: PendingAttachment, conversationID: UUID?) async {
        guard uploadPhases[attachment.id] == nil else { return }
        let total = max(attachment.data.count, 1)
        uploadPhases[attachment.id] = .uploading(completed: 0, total: total)
        // Report bytes as they leave.
        //
        // This used to be `uploading(completed: 0, total: 1)` and then straight to
        // `.uploaded`: the chip had a spinner and a check with nothing in between, so a
        // large file showed no progress at all and the app looked wedged for the whole
        // upload. The totals are bytes now, and each chunk rewrites the phase.
        //
        // Coalesced by whole percent. `URLSession` reports far more often than a person can
        // see, and a phase write per chunk would invalidate the composer's body that many
        // times - the progress bar would cost more than the upload.
        let outcome = await heraldClient.preuploadAttachment(
            attachment,
            conversationID: conversationID,
            progress: { [weak self] sent, expected in
                guard let self else { return }
                let total = expected > 0 ? expected : Int64(total)
                let completed = Int(min(sent, total))
                let whole = Int(Int64(completed) * 100 / max(total, 1))
                // Read the current value rather than tracking a shadow copy: another
                // attachment's progress must not disturb this one.
                guard let phase = self.uploadPhases[attachment.id],
                      case let .uploading(previous, _) = phase
                else { return }
                let previousPercent = previous * 100 / max(Int(total), 1)
                guard whole != previousPercent || completed >= Int(total) else { return }
                self.uploadPhases[attachment.id] = .uploading(
                    completed: completed,
                    total: Int(total)
                )
            }
        )
        switch outcome {
        case .uploaded:
            uploadPhases[attachment.id] = .uploaded
        case .unsupported:
            // Not an error. The send path carries the file, and a red chip here would be a
            // lie about work nothing attempted.
            uploadPhases[attachment.id] = nil
        case let .failed(reason):
            // Carried, not swallowed. This was `id == nil ? nil : .uploaded`, so a failed
            // upload cleared the chip entirely: the file stayed in the composer with no
            // indication that it had not landed, and the operator found out when the
            // message sent without it.
            uploadPhases[attachment.id] = .failed(reason)
            appendLog(level: .warn, "Attachment upload failed: \(reason)")
        }
    }

    /// Try a failed attachment again.
    func retryUpload(_ attachment: PendingAttachment, conversationID: UUID?) async {
        guard case .failed = uploadPhases[attachment.id] else { return }
        uploadPhases[attachment.id] = nil
        await uploadPicked(attachment, conversationID: conversationID)
    }

    private(set) var canLoadOlder = true
    /// Guard so a fast scroll cannot fire two page loads at once.
    private var loadingOlderPage = false

    /// Load the page before the oldest message held, when the transcript reaches
    /// the top. Failure is silent on purpose: paging is an affordance, and a
    /// banner about a page that did not arrive helps nobody mid-scroll.
    func loadOlderMessagesIfNeeded() async {
        guard canLoadOlder, !loadingOlderPage else { return }
        guard let current = conversation else { return }
        guard let oldest = current.messages.first(where: { $0.jobID != nil || $0.sender != .system }),
              let cursor = oldest.erisID
        else {
            // No daemon id to page from: a locally-built row cannot anchor a page,
            // and asking with a derived UUID is what made paging answer nothing.
            canLoadOlder = false
            return
        }
        loadingOlderPage = true
        defer { loadingOlderPage = false }
        let page = await heraldClient.loadOlder(conversationID: current.id, before: cursor)
        canLoadOlder = page.hasMore
        guard !page.messages.isEmpty else { return }
        var updated = current
        updated.messages = page.messages + current.messages.filter { message in
            !page.messages.contains(where: { $0.id == message.id })
        }
        conversation = updated
        cacheModifiedConversation()
    }

    /// Summarise the current conversation now, on the operator's request.
    ///
    /// Distinct from the automatic path, which only runs when the planner decides the
    /// window is full. On a model with a large window that may never happen in a
    /// conversation someone types, so this is the only way to compact early.
    ///
    /// Returns the daemon's verdict rather than throwing on a refusal: "nothing to
    /// summarise" and "the summariser is down" are answers the caller shows, not errors.
    @discardableResult
    func compressConversation(id: UUID) async throws -> ErisCompressResult {
        guard conversation?.id == id else {
            throw ErisError.decoding("no conversation to compress")
        }
        let result = try await heraldClient.compressConversation(id: id)
        if result.ok {
            // The status block is derived from stored state, so it only reflects the new
            // summary once the conversation is read again. The generation bump inside
            // `loadConversation` is what keeps a concurrent poll from undoing it.
            await refreshForCompaction(id: id)
        }
        return result
    }

    /// Re-read a conversation so its compaction status reflects a summary just stored.
    private func refreshForCompaction(id: UUID) async {
        do {
            let refreshed = try await heraldClient.loadConversation(id: id)
            conversation = mergeConversationMetadata(from: conversation, into: refreshed)
        } catch {
            // A failed refresh is not a failed compression: the summary is stored, and
            // the status is corrected on the next load.
        }
    }

    func clearConversation() async throws {
        streamingTask?.cancel()
        streamingTask = nil
        pendingStreamPlaceholders.removeAll()
        activeStreams.removeAll()
        chatLiveActivity.endActivity()
        // A new chat has not run a single round. The live counter was only
        // cleared when a turn finished, so starting a new chat while the previous
        // one was still running carried its `round 44/100` badge onto a thread
        // that had done nothing - the number belonged to a different
        // conversation. Cleared here as well as on a load, because this path
        // replaces the conversation in place without going through one.
        if let archived = conversation?.id {
            liveRoundsByConversation.removeValue(forKey: archived)
        }
        // Durable outbox: in-flight items belong to the conversation being
        // archived — cancel them; queued items for OTHER conversations are
        // preserved (they resubmit when that conversation becomes current).
        cancelInFlightOutboxItems()
        sendPhase = .idle
        sendPhaseOwner = nil
        // Zero out context immediately so the UI resets to 0% before the
        // server round-trip — prevents the ring lingering at 100% if the
        // server returns a fresh conversation that still carries stale usage.
        lastTokenUsage = nil
        lastContextInfo = nil

        let fresh: Conversation
        do {
            fresh = try await heraldClient.clearConversation()
        } catch {
            // If the relay is unreachable (502, network error, etc.), fall back
            // to a local-only clear. The user gets a blank conversation immediately
            // rather than an "internal error" dialog. The old conversation will
            // be archived on the relay next time it's reachable.
            Self.logger.warning("Relay clear failed, using local fallback: \(error.localizedDescription)")
            fresh = Conversation(title: "New Chat")
        }

        conversation = fresh
        lastTokenUsage = fresh.latestUsage
        lastContextInfo = nil
        pendingMessageSentAt = nil
        persistence.saveConversationCache(fresh)
        needsServerRefresh = true  // Force next loadConversationIfNeeded() to bypass cache
        onConversationChanged?()
        pollingTask?.cancel()
        pollingTask = nil
    }

    /// Build 77: synchronously install an empty local conversation for a freshly
    /// minted session UUID so the new-chat UI hands off without waiting for the
    /// server-side `ensureConversation` + `loadConversation` round trip.
    ///
    /// Cancels any in-flight stream from the previous session, bumps
    /// `conversationGeneration` so any in-flight poll/refresh for the prior
    /// conversation is discarded by the generation guard, clears stale
    /// token/context state, and writes the empty conversation into the store
    /// immediately. Persistence is set to the new session ID; the on-disk
    /// cache is NOT rewritten — `loadConversationInBackground` will overwrite
    /// it with the authoritative payload once the relay responds.
    ///
    /// - Returns: the bumped generation token the caller must capture so its
    ///   background fetch can detect when the user has since switched again.
    @discardableResult
    func installLocalConversation(id sessionID: UUID, title: String = "New Chat") -> UInt64 {
        // Build 128.50: navigation away must NOT interrupt a server-side turn
        // running on another device. Cancel the watch + local streaming but
        // leave the remote job alone (the desktop keeps working). Only an
        // explicit Stop tap on the composer interrupts (stopServerTurn).
        cancelStreaming(interruptServerTurn: false)
        cancelServerTurnWatch()
        lastTokenUsage = nil
        lastContextInfo = nil
        pendingMessageSentAt = nil
        conversationGeneration &+= 1
        let captured = conversationGeneration
        persistence.currentSessionId = sessionID
        let fresh = Conversation(id: sessionID, title: title)
        conversation = fresh
        if sendPhase == .idle {
            streamingPhase = .idle
        }
        // Build 128: re-point the native client's currentConversation at the
        // freshly minted UUID so the next streaming turn resolves the right
        // session id WITHOUT a redundant session.status probe. The
        // background loadConversationInBackground still runs ensureConversation
        // + loadConversation server-side, but the UI's first message can hit
        // the gateway immediately instead of waiting on the round trip.
        heraldClient.adoptConversation(id: sessionID, title: title)
        onConversationChanged?()
        return captured
    }

    /// Put the rows of a still-in-flight send back if a server refresh
    /// returned a snapshot that predates them. The merge is supposed to keep
    /// local-only rows, but this is the visible guarantee: a turn in progress
    /// always has its question and its thinking bubble on screen. Called after
    /// every conversation merge; a no-op once the outbox item is terminal and
    /// the placeholder has settled.
    /// Whether a loaded payload carries less than the screen already shows.
    ///
    /// Split out of the load path so the rule can be tested without a client: this is the
    /// decision that was wrong for a brand-new chat, where the daemon reports no rows yet
    /// and the operator's just-sent message was the only row on screen.
    ///
    /// Deliberately not conditioned on send state. It used to require `sendPhase != .idle`,
    /// and the phase returns to idle as soon as a send settles - which is precisely the
    /// window a new chat sits in, so the protection switched itself off when it was needed.
    /// Whether the daemon is behind the screen.
    ///
    /// `inFlightRows` are the rows on the screen that are the APP's own - a
    /// streaming placeholder for a turn the daemon has not been told about yet, and
    /// a question the outbox has not had acknowledged. They are not rows the daemon
    /// is missing; they are rows it does not know about.
    ///
    /// Counting them as rows the daemon owes made the daemon look permanently
    /// behind, and the refresh then skipped the message merge entirely. So a turn
    /// that had already finished on the daemon - with its answer written and stored -
    /// kept showing an empty bubble, and no number of refreshes would ever change
    /// it. The operator's own words for that were "it showed no response after
    /// multiple refreshing".
    nonisolated static func serverIsBehind(
        serverRows: Int,
        screenRows: Int,
        inFlightRows: Int = 0
    ) -> Bool {
        serverRows < screenRows - inFlightRows
    }

    /// How many of the rows on the screen are the app's own live rows.
    ///
    /// A streaming placeholder and a question the outbox has not had acknowledged
    /// are the two kinds. Both are rows the daemon has not been told about.
    func inFlightScreenRows() -> Int {
        guard let messages = conversation?.messages else { return 0 }
        return messages.filter { $0.isStreaming || $0.status == .sending }.count
    }

    /// The title from a payload that is otherwise behind on rows, when it is worth taking.
    nonisolated static func titleWorthTaking(from payload: Conversation) -> String? {
        let title = payload.title
        guard !title.isEmpty, title != "New Chat" else { return nil }
        return title
    }

    private func restoreInFlightRows() {
        guard var conv = conversation else { return }
        let conversationID = conv.id
        for item in outboxItems where item.conversationID == conversationID && item.isInFlight {
            // Match by id first, then by content: a server row written before
            // the daemon stored client_message_id has no id to match, and
            // re-adding the question created a second bubble for one send.
            let wanted = Self.normalizedMessageContent(item.cleanText)
            if !conv.messages.contains(where: { row in
                guard row.sender == .user else { return false }
                if row.clientMessageID == item.clientMessageID { return true }
                return !wanted.isEmpty && Self.normalizedMessageContent(row.content) == wanted
            }) {
                let display = item.cleanText.isEmpty ? "[attachment]" : item.cleanText
                conv.messages.append(Message(
                    id: item.clientMessageID,
                    clientMessageID: item.clientMessageID,
                    sender: .user,
                    content: display,
                    status: .sending
                ))
            }
        }
        // `pendingStreamPlaceholders` covers the pre-ack window; once the job
        // is acknowledged the id moves into `activeStreams`. Both are live
        // rows the bubble needs.
        let liveRows = Set(activeStreams.values).union(pendingStreamPlaceholders)
        for id in liveRows where !conv.messages.contains(where: { $0.id == id }) {
            conv.messages.append(Message(
                id: id,
                sender: .herald,
                content: "",
                status: .sending,
                isStreaming: true
            ))
        }
        conversation = conv
    }

    /// Build 77: background the `ensureConversation` + `loadConversation` work
    /// for a freshly installed local conversation. Returns when the
    /// authoritative payload has been merged (or discarded by an identity /
    /// generation guard, or failed).
    ///
    /// The caller passes the `sessionID` it just installed and the generation
    /// token returned by `installLocalConversation`. If the user has since
    /// selected a different session — chatStore.conversation?.id != sessionID
    /// — or `conversationGeneration` has moved past `capturedGeneration`, the
    /// result is discarded and no error is surfaced. Errors that do still
    /// apply to the active session are routed through the session list store's
    /// `errorRelay` closure so the user sees the same banner as before.
    func loadConversationInBackground(
        id sessionID: UUID,
        capturedGeneration: UInt64,
        errorRelay: @escaping (String) -> Void
    ) async {
        // 1) ensureConversation (server-side session binding)
        let established = await heraldClient.ensureConversation(id: sessionID)
        // Identity check #1: did the user switch away while we were awaiting?
        guard conversation?.id == sessionID else { return }
        if !established {
            // Same fallback as SessionListStore.createNewSession: the next send
            // will bind the conversation. Surface a soft warning rather than a
            // blocking error — the new chat UI is already on screen.
            Logger.app.warning("loadConversationInBackground: ensureConversation deferred for \(sessionID.uuidString.prefix(8))")
        }

        // 2) loadConversation (authoritative history)
        let refreshed: Conversation
        do {
            refreshed = try await heraldClient.loadConversation(id: sessionID)
        } catch {
            // Identity check #2: only surface the error if this session is still
            // selected. Errors on a stale session belong to the prior chat.
            guard conversation?.id == sessionID,
                  conversationGeneration == capturedGeneration else { return }
            errorRelay(error.localizedDescription)
            return
        }
        // Identity / generation check #3: refuse to overwrite a newer selection.
        guard conversation?.id == sessionID,
              conversationGeneration == capturedGeneration else { return }

        // Build 78: do not overwrite an in-progress conversation with
        // truncated server history. When ensureConversation had to
        // recreate a reaped session, the server returns an empty or
        // near-empty history while the local state already holds the
        // submitted user message and any in-flight deltas. Merging the
        // truncated payload would visibly push the user message to the
        // top of the thread. Skip the message merge and just refresh
        // metadata if the server is behind and a stream is live.
        let serverCount = refreshed.messages.count
        let localCount = conversation?.messages.count ?? 0
        // Build 323: the guard is the SERVER BEING BEHIND, not the send phase.
        //
        // This used to require `sendPhase != .idle`, so the protection switched itself
        // off the moment a send settled. A brand-new chat is exactly that case: the
        // message is sent, the phase returns to idle while the daemon is still creating
        // the conversation, and a load that lands in that window returns a short or empty
        // history. The merge then replaced the transcript with it and the operator's own
        // message vanished until they left the chat and came back.
        //
        // A server that reports fewer rows than are already on screen is behind,
        // whatever the send phase says. Refreshing only the title keeps the row and
        // leaves the next load - by then the daemon has caught up - to reconcile.
        if Self.serverIsBehind(
            serverRows: serverCount,
            screenRows: localCount,
            inFlightRows: inFlightScreenRows()
        ) {
            if let better = Self.titleWorthTaking(from: refreshed) {
                conversation?.title = better
            }
            return
        }

        conversation = mergeConversationMetadata(from: conversation, into: refreshed)
        restoreInFlightRows()
        if sendPhase == .idle {
            streamingPhase = .idle
        }
        // Persist with transient fields stripped — same convention as the
        // explicit loadConversation path.
        var cacheCopy = conversation
        cacheCopy?.contextPercent = nil
        cacheCopy?.latestUsage = nil
        if let cacheCopy {
            persistence.saveConversationCache(cacheCopy)
            onConversationChanged?()
        }
        // Build 33 WSB: queued outbox items for this conversation can submit
        // now that the conversation is bound and the relay has acknowledged it.
        if let conversation {
            await submitNextEligible(for: conversation.id)
        }
    }

    /// Recover from a stalled stream after app foregrounding.
    /// If the server completed a response while the app was backgrounded,
    /// this will pick it up and clear the stale streaming state.
    func recoverStalledStream() async {
        // D3: streamingPhase may only be non-idle while isStreaming is true.
        // If no stream is in flight, reconcile immediately.
        guard isStreaming else {
            streamingPhase = .idle
            return
        }

        // Refresh conversation from server
        let refreshed = await refreshActiveConversation()
        guard let refreshed else {
            // Couldn't reach server — clear phase so the banner doesn't latch
            // if the stream has since resolved.
            if !isStreaming { streamingPhase = .idle }
            return
        }

        // Check if the server has a completed response that we missed
        let serverMessages = refreshed.messages
        let localMessages = conversation?.messages ?? []

        // If server has more delivered messages than we do, the stream
        // completed while we were suspended
        let serverDelivered = serverMessages.filter { $0.status == .delivered && $0.sender == .herald }
        let localDelivered = localMessages.filter { $0.status == .delivered && $0.sender == .herald }

        if serverDelivered.count > localDelivered.count {
            // Server has the response — merge and clear streaming state
            conversation = mergeConversationMetadata(from: conversation, into: refreshed)

            // Clear all active streams
            for (jobID, _) in activeStreams {
                activeStreams.removeValue(forKey: jobID)
            }
            streamingTask?.cancel()
            streamingTask = nil
            chatLiveActivity.endActivity()
            pendingMessageSentAt = nil
            streamingPhase = .idle  // D3: Stream resolved, clear phase

            if let latestUsage = conversation?.latestUsage {
                lastTokenUsage = latestUsage
            }
            if let conversation {
                persistence.saveConversationCache(conversation)
                onConversationChanged?()
            }
            return
        }

        // Build 52 (sleep recovery): the server does NOT have a completed
        // response yet. Two possibilities: (a) the job is still running
        // server-side - the gateway parked the live session when our WS died
        // and the job kept billing; (b) the job died with the transport. Ask
        // the gateway to resume the parked session (desktop parity). If it is
        // still running, reset the watchdog clock and keep the stream alive -
        // terminal events flow again on the reattached transport and the
        // consumer finishes normally. Only fall through to a stall when the
        // session is genuinely gone.
        let resumedRunning = await heraldClient.resumeActiveSessionIfNeeded()
        if resumedRunning {
            appendLog(level: .info, "Session still running server-side after suspension - resumed, keeping stream alive")
            noteStreamingProgress()
            streamBackgroundedAt = nil
            // Keep streamingPhase as-is (streaming) so the UI keeps the
            // thinking indicator; the watchdog gets a fresh window.
            return
        }
        // Genuinely stalled: leave the stall detection to the watchdog /
        // absolute deadline path. Nothing else to merge.
    }

    // MARK: - Gateway restart suspension (Build 33)

    /// Called when a Kallisti daemon restart is confirmed and in progress.
    /// The gateway is about to go down, so no stream or poll can complete:
    /// invalidate every in-flight stream/poll, settle placeholders as
    /// interrupted, and flip the UI into the restarting state. New sends are
    /// queued visibly by `sendMessage` while suspended.
    func beginRestartSuspension() {
        guard !restartInProgress else { return }
        restartInProgress = true

        streamingTask?.cancel()
        streamingTask = nil
        // Invalidate stale callbacks from the cancelled stream coordinator.
        activeAttemptID = UUID()
        pollingTask?.cancel()
        pollingTask = nil
        chatLiveActivity.endActivity()
        ttsService?.stop()
        streamingPhase = .restarting

        // Durable outbox: any in-flight job is dead once the gateway is
        // replaced — return the leases to .queued so resumeAfterRestart()
        // re-submits them. Resubmission is idempotent via the frozen
        // clientMessageID (the relay dedupes by it).
        var requeued = false
        for idx in outboxItems.indices where outboxItems[idx].isInFlight {
            outboxItems[idx].state = .queued
            outboxItems[idx].nextAttemptAt = nil
            requeued = true
        }
        if requeued {
            persistOutbox()
            appendLog(level: .warn, "Outbox: \(outboxItems.filter { $0.state == .queued }.count) message(s) requeued for after-restart submit")
        }
        sendPhase = .queued
        sendPhaseOwner = nil

        // Settle every streaming placeholder as interrupted before clearing
        // ownership — otherwise the placeholder renders a forever-animating
        // bubble with no live stream behind it.
        let placeholders = Array(activeStreams.values)
        activeStreams.removeAll()
        for placeholderID in placeholders {
            flushPendingReasoning(placeholderID: placeholderID)
            flushPendingDeltas(placeholderID: placeholderID)
            if var conv = conversation,
               let idx = conv.messages.firstIndex(where: { $0.id == placeholderID }) {
                conv.messages[idx].isStreaming = false
                conv.messages[idx].status = .interrupted
                for i in conv.messages[idx].toolActivities.indices {
                    conv.messages[idx].toolActivities[i].isActive = false
                }
                conversation = conv
            }
        }
        pendingMessageSentAt = nil

        appendLog(level: .warn, "Daemon restart — streaming and polling suspended")
        if let conversation {
            persistence.saveConversationCache(conversation)
            onConversationChanged?()
        }
    }

    /// Called when the restart reaches a terminal state (healthy or failed).
    /// Re-enables sends, drains the visibly-queued outbox, and restarts the
    /// polling safety net so in-flight job state reconciles against the fresh
    /// gateway. Conversation/model reloads are orchestrated by the caller
    /// (SettingsScreen.recoverAfterRestart).
    func resumeAfterRestart() async {
        restartInProgress = false
        streamingPhase = .idle
        appendLog(level: .info, "Daemon restart settled — sending resumed")

        // Drain the durable outbox: submit queued items for the current
        // conversation FIFO. Items for other conversations stay durably
        // queued and submit when that conversation becomes current.
        await submitNextEligible()
        restartPendingPollingIfNeeded()

        if let conversation {
            persistence.saveConversationCache(conversation)
            onConversationChanged?()
        }
    }

    func cancelStreaming(interruptServerTurn: Bool = true) {
        // Build 128.50: when there is no LOCAL job to cancel (activeStreams
        // empty) but a server-side turn is in flight (dropped into a session
        // running on another device), interrupt the session itself. The old
        // code only cancelled local jobIDs, so tapping Stop on a drop-in
        // mid-turn session did nothing server-side - the turn kept running
        // and its output landed later as a confusing ghost reply.
        // Navigation away passes interruptServerTurn: false so New Chat /
        // session switch cancels the watch WITHOUT killing the remote job.
        //
        // For the same reason navigation does not end the turn's outbox
        // record. That record carries the daemon's job id, and it is what lets
        // the conversation attach to the turn again when it is opened
        // (`resumeTurnIfNeeded(for:)`). A turn detached into `.cancelled` here
        // is the reported bug: the host finishes the work, the answer is
        // written to the transcript, and the screen that comes back to it
        // never learns either fact. Only an explicit Stop tap ends a turn.
        if activeStreams.isEmpty, isServerTurnActive, interruptServerTurn {
            stopServerTurn()
            return
        }
        // Build 31: cancel the server-side job before tearing down local state.
        // Previously this only did local teardown — the server job kept running
        // to completion, and its output landed in the conversation on the next
        // poll, appearing as a duplicate or ghost reply.
        let jobIDs = interruptServerTurn ? Array(activeStreams.keys) : []
        if !jobIDs.isEmpty {
            let client = heraldClient
            Task {
                for jobID in jobIDs {
                    do {
                        try await client.cancelJob(jobID: jobID)
                        Logger.app.info("CancelStreaming: server job \(jobID.uuidString.prefix(8)) cancelled")
                    } catch {
                        Logger.app.warning("CancelStreaming: server cancel failed for \(jobID.uuidString.prefix(8)): \(error.localizedDescription)")
                    }
                }
            }
        }

        streamingTask?.cancel()
        streamingTask = nil
        // A reattached feed reads a turn the user just cancelled: stop the
        // reader before the generation bump below can leave it dangling on a
        // stream nobody ends.
        reattachTask?.cancel()
        reattachTask = nil
        reattachToken = nil
        // Invalidate stale callbacks from the cancelled stream coordinator.
        activeAttemptID = UUID()
        chatLiveActivity.endActivity()
        ttsService?.stop()
        streamingPhase = .idle  // D3: A cancelled stream is not reconnecting
        // Durable outbox: any in-flight item is cancelled by user intent —
        // never auto-resubmitted. Navigation is not user intent to cancel, so
        // an accepted record survives it for the resume on the next visit.
        cancelInFlightOutboxItems(includingAccepted: interruptServerTurn)
        sendPhase = .idle
        sendPhaseOwner = nil

        // Flush any buffered deltas onto the placeholder before finalizing.
        if let sid = streamingMessageID {
            flushPendingReasoning(placeholderID: sid)
            flushPendingDeltas(placeholderID: sid)
        }

        // Finalize current streaming message with content received so far.
        // Build N+: also scan for orphaned streaming placeholders that were
        // created before activeStreams was populated (the placeholder is
        // appended to the conversation at line ~707, but activeStreams isn't
        // set until .messageSent fires at line ~1322).  If the user switches
        // conversations during that window, streamingMessageID returns nil
        // and the old code skipped cleanup — leaving isStreaming=true on a
        // stale placeholder that manifests as a random think bubble.
        if var conv = conversation {
            var changed = false
            for i in conv.messages.indices where conv.messages[i].isStreaming {
                conv.messages[i].isStreaming = false
                // A stopped turn is interrupted; a detached one is still
                // running on the host and keeps its send status, so the row
                // does not read as a failure the resume is about to undo.
                if interruptServerTurn {
                    conv.messages[i].status = .interrupted
                }
                for j in conv.messages[i].toolActivities.indices {
                    conv.messages[i].toolActivities[j].isActive = false
                }
                changed = true
            }
            if changed {
                conversation = conv
            }
        }
        activeStreams.removeAll()
        pendingStreamPlaceholders.removeAll()
        pendingMessageSentAt = nil

        if let conversation {
            // Strip transient relay-reported fields before caching so stale
            // context percent / token usage never survive a relaunch.
            var cacheCopy = conversation
            cacheCopy.contextPercent = nil
            cacheCopy.latestUsage = nil
            persistence.saveConversationCache(cacheCopy)
            onConversationChanged?()
        }
    }


    /// Build 68: a HERALD_MESSAGE_READY push means the server-side turn has
    /// completed. If the app is stuck in a streaming state (SSE task died on
    /// suspension without a terminal event), settle it now - the push IS the
    /// terminal event. Unlike cancelStreaming(), do NOT cancel the server job
    /// (it is done) and do NOT mark the placeholder interrupted - the response
    /// exists server-side and the conversation reload that follows the push
    /// will fetch it.
    func settleStreamFromCompletionPush() {
        guard streamingMessageID != nil || !activeStreams.isEmpty || streamingPhase != .idle else { return }

        streamingTask?.cancel()
        streamingTask = nil
        activeAttemptID = UUID()
        chatLiveActivity.endActivity()
        ttsService?.stop()

        // Flush buffered deltas onto the placeholder before it settles.
        if let sid = streamingMessageID {
            flushPendingReasoning(placeholderID: sid)
            flushPendingDeltas(placeholderID: sid)
        }

        // Finalize streaming placeholders as complete (not interrupted) - the
        // response is ready server-side and the reload will replace them.
        if var conv = conversation {
            var changed = false
            for i in conv.messages.indices where conv.messages[i].isStreaming {
                conv.messages[i].isStreaming = false
                changed = true
            }
            if changed { conversation = conv }
        }
        activeStreams.removeAll()
        pendingStreamPlaceholders.removeAll()
        pendingMessageSentAt = nil
        streamingPhase = .idle
        sendPhase = .idle
        sendPhaseOwner = nil

        Logger.app.info("settleStreamFromCompletionPush: stream settled after completion push")
    }

    // MARK: - In-Flight Checkpoint (Build 52+)

    /// Persists a checkpoint of the current in-flight turn state so the next
    /// launch can immediately show a "resuming" indicator. Called from the
    /// background-task expiry handler in AppEntry.
    func persistInFlightCheckpointIfActive() {
        guard isStreaming, let conversation else { return }
        let checkpoint = InFlightCheckpoint(
            conversationID: conversation.id,
            nativeSessionID: conversation.id.uuidString,
            jobID: acceptedJobID,
            backgroundedAt: streamBackgroundedAt ?? Date()
        )
        InFlightCheckpointStore.save(checkpoint)
        Self.logger.info("Persisted in-flight checkpoint for conversation \(conversation.id.uuidString.prefix(8))")
    }

    /// Clears any persisted in-flight checkpoint. Called when a turn completes
    /// cleanly (terminal message received) or when the user explicitly cancels.
    func clearInFlightCheckpoint() {
        InFlightCheckpointStore.clear()
    }

    // MARK: - Draft Persistence

    /// Draft text per conversation, survives view recreation during reconnects.
    var drafts: [UUID: String] = [:]

    func saveDraft(_ text: String, for conversationID: UUID) {
        drafts[conversationID] = text
    }

    func loadDraft(for conversationID: UUID) -> String {
        drafts[conversationID, default: ""]
    }

    func clearDraft(for conversationID: UUID) {
        drafts.removeValue(forKey: conversationID)
    }

    // MARK: - Outbox Queue (Build 31 → Build 33 WSB durable)

    /// Enqueue a message to be sent after the active turn finishes.
    /// Called when the user taps the queue button while a response is already
    /// streaming. Durable: the item goes into the on-disk outbox manifest and
    /// survives force-quit. Returns the record, or nil when the message was
    /// rejected (empty/duplicate) — the caller should then keep the draft.
    @discardableResult
    func queueNextMessage(text: String, attachments: [PendingAttachment]) -> ChatOutboxRecord? {
        enqueueMessage(text, attachments: attachments)
    }

    /// Remove a queued item by ID. Items that are in flight (leased/submitted)
    /// are cancelled instead — never silently dropped mid-job.
    func removeQueuedItem(_ id: UUID) {
        if let idx = outboxItems.firstIndex(where: { $0.clientMessageID == id }) {
            let item = outboxItems[idx]
            if item.isInFlight {
                failOutboxItem(item, state: .cancelled, error: "Removed by user")
                if let messageIdx = conversation?.messages.firstIndex(where: { $0.id == item.clientMessageID }) {
                    conversation?.messages[messageIdx].status = .failed
                }
            } else {
                outboxItems.remove(at: idx)
                persistOutbox()
                outboxStore.removeStagedAttachments(for: item)
            }
            onConversationChanged?()
        }
    }

    /// Count of queued-but-not-yet-submitted items for the current
    /// conversation — drives the "N queued" composer hint.
    var queuedCountForCurrentConversation: Int {
        guard let conversationID = conversation?.id else { return 0 }
        return outboxItems.filter {
            $0.conversationID == conversationID && $0.state == .queued
        }.count
    }

    /// Build 128.52: full list of queued-but-not-yet-submitted items for the
    /// current conversation, oldest first (FIFO by sequence). Drives the queue
    /// manager sheet so the user can view, edit, and delete what is waiting
    /// behind the active turn.
    var queuedMessagesForCurrentConversation: [ChatOutboxRecord] {
        guard let conversationID = conversation?.id else { return [] }
        return outboxItems
            .filter { $0.conversationID == conversationID && $0.state == .queued }
            .sorted { $0.sequence < $1.sequence }
    }

    /// Build 128.52: edit the text of a queued (not yet submitted) message.
    /// Updates the durable outbox record and its optimistic row in the
    /// transcript. Refuses to touch items that have already been leased or
    /// submitted — the user must not rewrite an in-flight job.
    func editQueuedMessage(_ clientMessageID: UUID, newText: String) {
        let trimmed = newText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            // Empty edit = user cleared the field; treat as delete.
            removeQueuedItem(clientMessageID)
            return
        }
        guard let idx = outboxItems.firstIndex(where: {
            $0.clientMessageID == clientMessageID && $0.state == .queued
        }) else { return }
        outboxItems[idx].cleanText = trimmed
        outboxItems[idx].updatedAt = .now
        persistOutbox()
        if let messageIdx = conversation?.messages.firstIndex(where: { $0.id == clientMessageID }) {
            let attachments = conversation?.messages[messageIdx].attachments ?? []
            let displayContent = trimmed.isEmpty && !attachments.isEmpty
                ? "[\(attachments.count) attachment\(attachments.count == 1 ? "" : "s")]"
                : trimmed
            conversation?.messages[messageIdx].content = displayContent
        }
        cacheModifiedConversation()
        onConversationChanged?()
    }

    /// Build 128.50: when true, queued messages are HELD - the FIFO chain
    /// stops submitting new items even after the active turn finishes.
    /// Mirrors the Electron app's hold-the-queue behavior: compose several
    /// messages, hold them, then release when ready (set false to drain).
    /// Persisted per-install so the preference survives relaunches.
    private(set) var isQueueHeld: Bool {
        get { UserDefaults.standard.bool(forKey: Self.queueHeldKey) }
        set { UserDefaults.standard.set(newValue, forKey: Self.queueHeldKey) }
    }
    private static let queueHeldKey = "kallisti.queueHeld"

    /// Toggle the hold. When releasing, immediately drains eligible queued
    /// items so the user doesn't have to poke the composer.
    func setQueueHeld(_ held: Bool) {
        guard held != isQueueHeld else { return }
        isQueueHeld = held
        onConversationChanged?()
        if !held {
            Task { await submitNextEligible() }
        }
    }

    /// `streamingPhase` is UI-only state that outlives the transport it describes.
    /// Backgrounding kills the SSE task without a terminal event, so the phase must
    /// be reconciled against `isStreaming` on every foreground — otherwise a
    /// "Reconnecting…" banner latches until relaunch (B4/D3).
    func reconcileStreamingPhase() {
        // Build 33: a gateway restart keeps the restarting phase even though
        // no stream is in flight — the transport is gone ON PURPOSE.
        if restartInProgress { return }
        if !isStreaming { streamingPhase = .idle }
        // Build 33 WSB: the send phase must also reflect the outbox reality —
        // backgrounding kills the SSE task without a terminal event, so a
        // latched .submitting/.streaming phase needs settling. Queued items
        // keep .queued; recovery resubmits them.
        let hasInFlight = outboxItems.contains { $0.isInFlight }
        let hasQueued = outboxItems.contains { $0.state == .queued }
        if !hasInFlight {
            sendPhase = hasQueued ? .queued : .idle
            sendPhaseOwner = nil
        }
    }

    func injectVoiceTranscript(voiceSessionId: UUID, duration: TimeInterval) async {
        do {
            let updated = try await heraldClient.injectVoiceTranscript(voiceSessionId: voiceSessionId)
            conversation = updated
            lastTokenUsage = updated.latestUsage

            // Set voiceSessionDuration on the system banner message
            if let idx = conversation?.messages.lastIndex(where: {
                $0.sender == .system && $0.content.contains("[Voice session ended]")
            }) {
                conversation?.messages[idx].voiceSessionDuration = duration
            }

            if let conversation {
                persistence.saveConversationCache(conversation)
                onConversationChanged?()
            }
        } catch {
            // Injection failed — voice transcript not added to chat. Non-fatal.
        }
    }

    func exportConversationToFile() {
        guard let conversation else { return }

        let formatter = DateFormatter()
        formatter.dateFormat = "yyyyMMdd_HHmmss"
        let timestamp = formatter.string(from: Date())
        let filename = "herald_conversation_\(timestamp).json"

        let exportData: [String: Any] = [
            "title": conversation.title,
            "sessionId": conversation.id.uuidString,
            "exportedAt": ISO8601DateFormatter().string(from: Date()),
            "messageCount": conversation.messages.count,
            "messages": conversation.messages.map { msg in
                [
                    "role": msg.sender.rawValue,
                    "content": msg.content,
                    "timestamp": ISO8601DateFormatter().string(from: msg.timestamp),
                ] as [String: String]
            },
        ]

        guard let dir = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first else { return }
        let fileURL = dir.appendingPathComponent(filename)

        do {
            let data = try JSONSerialization.data(withJSONObject: exportData, options: [.prettyPrinted, .sortedKeys])
            try data.write(to: fileURL)
            // Append a system message confirming the save (caller handles this)
        } catch {
            // Export failed silently — caller can check
        }
    }

    func setConversationTitle(_ title: String) {
        conversation?.title = title
        if let conversation {
            persistence.saveConversationCache(conversation)
            onTitleChanged?(conversation.id, title)
            onConversationChanged?()
        }
    }

    // D5: autoCompress() and autoCompressAttempted deleted.

    private func autoTitleIfNeeded() async {
        let defaultTitles: Set<String> = ["New Chat", "Kallisti"]
        guard let conv = conversation,
              defaultTitles.contains(conv.title),
              !autoTitleAttempted,
              let firstUserMessage = conv.messages.first(where: { $0.sender == .user })
        else { return }
        let raw = firstUserMessage.content.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !raw.isEmpty else { return }

        autoTitleAttempted = true

        // Deterministic local fallback: smart truncation of first message.
        // Strip leading slash commands and common prefixes, then use the
        // first meaningful line as the title.
        let cleaned = raw
            .replacingOccurrences(of: #"^/\w+\s*"#, with: "", options: .regularExpression)
            .trimmingCharacters(in: .whitespacesAndNewlines)
        let firstLine = cleaned.split(separator: "\n").first.map(String.init) ?? cleaned
        let title = firstLine.count > 50
            ? String(firstLine.prefix(47)).trimmingCharacters(in: .whitespaces) + "..."
            : firstLine
        if let current = conversation, defaultTitles.contains(current.title) {
            conversation?.title = title
            onTitleChanged?(current.id, title)
        }
    }

    func deleteMessage(_ message: Message) {
        conversation?.messages.removeAll { $0.id == message.id }
    }

    func retryMessage(_ message: Message) async {
        // Determine the user content to retry.
        let sourceMessage: Message?
        if message.sender == .user {
            sourceMessage = message
        } else {
            sourceMessage = conversation?.messages.last(where: { $0.sender == .user })
        }

        guard let sourceMessage else { return }
        let attachments = sourceMessage.attachments.compactMap(PendingAttachment.restore)
        let content = normalizedRetryContent(for: sourceMessage)
        guard !content.isEmpty || !attachments.isEmpty else { return }

        if message.sender != .user && !message.content.isEmpty {
            // Build 31 (fix): cancel the original streaming task and server-side
            // job so stale callbacks from the superseded attempt cannot mutate
            // the new placeholder, reconnecting banner, or transcript.
            streamingTask?.cancel()
            streamingTask = nil
            // Bump the attempt generation so every in-flight event from the
            // old stream coordinator is discarded — the guard check at each
            // case in the consumer loop rejects events with a stale attemptID.
            activeAttemptID = UUID()

            // Cancel the server-side job for the failed/incomplete response.
            // This is best-effort — a fast terminal reply may have already
            // persisted; the reduce path will reconcile that idempotently.
            if let originalJobID = activeStreams.first(where: { $0.value == message.id })?.key {
                Task {
                    do {
                        try await heraldClient.cancelJob(jobID: originalJobID)
                        Logger.app.info("Retry: cancelled original job \(originalJobID.uuidString.prefix(8))")
                    } catch {
                        Logger.app.warning("Retry: server cancel failed for \(originalJobID.uuidString.prefix(8)): \(error.localizedDescription)")
                    }
                    activeStreams.removeValue(forKey: originalJobID)
                }
            }

            // Only remove the failed assistant placeholder — keep the user message.
            conversation?.messages.removeAll { $0.id == message.id }

            // Build 117 fix: also remove any existing message with the same
            // clientMessageID, regardless of status.  Without this, a user
            // message that was marked .delivered by a stale code path (or by
            // the merge preserving .sending → .delivered transition) would
            // survive the hasPendingDuplicateMessage guard in enqueueMessage,
            // which only blocks on status == .sending.  The retry would then
            // create a SECOND optimistic row with the same id, and SwiftUI
            // ForEach would render both as separate bubbles.
            if let existingClientID = sourceMessage.clientMessageID {
                conversation?.messages.removeAll { $0.clientMessageID == existingClientID && $0.id != message.id }
            }

            // Build 31 (fix): continuation context is transport metadata.
            // The tail snippet helps Kallisti resume, but must never appear as
            // canonical user content in the transcript, copy/share, TTS, or
            // notifications.  Prior code prepended it directly to the user
            // text, which was persisted and displayed as a visible bubble.
            let tail = String(message.content.suffix(120))
            let continuationContext = "The previous response was cut off. It ended with: \"\(tail)\". Continue from where you stopped."
            await sendMessage(
                content,
                attachments: attachments,
                clientMessageID: sourceMessage.clientMessageID,
                continuationContext: continuationContext
            )
        } else {
            // Failed user message — retry under the SAME client id. A fresh id
            // asked the daemon for a second turn and produced a second bubble
            // for one question. With the original id the daemon answers with
            // the job it already made, so the retry resumes instead of
            // duplicating. Drop the old outbox record and any local copy of
            // the question first; the server row is canonical and the merge
            // will put it back.
            let retryID = sourceMessage.clientMessageID ?? UUID()
            if let index = outboxItems.firstIndex(where: { $0.clientMessageID == retryID }) {
                outboxItems.remove(at: index)
                persistOutbox()
            }
            conversation?.messages.removeAll {
                $0.clientMessageID == retryID && $0.sender == .user
            }
            await sendMessage(content, attachments: attachments, clientMessageID: retryID)
        }
    }

    func setPollingEnabled(_ isEnabled: Bool) {
        isPollingEnabled = isEnabled
        if isEnabled {
            restartPendingPollingIfNeeded()
        } else {
            pollingTask?.cancel()
            pollingTask = nil
            serverTurnPollTask?.cancel()
            serverTurnPollTask = nil
        }
    }

    /// Record that the OPEN conversation switched to `model`.
    ///
    /// The daemon stores a model per conversation and the picker reads it from
    /// here, so a switch has to land on the chat it was made in. The daemon writes
    /// the same answer on the next turn; this is the optimistic half, so the chip
    /// is correct immediately instead of after a transcript refresh - and it is
    /// what makes returning to this chat show the model it is actually using.
    /// The daemon job id of the turn accepted for one conversation, from the
    /// DURABLE outbox.
    ///
    /// `resumeActiveSessionIfNeeded` asks this when its in-memory map has nothing,
    /// which is the normal case after a relaunch or a force-quit. It is the id the
    /// reattach paths already use; the probe simply had no way to reach it.
    func durableDaemonJobID(for conversationID: UUID) -> String? {
        outboxItems.first {
            $0.conversationID == conversationID
                && $0.state == .accepted
                && ($0.daemonJobID?.isEmpty == false)
        }?.daemonJobID
    }

    /// Record that the OPEN conversation switched to `model`.
    func noteModelSwitched(_ model: String) {
        guard let trimmed = ErisHeraldClient.nonEmpty(model),
              var current = conversation,
              current.model != trimmed
        else { return }
        current.model = trimmed
        conversation = current
        persistence.saveConversationCache(current)
    }

    func replaceCommandCatalog(_ catalog: [SlashCommand], activeModel: String? = nil, contextWindow: Int? = nil) {
        commandCatalog = catalog.isEmpty ? SlashCommand.allBuiltIn : catalog
        if let activeModel { activeModelName = activeModel }
        if let contextWindow { self.contextWindow = contextWindow }
    }

    func resetCommandCatalog() {
        commandCatalog = SlashCommand.allBuiltIn
        activeModelName = nil
        contextWindow = nil
    }

    /// Append a log entry to the live log buffer shown in the iPad
    /// inspector panel's Logs tab. Capped at 500 entries, persisted to disk.
    func appendLog(level: LogLevel, _ message: String) {
        logEntries.append(LogEntry(level: level, message: message))
        if logEntries.count > Self.maxLogEntries { logEntries.removeFirst(100) }
        // Persist on the next main-actor cycle so logging doesn't stall
        let snapshot = logEntries
        Task { @MainActor [persistence] in
            persistence.saveLogEntries(snapshot)
        }
    }

    func reset() {
        pollingTask?.cancel()
        pollingTask = nil
        streamingTask?.cancel()
        streamingTask = nil
        activeAttemptID = UUID()  // invalidate all in-flight stream callbacks
        activeStreams.removeAll()
        pendingStreamPlaceholders.removeAll()
        restartInProgress = false  // Build 33: don't carry suspension across sessions
        // Build 33 WSB: reload the durable outbox from disk — a profile
        // switch must not carry stale in-memory records (or a phantom
        // sendPhase) into the new session.
        let manifest = outboxStore.load()
        outboxItems = manifest.items
        outboxNextSequence = manifest.nextSequence
        sendPhase = .idle
        sendPhaseOwner = nil
        // Drop every per-conversation lease — a fresh session has no in-flight
        // attempts. The durable outbox on disk is reloaded above and its
        // queued items will be re-leased as needed by the next submitNextEligible.
        activeLeases.removeAll()
        // Preserve log entries across resets — they're diagnostic history,
        // not session state. Append a marker so the user can see where
        // one session ended and another began.
        appendLog(level: .info, "——— session reset ———")
        isPollingEnabled = false
        resetCommandCatalog()
        conversation = nil
        isLoading = false
        pendingMessageSentAt = nil
        lastTokenUsage = nil
        lastContextInfo = nil
        persistence.clearConversationCache()
    }

    func resolvedContextWindow(fallbackModelName: String?) -> Int? {
        // Prefer relay-provided context window from SSE metadata
        if let ctx = contextWindow, ctx > 0 { return ctx }

        // If the ModelStore has context window info from the model catalog
        // (config.yaml providers), use that. Otherwise return nil rather than
        // fabricating a guess — never show made-up numbers.
        return nil
    }

    /// Whether a send is genuinely in flight, which is not the same as a row that
    /// still says `.sending`.
    ///
    /// The old definition asked the transcript, and a QUEUED message keeps its
    /// optimistic user row at `.sending` until it is submitted - so waiting behind a
    /// live turn and waiting behind nothing looked identical. That mattered because
    /// `startServerTurnWatchIfNeeded` refuses to run while this is true, and the watch
    /// is the only thing that surfaces a turn the phone is not streaming: the app then
    /// showed no Stop, offered "queued message - will send after this turn" for a turn
    /// it could not see, and the queue could not drain because nothing ended. Measured
    /// on 2026-11-28: daemon job `01a22567-c9f1` was running with a live lease while
    /// the phone showed no active turn at all.
    ///
    /// The outbox is the authority on submission: an item is in flight only while it
    /// is materialising, submitting, or accepted. A row that says `.sending` with no
    /// such item behind it is stale UI, not work, and must not block the watch.
    private var hasPendingMessages: Bool {
        if outboxItems.contains(where: { $0.conversationID == conversation?.id && $0.isInFlight }) {
            return true
        }
        // No outbox item owns this conversation, so nothing is being submitted. Any
        // `.sending` row is left over from a force-quit or a dropped attempt, and
        // `settleStaleTransientState` is what clears it.
        return false
    }

    /// Build 128.46: reconcile transient send/stream state left over from a
    /// force-quit or background kill. The conversation cache can hold a user
    /// row stuck in `.sending` (optimistic row written, send never completed)
    /// or a placeholder with `isStreaming=true` (stream cut off mid-turn).
    /// After a relaunch nothing owns either: activeStreams and
    /// pendingStreamPlaceholders are in-memory and empty, and the outbox is
    /// the only record of whether a send is genuinely live.
    ///
    /// Rules:
    /// - A `.sending` user row is stale when the outbox has no live record for
    ///   it (queued / drafted / materializing / submitting / accepted). No
    ///   record at all, or a terminal/failure record, means the send never
    ///   landed or already ended -> downgrade to `.failed` so `hasPendingMessages`
    ///   stops blocking the refresh button and the server-turn watch.
    /// - A placeholder with `isStreaming=true` that no live stream owns is
    ///   stale (always true right after relaunch). Stop animating it; if it is
    ///   empty, mark `.failed`/interrupted so the thread never renders a ghost
    ///   mid-turn bubble.
    private func settleStaleTransientState() {
        guard var conversation = conversation else { return }
        var changed = false
        var livePlaceholders = Set(activeStreams.values).union(pendingStreamPlaceholders)
        if let serverTurnPlaceholderID { livePlaceholders.insert(serverTurnPlaceholderID) }
        for idx in conversation.messages.indices {
            let message = conversation.messages[idx]
            if message.sender == .user, message.status == .sending {
                let record = outboxItems.first { $0.clientMessageID == message.id }
                let isLive = record.map { $0.isInFlight || $0.state == .queued || $0.state == .drafted } ?? false
                if !isLive {
                    conversation.messages[idx].status = .failed
                    conversation.messages[idx].errorCategory = record?.lastError ?? "interrupted"
                    changed = true
                }
            }
            if message.isStreaming && !livePlaceholders.contains(message.id) {
                conversation.messages[idx].isStreaming = false
                let empty = conversation.messages[idx].content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                    && conversation.messages[idx].reasoning.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                if empty {
                    conversation.messages[idx].status = .failed
                    conversation.messages[idx].errorCategory = "interrupted"
                }
                changed = true
            }
        }
        if changed {
            self.conversation = conversation
            persistence.saveConversationCache(conversation)
            onConversationChanged?()
        }
    }

    private func hasPendingDuplicateMessage(_ content: String, attachments: [PendingAttachment]) -> Bool {
        guard let messages = conversation?.messages else { return false }
        let attSig = attachmentSignature(for: attachments.map { MessageAttachment(from: $0) })
        let now = Date()
        return messages.contains(where: {
            $0.sender == .user
                && (
                    $0.status == .sending
                    || ($0.status == .sent && now.timeIntervalSince($0.timestamp) < 60)
                    || ($0.status == .delivered && now.timeIntervalSince($0.timestamp) < 30)
                )
                && normalizedRetryContent(for: $0) == content
                && attachmentSignature(for: $0.attachments) == attSig
        })
    }

    // MARK: - Delta coalescing

    /// Enqueue a reasoning delta into the reasoning buffer.
    /// Uses the same coalescing strategy as text deltas (33ms / 4KB) to avoid
    /// per-token `@Observable` mutations during deep reasoning phases.
    private func enqueueReasoningDelta(_ delta: String, placeholderID: UUID) {
        guard !delta.isEmpty else { return }
        var buf = reasoningBuffers[placeholderID] ?? DeltaBuffer()
        buf.chunks.append(delta)
        buf.bytes += delta.utf8.count

        Self.logger.info("REASON_DBG enqueue placeholder=\(placeholderID.uuidString.prefix(8)) deltaBytes=\(delta.utf8.count) bufferedBytes=\(buf.bytes) chunks=\(buf.chunks.count)")

        if buf.bytes >= Self.deltaFlushByteThreshold {
            reasoningBuffers[placeholderID] = buf
            flushPendingReasoning(placeholderID: placeholderID)
            return
        }

        guard buf.flushTask == nil else {
            reasoningBuffers[placeholderID] = buf
            return
        }
        buf.flushTask = Task { [weak self, placeholderID] in
            try? await Task.sleep(for: Self.deltaFlushInterval)
            guard !Task.isCancelled else { return }
            await MainActor.run {
                self?.flushPendingReasoning(placeholderID: placeholderID)
            }
        }
        reasoningBuffers[placeholderID] = buf
    }

    /// Flush all buffered reasoning deltas onto the placeholder message.
    private func flushPendingReasoning(placeholderID: UUID) {
        guard var buf = reasoningBuffers[placeholderID] else {
            Self.logger.warning("REASON_DBG flush NO_BUFFER placeholder=\(placeholderID.uuidString.prefix(8))")
            return
        }
        buf.flushTask?.cancel()
        buf.flushTask = nil

        guard !buf.chunks.isEmpty else {
            reasoningBuffers.removeValue(forKey: placeholderID)
            return
        }
        let totalBytes = buf.bytes
        reasoningBuffers.removeValue(forKey: placeholderID)

        guard var conv = conversation,
              let idx = conv.messages.firstIndex(where: { $0.id == placeholderID })
        else {
            Self.logger.error("REASON_DBG flush PLACEHOLDER_NOT_FOUND placeholder=\(placeholderID.uuidString.prefix(8)) chunks=\(buf.chunks.count) bytes=\(totalBytes) - DELTAS DROPPED")
            return
        }

        let prevLen = conv.messages[idx].reasoning.count
        // Single concat for all buffered chunks
        var buffer = conv.messages[idx].reasoning
        buffer.reserveCapacity(buffer.count + totalBytes)
        for chunk in buf.chunks { buffer.append(chunk) }
        conv.messages[idx].reasoning = buffer
        conversation = conv
        Self.logger.info("REASON_DBG flush OK placeholder=\(placeholderID.uuidString.prefix(8)) idx=\(idx) prevLen=\(prevLen) newLen=\(buffer.count) chunks=\(buf.chunks.count)")
    }

    private func enqueueDelta(_ delta: String, placeholderID: UUID) {
        guard !delta.isEmpty else { return }
        var buf = deltaBuffers[placeholderID] ?? DeltaBuffer()
        buf.chunks.append(delta)
        buf.bytes += delta.utf8.count

        // If we've buffered a lot, flush immediately so the UI doesn't fall
        // multiple frames behind during a burst.
        if buf.bytes >= Self.deltaFlushByteThreshold {
            deltaBuffers[placeholderID] = buf
            flushPendingDeltas(placeholderID: placeholderID)
            return
        }

        guard buf.flushTask == nil else {
            deltaBuffers[placeholderID] = buf
            return
        }
        buf.flushTask = Task { [weak self, placeholderID] in
            try? await Task.sleep(for: Self.deltaFlushInterval)
            guard !Task.isCancelled else { return }
            await MainActor.run {
                self?.flushPendingDeltas(placeholderID: placeholderID)
            }
        }
        deltaBuffers[placeholderID] = buf
    }

    private func flushPendingDeltas(placeholderID: UUID) {
        guard var buf = deltaBuffers[placeholderID] else { return }
        buf.flushTask?.cancel()
        buf.flushTask = nil

        guard !buf.chunks.isEmpty else {
            deltaBuffers.removeValue(forKey: placeholderID)
            return
        }
        let chunks = buf.chunks
        let totalBytes = buf.bytes
        deltaBuffers.removeValue(forKey: placeholderID)

        guard var conv = conversation,
              let idx = conv.messages.firstIndex(where: { $0.id == placeholderID })
        else { return }

        // Single concat: O(sum(chunk sizes)) instead of O(n·chunks) across ticks.
        var buffer = conv.messages[idx].content
        let beforeCount = buffer.count
        buffer.reserveCapacity(buffer.count + totalBytes)
        for chunk in chunks { buffer.append(chunk) }
        conv.messages[idx].content = buffer
        Self.logger.debug("flush deltas chunks=\(chunks.count) bytes=\(totalBytes) content \(beforeCount)→\(buffer.count) chars")

        // Only touch tool-activity state when it actually needs clearing —
        // avoids spurious writes on every delta for messages that never ran tools.
        if conv.messages[idx].toolActivity != nil {
            conv.messages[idx].toolActivity = nil
        }
        var toolActivities = conv.messages[idx].toolActivities
        var didClearActive = false
        for i in toolActivities.indices where toolActivities[i].isActive {
            toolActivities[i].isActive = false
            didClearActive = true
        }
        if didClearActive {
            conv.messages[idx].toolActivities = toolActivities
        }

        conversation = conv
    }

    // Exponential backoff delays (seconds). The first polls are fast because
    // the relay usually delivers within a handful of seconds; later polls
    // spread out so we don't hammer a struggling relay. Polling is a low-frequency
    // safety net — it must never override a nonterminal server job.
    private static let pollingBackoffSeconds: [Double] = [
        2, 3, 5, 8, 12, 18, 25, 30, 30, 30, 30, 30,
    ]

    private func restartPendingPollingIfNeeded() {
        guard isPollingEnabled, hasPendingMessages else {
            pollingTask?.cancel()
            pollingTask = nil
            return
        }

        guard pollingTask == nil else { return }

        pollingTask = Task { [weak self] in
            guard let self else { return }

            for delay in Self.pollingBackoffSeconds {
                try? await Task.sleep(for: .seconds(delay))
                guard !Task.isCancelled else { break }
                let capturedGeneration = self.conversationGeneration
                let fresh = await self.refreshActiveConversation()
                // Build 30: discard stale poll results.  If the terminal
                // row was committed while this poll was in flight, the
                // server snapshot may lack it — applying it would delete
                // the completed response.  The next poll cycle will include
                // the terminal row and proceed normally.
                guard capturedGeneration == self.conversationGeneration else {
                    Self.logger.info("Poll dropped — generation moved (\(capturedGeneration) → \(self.conversationGeneration))")
                    break
                }
                self.conversation = self.mergeConversationMetadata(from: self.conversation, into: fresh)
                // Build 128.54: sweep ghost placeholders on the LIVE path.
                // settleStaleTransientState only ran on cache-restore and
                // fetch-failure, so an SSE stream that died silently (socket
                // alive, no data, no terminal event) left a permanently stuck
                // ".sending"/"Thinking..." row stamped with its creation time
                // forever (Curtis screenshots 20:07-20:47, identical frame).
                // After every poll merge, settle any streaming row that has no
                // live owner (not in activeStreams, pendingStreamPlaceholders,
                // or the server-turn placeholder set).
                self.settleStaleTransientState()
                // Build 28: a successful merge that includes the terminal
                // turn satisfies the pending reconciliation marker set at
                // .finished.  Future merges are ordinary refreshes.
                self.pendingServerReconciliation = false
                if let latestUsage = self.conversation?.latestUsage {
                    self.lastTokenUsage = latestUsage
                }
                if let conversation = self.conversation {
                    self.persistence.saveConversationCache(conversation)
                    self.onConversationChanged?()
                }
                if self.hasPendingMessages == false {
                    self.pendingMessageSentAt = nil
                    break
                }
            }
            // Polling exhausted — do NOT mark messages as failed.
            // The job may still be running on the server. The user can
            // see the sending state and choose to retry manually.

            if self.pollingTask?.isCancelled == false {
                self.pollingTask = nil
            }
        }
    }

    // MARK: - Server-side turn watch (Build 117)

    /// Watch a turn that is running on the SERVER but was not started by this
    /// device (desktop client, another phone, or a send that completed before
    /// this foreground). The normal `restartPendingPollingIfNeeded` path only
    /// fires when a LOCAL user row is still `.sending`; with no local pending
    /// message and no active stream, the thread froze on stale content while
    /// the Live Activity (driven by gateway pushes) kept reporting accurate
    /// activity. This probes the gateway for a running session and, when one
    /// exists, refreshes the active conversation on a backoff until the server
    /// reports idle. Idempotent: no-ops when local polling or a stream already
    /// owns the thread, and never overlaps an existing server-turn task.
    func startServerTurnWatchIfNeeded() async {
        guard isPollingEnabled else { return }
        guard conversation != nil else { return }
        // If a local send or stream is in flight, the normal machinery owns
        // the thread — this watch is only for server-side-only turns.
        guard !hasPendingMessages, !isStreaming else { return }
        guard serverTurnPollTask == nil else { return }

        // Build 128.47: heal the socket before probing. A dead/phantom WS
        // makes resumeActiveSessionIfNeeded return false and the watch never
        // starts, so the phone shows dead air during a server-side turn.
        await heraldClient.reconnectIfNeeded()

        // Probe the gateway: is the ACTIVE session actually running a job
        // right now? resumeActiveSessionIfNeeded reattaches a parked session
        // and returns true when a live in-flight job is running server-side.
        let running = await heraldClient.resumeActiveSessionIfNeeded()
        guard running else {
            // Build 128.47: turn finished (or never running) - clear any stale
            // synthetic placeholder a previous watch left behind.
            removeServerTurnPlaceholder()
            return
        }
        // Build 128.47: surface a synthetic "Thinking..." bubble so a
        // server-side turn (started on another device) is visible mid-turn.
        // The refresh loop below only merges PERSISTED rows; without this
        // placeholder the phone shows dead air until the turn completes.
        // Build 128.50: scope the watch to THIS conversation. If the user
        // hits New Chat or switches sessions while the remote turn is still
        // running, the loop must not merge the old session's content into
        // the new conversation (the thread-mixing bug class).
        guard let watchConversationID = conversation?.id else { return }
        serverTurnWatchConversationID = watchConversationID
        ensureServerTurnPlaceholder()

        Self.logger.info("Server turn watch: session running server-side, starting refresh loop")
        serverTurnPollTask = Task { [weak self] in
            guard let self else { return }

            for delay in Self.pollingBackoffSeconds {
                try? await Task.sleep(for: .seconds(delay))
                guard !Task.isCancelled else { break }
                // Build 128.50: if the user navigated away (New Chat / switch),
                // stop the watch immediately - the remote turn keeps running on
                // the other device, but THIS conversation is no longer the one
                // being watched. Never write into the new conversation.
                guard self.conversation?.id == watchConversationID else {
                    Self.logger.info("Server turn watch: conversation changed, stopping")
                    break
                }

                let capturedGeneration = self.conversationGeneration
                let localSnapshot = self.conversation
                let fresh = await self.refreshActiveConversation()
                guard capturedGeneration == self.conversationGeneration else {
                    Self.logger.info("Server turn watch: generation moved, stopping")
                    break
                }
                // Build 124: if the watch's refresh pulled in rows this device
                // never rendered (turn finished server-side while the user was
                // reading history), surface the "N new messages" pill.
                if let fresh, let localSnapshot, localSnapshot.id == fresh.id {
                    let newCount = Self.countNewMessages(local: localSnapshot, refreshed: fresh)
                    if newCount > 0 {
                        self.pendingNewMessageCount = newCount
                    }
                }
                self.conversation = self.mergeConversationMetadata(from: localSnapshot, into: fresh)
                self.pendingServerReconciliation = false
                if let latestUsage = self.conversation?.latestUsage {
                    self.lastTokenUsage = latestUsage
                }
                if let conversation = self.conversation {
                    self.persistence.saveConversationCache(conversation)
                    self.onConversationChanged?()
                }
                // Build 128.47: a server refresh can drop the synthetic
                // placeholder (it is not a persisted row) - re-assert it so
                // the "Thinking..." bubble survives mid-turn refreshes.
                self.ensureServerTurnPlaceholder()
                // A local send/stream can take ownership mid-watch; hand off.
                if self.hasPendingMessages || self.isStreaming {
                    Self.logger.info("Server turn watch: local machinery took over, stopping")
                    break
                }
                // Stop once the server reports the session idle (turn done).
                let stillRunning = await self.heraldClient.resumeActiveSessionIfNeeded()
                if !stillRunning {
                    Self.logger.info("Server turn watch: server idle, stopping")
                    self.removeServerTurnPlaceholder()
                    break
                }
                // Build 128.65: if the server-side turn is parked waiting on
                // the USER (clarify question / approval prompt), the model is
                // not working - the spinner is a lie. Tear down the synthetic
                // Thinking bubble; Build 128.76 additionally fetches the
                // pending clarify payload so the ClarifyCard re-appears even
                // when the live clarify.request event was missed (reconnect,
                // refresh, app relaunch mid-park).
                let awaitingUser = await self.heraldClient.isServerTurnAwaitingUserInput()
                if awaitingUser {
                    Self.logger.info("Server turn watch: session awaiting user input, stopping")
                    self.removeServerTurnPlaceholder()
                    if self.pendingClarify == nil,
                       let pending = await self.heraldClient.fetchPendingClarify(),
                       !pending.question.isEmpty {
                        self.pendingClarify = pending
                        self.appendLog(level: .info, "Clarify card re-shown from server snapshot")
                    }
                    break
                }
            }

            if self.serverTurnPollTask?.isCancelled == false {
                self.serverTurnPollTask = nil
            }
            self.serverTurnWatchConversationID = nil
            // Build 128.47: whatever stopped the watch (idle, generation
            // move, cancellation) - make sure no synthetic bubble is left
            // behind on the active conversation.
            self.removeServerTurnPlaceholder()
        }
    }

    /// Build 128.47: create (first call) or re-assert (after a server refresh
    /// dropped it) the synthetic "Thinking..." bubble for a server-side turn.
    /// Creates the placeholder ID on first call so the bubble renders
    /// immediately; later calls only re-append when missing.
    private func ensureServerTurnPlaceholder() {
        if serverTurnPlaceholderID == nil {
            let placeholderID = UUID()
            serverTurnPlaceholderID = placeholderID
            conversation?.messages.append(Message(
                id: placeholderID,
                sender: .herald,
                content: "",
                status: .sending,
                isStreaming: true
            ))
            if let conversation {
                persistence.saveConversationCache(conversation)
                onConversationChanged?()
            }
            return
        }
        guard let placeholderID = serverTurnPlaceholderID,
              var conversation = conversation else { return }
        if conversation.messages.contains(where: { $0.id == placeholderID }) { return }
        conversation.messages.append(Message(
            id: placeholderID,
            sender: .herald,
            content: "",
            status: .sending,
            isStreaming: true
        ))
        self.conversation = conversation
        persistence.saveConversationCache(conversation)
        onConversationChanged?()
    }

    /// Build 128.50: stop the server-turn WATCH without interrupting the
    /// server job. Used when the user navigates away (New Chat / session
    /// switch) - the remote turn keeps running on the other device; this
    /// device just stops polling and clears the synthetic placeholder so it
    /// never bleeds into the newly selected conversation.
    func cancelServerTurnWatch() {
        serverTurnPollTask?.cancel()
        serverTurnPollTask = nil
        serverTurnWatchConversationID = nil
        removeServerTurnPlaceholder()
    }

    /// Build 128.50: interrupt a server-side turn this device dropped into
    /// (session running on another device/desktop). Sends session.interrupt
    /// for the current conversation, then tears down the synthetic
    /// "Thinking..." bubble and the server-turn watch so the UI settles to a
    /// clean idle state. The gateway stops the actual job server-side.
    func stopServerTurn() {
        let client = heraldClient
        Task {
            if client.supportsServerTurnInterrupt {
                let interrupted = await client.interruptSession()
                Logger.app.info("stopServerTurn: interrupt returned \(interrupted)")
            }
        }
        serverTurnPollTask?.cancel()
        serverTurnPollTask = nil
        serverTurnWatchConversationID = nil
        removeServerTurnPlaceholder()
        streamingPhase = .idle
        pendingServerReconciliation = false
        sendPhase = .idle
        sendPhaseOwner = nil
        appendLog(level: .info, "stopServerTurn: drop-in turn interrupted")
    }

    /// Build 128.47: remove the synthetic "Thinking..." bubble and clear its
    /// state. No-op when no placeholder is active.
    private func removeServerTurnPlaceholder() {
        guard let placeholderID = serverTurnPlaceholderID else { return }
        serverTurnPlaceholderID = nil
        guard var conversation = conversation else { return }
        conversation.messages.removeAll { $0.id == placeholderID }
        self.conversation = conversation
        persistence.saveConversationCache(conversation)
        onConversationChanged?()
    }

    /// Re-attaches transient streaming artifacts (tool timeline, code diff) onto the
    /// canonical conversation that the relay returned, since the relay knows nothing
    /// about those client-only fields.
    /// Refreshes `conversation` from the relay. When a specific conversation/session
    /// is already active, refreshes THAT conversation by id — never the device's
    /// arbitrary "current" conversation, which (now that a device can have many
    /// sessions) may silently resolve to an unrelated session and clobber the one
    /// actually on screen.
    private func refreshActiveConversation() async -> Conversation? {
        if let activeID = conversation?.id {
            return try? await heraldClient.loadConversation(id: activeID)
        }
        return await heraldClient.loadConversation()
    }

    // MARK: - Cross-device catch-up (Build 124)

    /// How many children this chat dispatched are still queued or running.
    /// Polled rather than streamed: the daemon's subagent rows are the truth,
    /// and a child can outlive the turn that started it.
    var activeSubagentCount = 0

    /// The daemon's subagent rows for this conversation, active ones first. The
    /// count alone left the preview with nothing to show.
    var subagents: [ErisSubagent] = []
    /// Seconds until the daemon's check-in with the children, when a parent
    /// turn is parked. Nil while the turn is working normally.
    var subagentCheckinSeconds: Int?
    private var subagentPollTask: Task<Void, Never>?

    func startSubagentWatch() {
        guard subagentPollTask == nil else { return }
        subagentPollTask = Task { @MainActor [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(2))
                guard let self, !Task.isCancelled else { break }
                let rows = await self.heraldClient.subagents(for: self.conversation?.id)
                let activeRows = rows.filter(\.isActive)
                let active = activeRows.count
                let ordered = activeRows + rows.filter { !$0.isActive }
                if self.subagents != ordered {
                    self.subagents = ordered
                }
                if self.activeSubagentCount != active {
                    self.activeSubagentCount = active
                }
                let checkin = activeRows.compactMap(\.checkinSecs).min()
                if self.subagentCheckinSeconds != checkin {
                    self.subagentCheckinSeconds = checkin
                }
                // A parent turn parked on its children emits no stream frames
                // for minutes. The poll is progress: keep the stall watchdog
                // from treating the wait as a dead socket.
                if active > 0, self.isStreaming {
                    self.noteStreamingProgress()
                }
            }
            self?.subagentPollTask = nil
        }
    }

    /// While a turn is live, mirror the daemon's transcript into the open chat
    /// every couple of seconds. The SSE stream is the primary channel; this is
    /// the safety net for a stream that died with the process (a background,
    /// a suspended socket, an iOS teardown) and never resumed. Without it the
    /// bubble sat on its first tool count while the daemon kept working, and
    /// only a manual leave-and-return revealed progress.
    private var progressMirrorTask: Task<Void, Never>?

    func startProgressMirror() {
        guard isStreaming || hasPendingMessages, progressMirrorTask == nil else { return }
        progressMirrorTask = Task { @MainActor [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(3))
                guard let self, !Task.isCancelled,
                      self.isStreaming || self.hasPendingMessages else { break }
                await self.mirrorProgress()
            }
            self?.progressMirrorTask = nil
        }
    }

    private func mirrorProgress() async {
        let generation = conversationGeneration
        guard let fresh = await refreshActiveConversation() else { return }
        guard generation == conversationGeneration,
              conversation?.id == fresh.id else { return }
        conversation = mergeConversationMetadata(from: conversation, into: fresh)
        restoreInFlightRows()
        if let conversation {
            persistence.saveConversationCache(conversation)
            onConversationChanged?()
        }
    }

    /// Refresh the conversation this device is *showing*, by the id it is
    /// showing under.
    ///
    /// A completion push lands while the phone may be displaying any thread.
    /// The daemon's `conversations/current` is not that thread - it is whichever
    /// one the daemon touched last - so a wake that refreshes `current` leaves
    /// the chat the operator is looking at exactly as stale as it was. That is
    /// the shape of "the turn finished, the push arrived, and the answer is not
    /// in the chat": the write went to a different row.
    ///
    /// Settles the latched stream first, because the rows only exist once the
    /// daemon considers the turn over.
    func refreshVisibleConversationAfterPush() async {
        settleStreamFromCompletionPush()
        guard isPollingEnabled, let visibleID = conversation?.id else { return }
        let generation = conversationGeneration
        guard let refreshed = try? await heraldClient.loadConversation(id: visibleID) else { return }
        // A refresh that raced a switch or a terminal merge is discarded, the
        // same way every other load in this store guards its pre-await state.
        guard generation == conversationGeneration else { return }
        conversation = mergeConversationMetadata(from: conversation, into: refreshed)
        restoreInFlightRows()
        if let conversation {
            var cacheCopy = conversation
            cacheCopy.contextPercent = nil
            cacheCopy.latestUsage = nil
            persistence.saveConversationCache(cacheCopy)
            onConversationChanged?()
        }
        restartPendingPollingIfNeeded()
        clearNotificationsForCurrentConversation()
    }

    /// Build 124: silent catch-up refresh on foreground. When the app returns
    /// to the foreground, re-fetch the active conversation and merge — even
    /// when a local cache exists — so content produced on another device
    /// (desktop, iPad, another phone) appears without a manual refresh.
    /// Sets `pendingNewMessageCount` when the server has rows this device has
    /// not rendered yet.
    ///
    /// It also repaints a turn that was live when the app left. The transcript
    /// refresh cannot show a running turn - its rows are written when it ends -
    /// so a turn the daemon still holds is reattached below and its feed drives
    /// the same consumer the live send uses.
    func performForegroundCatchUp() async {
        // Consume the detached-row mark once per catch-up, so a later
        // foreground cannot reattach a feed that was never detached.
        let detachedPlaceholderID = streamDetachedPlaceholderID
        streamDetachedPlaceholderID = nil
        guard isPollingEnabled, conversation != nil else { return }
        // Build 128.47: heal the socket BEFORE the HTTP refresh. A gateway
        // restart kills the WS silently (receive() never surfaces the error),
        // leaving a phantom "connected" socket; refreshActiveConversation is
        // pure HTTP so it returns 200s while the realtime channel stays dead.
        await heraldClient.reconnectIfNeeded()
        // Build 128.46: settle stale transient state first - a force-quit can
        // leave .sending rows / isStreaming placeholders in the cache that no
        // live send or stream owns, and they would trip the guards below
        // forever (the refresh button did nothing).
        settleStaleTransientState()
        // Don't clobber a local send/stream in flight — those paths own the
        // conversation and will reconcile on their own. A stream that was
        // frozen by a background trip is not in flight, though: it is a socket
        // that will never deliver again, and refusing to catch up because of it
        // is why the refresh button did nothing while a turn was live. Its
        // `.sending` user row must not veto the refresh either: the row is
        // `.sending` precisely because no terminal event ever arrived to
        // settle it, so waiting for it to clear waits for the dead socket.
        let streamLooksDead = isStreaming
            && (detachedPlaceholderID == streamingMessageID
                || streamBackgroundedAt != nil
                || Date.now.timeIntervalSince(streamingProgressAt) > Self.catchUpStallInterval)
        guard !hasPendingMessages || streamLooksDead else { return }
        if isStreaming && !streamLooksDead { return }
        if streamLooksDead {
            // Reconcile the frozen phase before the transcript refresh, so a
            // turn that finished while the phone was asleep is not left with a
            // spinner and a tool row that never settles.
            await recoverStalledStream()
        }
        // A manual refresh supersedes the server-turn backoff loop. Cancel it
        // so this refresh runs immediately; it re-arms below if the server
        // session is still running.
        serverTurnPollTask?.cancel()
        serverTurnPollTask = nil

        let capturedGeneration = conversationGeneration
        let localSnapshot = conversation
        let refreshed = await refreshActiveConversation()
        guard conversationGeneration == capturedGeneration else { return }
        guard let refreshed, let localSnapshot, localSnapshot.id == refreshed.id else { return }

        let newCount = Self.countNewMessages(local: localSnapshot, refreshed: refreshed)
        conversation = mergeConversationMetadata(from: localSnapshot, into: refreshed)
        if sendPhase == .idle {
            streamingPhase = .idle
        }
        if let conversation {
            var cacheCopy = conversation
            cacheCopy.contextPercent = nil
            cacheCopy.latestUsage = nil
            persistence.saveConversationCache(cacheCopy)
            onConversationChanged?()
        }
        if newCount > 0 {
            pendingNewMessageCount = newCount
        }
        restartPendingPollingIfNeeded()
        clearNotificationsForCurrentConversation()
        // A turn that was live when the app left gets its feed back. Any other
        // quiet stream is still owned by the send path's consumer and the
        // watchdog decides what to do with it, so only the row that was
        // detached is reattached here.
        if let detachedPlaceholderID, detachedPlaceholderID == streamingMessageID {
            await reattachStreamingTurnIfNeeded()
        }
        // A turn that was accepted before a force-quit has no row to detach and
        // no stream to lose, so the path above cannot see it. The outbox record
        // can, and this is the other moment the app is demonstrably back with
        // its transcript loaded: a launch that came up offline gets its one
        // attempt here instead of waiting for the next process.
        await reattachRestoredTurnIfNeeded()
        // Build 128.46: re-arm the server-turn watch if the session is still
        // running server-side (we cancelled it above to force this refresh).
        await startServerTurnWatchIfNeeded()
    }

    /// Attach to a turn the daemon is still running for this conversation.
    ///
    /// The live send reads a turn as a server-sent stream. iOS reaps that
    /// socket when the app is suspended without surfacing an error, so its
    /// `for await` neither ends nor yields: the bubble sits frozen while the
    /// daemon keeps producing. The turn itself is still there and the
    /// transport can ask for its frames again, so this reattaches and hands
    /// the frames to the same consumer the live send uses. A reattach is a
    /// second reader of one turn, not a second implementation of reading it.
    ///
    /// No-ops unless this device accepted a job for the conversation on
    /// screen, the daemon's own id for that job is known (the local job id is
    /// a hash of it and cannot be asked about), the daemon still holds it, and
    /// a streaming row is on screen. A turn that finished while the app was
    /// away is settled by the transcript refresh that already ran.
    private func reattachStreamingTurnIfNeeded() async {
        guard isPollingEnabled, conversation != nil, reattachTask == nil else { return }
        guard let conversationID = conversation?.id else { return }
        guard let placeholderID = streamingMessageID else { return }
        guard conversation?.messages.contains(where: { $0.id == placeholderID }) == true else { return }
        // A job this device sent has a daemon id in its outbox record. A turn
        // started elsewhere is the server-turn watch's problem, not this.
        //
        // The outbox record is not always there to be found, and that is the whole
        // problem. The record is settled when the app believes the turn is over, and
        // an app that lost the stream - backgrounded, reloaded, disconnected -
        // settles it while the daemon is still working. After that the reattach
        // had nothing to reattach to, and the turn was frozen on the screen for as
        // long as it took the operator to send another message to shake it loose.
        //
        // The daemon knows what it is running, so ask it.
        let record = outboxItems.first(where: {
            $0.conversationID == conversationID && $0.state == .accepted
        })
        let daemonJobID: String
        if let record, let id = record.daemonJobID, !id.isEmpty {
            daemonJobID = id
        } else if let asked = await heraldClient.runningJobID(forConversation: conversationID) {
            daemonJobID = asked
        } else {
            return
        }
        let jobID = record?.jobID ?? acceptedJobID
        guard let jobID else { return }
        // Ask before attaching. A turn the daemon no longer holds would answer
        // only an error frame, and writing a failure onto a bubble whose reply
        // is already in the transcript is worse than leaving it alone.
        guard let job = await heraldClient.jobState(daemonJobID: daemonJobID),
              !Self.isTerminalJobStatus(job.status) else { return }

        startReattachConsumer(
            record: record,
            conversationID: conversationID,
            placeholderID: placeholderID,
            jobID: jobID,
            daemonJobID: daemonJobID,
            reason: "after foreground"
        )
    }

    /// Attach to the turn that was live when the process was force-quit.
    ///
    /// A force-quit kills the app, not the turn: the daemon keeps working and
    /// its frames stay readable. Both things `reattachStreamingTurnIfNeeded`
    /// needs died with the process - the streaming row is gone and no stream
    /// owns one - so that path can never fire on launch. What survives is the
    /// outbox record, written when the job is accepted and carrying the
    /// conversation id, the client message id and the daemon's own job id, so
    /// this rebuilds the row and hands the turn to the same consumer a live
    /// send uses. The daemon's id is what makes the turn addressable at all:
    /// the local job id is a hash of it and cannot be asked about.
    ///
    /// One attempt per record per launch, and only for the conversation on
    /// screen. A job the daemon reports terminal is never reattached - its
    /// rows are already in the transcript, so the transcript is refreshed
    /// instead.
    func reattachRestoredTurnIfNeeded() async {
        guard !restartInProgress else { return }
        guard isPollingEnabled, let currentConversation = conversation else { return }
        let conversationID = currentConversation.id
        // A live send, or a reattach already in flight, owns the screen. A
        // second reader on one turn would apply every frame twice.
        guard reattachTask == nil, streamingMessageID == nil else { return }
        // Only a job this device accepted has a daemon id in its outbox
        // record. A turn started elsewhere is the server-turn watch's problem.
        guard let record = outboxItems.first(where: {
            $0.conversationID == conversationID
                && $0.state == .accepted
                && ($0.daemonJobID?.isEmpty == false)
        }), let daemonJobID = record.daemonJobID, !daemonJobID.isEmpty,
              let jobID = record.jobID else { return }
        // One attempt per record per launch: a feed that already ended in this
        // process is settled from the transcript, never reattached again.
        guard !launchReattachAttempted.contains(record.clientMessageID) else { return }
        // Ask before attaching. The daemon is the only authority on whether
        // the turn survived the relaunch, and a job it no longer holds answers
        // only an error frame.
        guard let job = await heraldClient.jobState(daemonJobID: daemonJobID) else {
            // Neither terminal nor refused - the transport could not answer.
            // Nothing is consumed: the outbox recovery pass settles a job the
            // relay cannot report, and the next launch may ask again.
            return
        }
        // The probe awaited: the user may have switched threads since.
        guard conversation?.id == conversationID else { return }
        if Self.isTerminalJobStatus(job.status) {
            // The turn ended while the app was gone. Its answer is written to
            // the transcript, so refresh that instead of attaching to a
            // finished job.
            launchReattachAttempted.insert(record.clientMessageID)
            appendLog(
                level: .info,
                "Job \(daemonJobID) is \(job.status) after relaunch - refreshing the transcript instead of reattaching"
            )
            await settleReattachFromTranscript(
                conversationID: conversationID,
                placeholderID: nil,
                jobID: nil
            )
            return
        }
        // The bubble the dead process was streaming into, when the cached
        // transcript still ends with it; a fresh row otherwise. A second
        // bubble for one turn would show the answer twice.
        let cachedPlaceholderID = currentConversation.messages.last.flatMap { last -> UUID? in
            guard last.sender == .herald,
                  last.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
                  last.status == .sending else { return nil }
            return last.id
        }
        let placeholderID = cachedPlaceholderID ?? UUID()
        if cachedPlaceholderID == nil {
            // Property, not the guard's copy: the row has to land in the
            // transcript the rest of the store (and the view) reads.
            self.conversation?.messages.append(Message(
                id: placeholderID,
                sender: .herald,
                content: "",
                jobID: jobID,
                status: .sending,
                isStreaming: true
            ))
            if let updated = self.conversation {
                persistence.saveConversationCache(updated)
            }
        }
        startReattachConsumer(
            record: record,
            conversationID: conversationID,
            placeholderID: placeholderID,
            jobID: jobID,
            daemonJobID: daemonJobID,
            reason: "after relaunch"
        )
    }

    /// Attach to the turn a conversation left behind when it went off screen.
    ///
    /// A screen switch inside the app is not a turn ending. The host keeps
    /// working, the outbox keeps the accepted record (navigation detaches
    /// instead of cancelling), and the rows arrive when the turn ends - but a
    /// transcript fetch cannot show a turn that has not ended, and the reader
    /// that was applying the frames belonged to the screen that closed. So a
    /// conversation opened while its accepted job is still alive attaches the
    /// same feed a live send reads, for THAT conversation, and every frame
    /// lands in that conversation's rows.
    ///
    /// The feed lives only as long as its conversation is on screen: switching
    /// away again detaches it (the consumer's own conversation guard drops the
    /// tail), and the next visit resumes it from the same outbox record. A job
    /// the daemon already finished is never reattached - its answer is in the
    /// transcript, so the transcript is refreshed instead.
    ///
    /// `conversationID` is the conversation that just became visible.
    func resumeTurnIfNeeded(for conversationID: UUID) async {
        guard !restartInProgress, isPollingEnabled else { return }
        // Only the conversation that just became visible. A turn belongs to the
        // conversation that sent it, never to whichever chat is open now.
        guard conversation?.id == conversationID else { return }
        // A live send, or a reader already running, owns the screen. A second
        // reader on one turn would apply every frame twice.
        guard reattachTask == nil, streamingMessageID == nil else { return }
        // Only a job this device sent carries the daemon's own id; the local
        // job id is a hash of it and cannot be asked about. A turn started
        // elsewhere is the server-turn watch's problem, not this one.
        guard let record = outboxItems.first(where: {
            $0.conversationID == conversationID
                && $0.state == .accepted
                && ($0.daemonJobID?.isEmpty == false)
        }), let daemonJobID = record.daemonJobID, !daemonJobID.isEmpty,
            let jobID = record.jobID else { return }
        // A stream this store already reads for that job is reused, never
        // duplicated: two readers of one turn would double every frame.
        guard activeStreams[jobID] == nil else { return }
        // Ask before attaching. A job the daemon no longer holds would answer
        // only an error frame, and writing a failure onto a row whose reply is
        // already in the transcript is worse than leaving it alone.
        guard let job = await heraldClient.jobState(daemonJobID: daemonJobID) else {
            // Neither terminal nor refused: the transport could not answer.
            // The outbox recovery pass settles a job the relay cannot report.
            return
        }
        // The probe awaited: the user may have opened another chat, or a send
        // may have taken the turn, while it was out.
        guard conversation?.id == conversationID else { return }
        guard reattachTask == nil, streamingMessageID == nil, activeStreams[jobID] == nil else { return }
        if Self.isTerminalJobStatus(job.status) {
            // The turn ended before this visit. The outbox record leaves
            // `.accepted` first - the turn is over and a record still claiming
            // to be in flight would hold this conversation's queue - then the
            // transcript that already holds the answer is reconciled in.
            if let terminalMessageID = job.message?.id {
                terminalizeOutboxItem(
                    record,
                    canonicalUserMessageID: record.clientMessageID,
                    terminalMessageID: terminalMessageID
                )
            } else if let idx = outboxItems.firstIndex(where: {
                $0.clientMessageID == record.clientMessageID
            }) {
                // No terminal row id to stamp on the user message, so the
                // delivered mark stays off (the same line the recovery pass
                // draws) and only the outbox itself settles.
                var updated = record
                updated.state = .terminal
                updated.lastError = nil
                updated.nextAttemptAt = nil
                outboxItems[idx] = updated
                persistOutbox()
                outboxStore.removeStagedAttachments(for: updated)
            }
            appendLog(level: .info, "Job \(daemonJobID) is \(job.status) on opening the chat - refreshing the transcript")
            await settleReattachFromTranscript(
                conversationID: conversationID,
                placeholderID: nil,
                jobID: nil
            )
            // That record was holding this conversation's queue; drain it now
            // instead of leaving the next message waiting for another visit.
            await submitNextEligible(for: conversationID)
            return
        }
        // The row the feed draws on: the one the transcript already carries for
        // this turn, or a fresh one. A second bubble for one turn would show
        // the answer twice.
        let existingRowID = conversation?.messages.last(where: {
            $0.jobID == jobID && $0.sender == .herald
        })?.id ?? conversation?.messages.last(where: {
            $0.sender == .herald
                && $0.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                && $0.status == .sending
        })?.id
        let placeholderID = existingRowID ?? UUID()
        if existingRowID == nil {
            // Property, not the guard's copy: the row has to land in the
            // transcript the rest of the store (and the view) reads.
            self.conversation?.messages.append(Message(
                id: placeholderID,
                sender: .herald,
                content: "",
                jobID: jobID,
                status: .sending,
                isStreaming: true
            ))
            if let updated = conversation {
                persistence.saveConversationCache(updated)
            }
        }
        startReattachConsumer(
            record: record,
            conversationID: conversationID,
            placeholderID: placeholderID,
            jobID: jobID,
            daemonJobID: daemonJobID,
            reason: "after switching back to the chat"
        )
    }

    /// Whether a frame from `attemptConversation` may touch the shared UI state.
    ///
    /// A stream belongs to the chat that started it, and that chat is not always
    /// the chat on screen: navigation detaches instead of cancelling, reattached
    /// feeds are read while whatever chat is open, and a turn started before the
    /// app switched threads keeps producing frames. Anything drawn once for the
    /// whole app - the live round badge, the stall banner, the send phase - must
    /// therefore be scoped, or one chat's progress shows up on another.
    ///
    /// An unknown attempt conversation (nil) is NOT allowed to write: skipping a
    /// cosmetic update is recoverable, painting it on the wrong chat is not.
    static func isCurrentConversation(_ attemptConversation: UUID?, showing: UUID?) -> Bool {
        guard let attemptConversation else { return false }
        return attemptConversation == showing
    }

    /// Whether a job status means the turn is over.
    ///
    /// The transports speak two vocabularies: the relay's words
    /// ("completed", "failed", ...) and the daemon's single normalized
    /// "terminal". Both mean nothing more will arrive for this job.
    static func isTerminalJobStatus(_ status: String) -> Bool {
        switch status.lowercased() {
        case "completed", "delivered", "succeeded", "success", "terminal",
             "failed", "cancelled", "canceled", "interrupted", "expired":
            return true
        default:
            return false
        }
    }

    /// Hand a reattached turn's frames to the consumer the live send uses.
    ///
    /// Both reattach entry points - a return from the background and a launch
    /// after a force-quit - end here, so every frame is applied by one
    /// implementation and the phases settle exactly as they do for a live
    /// turn.
    private func startReattachConsumer(
        record: ChatOutboxRecord?,
        conversationID: UUID,
        placeholderID: UUID,
        jobID: UUID,
        daemonJobID: String,
        reason: String
    ) {
        // Whatever brought us here, this record has had its attempt.
        if let record {
            launchReattachAttempted.insert(record.clientMessageID)
        }
        // One reader per turn. The suspended consumer is not coming back, and
        // cancelling it releases the send path's watchdog: that reports the
        // stall the existing polling fallback already settles, while this feed
        // repaints the row in the meantime. A second reader on the same row
        // would apply every frame twice.
        streamingTask?.cancel()
        streamingTask = nil
        // A fresh attempt generation, so nothing the old consumer still holds
        // can outlive this line and the reattached feed has its own identity.
        activeAttemptID = UUID()
        let attemptID = activeAttemptID
        acceptedJobID = jobID
        activeStreams[jobID] = placeholderID
        pendingStreamPlaceholders.remove(placeholderID)
        // The same state a live send shows when its transport drops and it
        // starts reading again; the first frame moves it to `.streaming`, and
        // the terminal cases clear it exactly as they do for a live send.
        streamingPhase = .reconnecting
        sendPhase = .restoringStream
        noteStreamingProgress()
        streamBackgroundedAt = nil
        if var conv = conversation,
           let idx = conv.messages.firstIndex(where: { $0.id == placeholderID }) {
            conv.messages[idx].isStreaming = true
            conv.messages[idx].jobID = jobID
            conv.messages[idx].toolActivity = "Restoring response stream…"
            conversation = conv
        }
        appendLog(level: .info, "Reattaching to job \(daemonJobID) \(reason)")

        let token = UUID()
        reattachToken = token
        reattachTask = Task { [weak self] in
            guard let self else { return }
            defer {
                if self.reattachToken == token {
                    self.reattachTask = nil
                    self.reattachToken = nil
                }
            }
            var state = StreamingContext(
                attemptID: attemptID,
                // A reattach reads a turn that belongs to a specific chat, which
                // is the one the outbox record names - not whichever chat happens
                // to be open when the frames arrive.
                conversationID: conversationID,
                // The outbox record's id is the user row this turn belongs to,
                // so a terminal frame settles the same item a live send would.
                clientMessageID: record?.clientMessageID ?? placeholderID,
                placeholderID: placeholderID,
                sendStartedAt: .now,
                // Nothing races this consumer for a watchdog: the terminal
                // cases are the only progress signal it needs.
                progressContinuation: nil,
                acceptedJobID: jobID,
                needsPollingFallback: true,
                reasoningStartedAt: nil
            )
            let stream = self.heraldClient.resumeStreaming(jobID: daemonJobID)
            for await update in stream {
                if Task.isCancelled { break }
                // A cancel, a retry, or a conversation switch supersedes this
                // attempt: stop feeding a turn the store no longer owns.
                if self.activeAttemptID != attemptID { break }
                if self.conversation?.id != conversationID { break }
                await self.applyStreamUpdate(update, state: &state)
            }
            self.acceptedJobID = state.acceptedJobID
            // The feed ended without ending the turn. Attaching again in this
            // launch would spin on the same tail, so the transcript - which is
            // written when a turn ends - settles the row instead. A record the
            // terminal frames already moved out of `.accepted` needs none of
            // this: it settled the way a live turn does.
            guard !Task.isCancelled,
                  self.activeAttemptID == attemptID,
                  self.conversation?.id == conversationID,
                  self.outboxItems.contains(where: {
                      $0.clientMessageID == (record?.clientMessageID ?? placeholderID)
                        && $0.state == .accepted
                  }) else { return }
            await self.settleReattachFromTranscript(
                conversationID: conversationID,
                placeholderID: placeholderID,
                jobID: jobID
            )
        }
    }

    /// Settle a turn whose resumed feed ended without a terminal frame.
    ///
    /// The transport watches the daemon's tail, so a stream that closes
    /// without finishing the turn is a feed that will not speak again: the
    /// daemon finished the turn and dropped the connection, or the socket
    /// died a second time. The transcript is the authority on how a turn
    /// ended, so the row stops claiming to be live and one refresh merges the
    /// result in - the answer appears if the turn did finish, and the row
    /// reads as interrupted if it did not. No further reattach is attempted
    /// for this record in this launch.
    private func settleReattachFromTranscript(
        conversationID: UUID,
        placeholderID: UUID?,
        jobID: UUID?
    ) async {
        // Ownership first: a row nothing is streaming into must not keep the
        // spinner, and the merge below settles only ownerless placeholders.
        if let jobID { activeStreams.removeValue(forKey: jobID) }
        if let placeholderID {
            flushPendingReasoning(placeholderID: placeholderID)
            flushPendingDeltas(placeholderID: placeholderID)
            if var conv = conversation,
               conv.id == conversationID,
               let idx = conv.messages.firstIndex(where: { $0.id == placeholderID }) {
                conv.messages[idx].isStreaming = false
                if conv.messages[idx].content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    conv.messages[idx].status = .failed
                    conv.messages[idx].errorCategory = "interrupted"
                }
                conversation = conv
            }
        }
        streamingPhase = .idle
        if sendPhase == .restoringStream { sendPhase = .idle }
        chatLiveActivity.endActivity()

        let generation = conversationGeneration
        guard let fresh = await refreshActiveConversation() else { return }
        guard generation == conversationGeneration, conversation?.id == fresh.id else { return }
        conversation = mergeConversationMetadata(from: conversation, into: fresh)
        if let conversation {
            var cacheCopy = conversation
            cacheCopy.contextPercent = nil
            cacheCopy.latestUsage = nil
            persistence.saveConversationCache(cacheCopy)
            onConversationChanged?()
        }
    }

    /// Build 124: count server messages that have no counterpart in the local
    /// snapshot — rows produced on another device that this device has not
    /// rendered. Identity uses the same hierarchy as the merge: id,
    /// clientMessageID+sender, jobID+sender, then content fingerprint.
    static func countNewMessages(local: Conversation?, refreshed: Conversation) -> Int {
        guard let local else { return 0 }
        guard local.id == refreshed.id else { return 0 }
        let localIDs = Set(local.messages.map(\.id))
        let localClientKeys = Set(local.messages.compactMap { msg in
            msg.clientMessageID.map { "\($0.uuidString)|\(msg.sender)" }
        })
        let localJobKeys = Set(local.messages.compactMap { msg in
            msg.jobID.map { "\($0.uuidString)|\(msg.sender)" }
        })
        let localFingerprints = Set(local.messages.map(Self.messageFingerprint))
        return refreshed.messages.filter { msg in
            if localIDs.contains(msg.id) { return false }
            if let cid = msg.clientMessageID,
               localClientKeys.contains("\(cid.uuidString)|\(msg.sender)") {
                return false
            }
            if let jid = msg.jobID,
               localJobKeys.contains("\(jid.uuidString)|\(msg.sender)") {
                return false
            }
            if localFingerprints.contains(Self.messageFingerprint(msg)) { return false }
            return true
        }.count
    }

    /// Merge a server-resolved message with whatever already streamed into the
    /// placeholder. A resolved message with empty content must never erase
    /// streamed text — that regression rendered every reply as a blank bubble.
    ///
    /// Originally added in B35 (`c5069af`) and removed by the Build 41 refactor
    /// (`71884b9`); restored for 2.4.0. `StreamedContentPreservationTests` covers it.
    static func mergeResolvedMessage(resolved: Message, streamedContent: String) -> Message {
        guard resolved.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              !streamedContent.isEmpty else {
            return resolved
        }
        var merged = resolved
        merged.content = streamedContent
        return merged
    }

    /// Internal rather than private so the merge invariants can be tested
    /// directly — this is the function that dropped completed replies in B39.
    func mergeConversationMetadata(
        from localConversation: Conversation?,
        into refreshedConversation: Conversation?
    ) -> Conversation? {
        guard var refreshedConversation else { return localConversation }
        guard let localConversation else { return refreshedConversation }

        // Build N+: refuse to merge across different conversations.  The
        // polling timer and stall-loop poll both call this with
        // `self.conversation` as the `from` — if the user switched
        // conversations during the await, `self.conversation` belongs to a
        // different session and its local-only messages would contaminate
        // the refreshed conversation's message list.
        guard localConversation.id == refreshedConversation.id else {
            return refreshedConversation
        }

        // Build 128.45 (out-of-order fix): refuse to splice local-only rows
        // across a SESSION re-point. The same local UUID can be re-pointed
        // at a different native session when the gateway resumes/recreates a
        // session (ensureSessionForSwitch, 4001 retry). Before this guard the
        // old session's cached rows were treated as "local only" and spliced
        // into the new session's thread - two server sessions shown as one,
        // with the older rows appearing BELOW the newer ones (the 10:47 B →
        // 10:49 B → 10:43 A → 10:44 A inversion). If the refreshed
        // conversation lives under a different native session than the local
        // cache, the server is authoritative for the NEW session: drop the
        // local cache entirely instead of contaminating it.
        if let refreshedKey = refreshedConversation.sessionKey,
           let localKey = localConversation.sessionKey,
           refreshedKey != localKey {
            Self.logger.warning(
                "Build 128.45: conversation \(localConversation.id.uuidString.prefix(8)) re-pointed from session \(localKey) to \(refreshedKey) - discarding stale local cache"
            )
            return refreshedConversation
        }

        // Preserve user-set titles — only accept the server's title if the local
        // title is still a default placeholder. This prevents a late server-derived
        // title from overwriting a user rename.
        let defaultTitles: Set<String> = ["New Chat", "Kallisti"]
        if !defaultTitles.contains(localConversation.title) {
            refreshedConversation.title = localConversation.title
        }

        if refreshedConversation.latestUsage == nil {
            refreshedConversation.latestUsage = localConversation.latestUsage
        }

        // The daemon is authoritative about which model a chat runs on, so its
        // answer wins whenever it gives one. It is optional on the wire, though,
        // and a daemon that omits it would blank a model this device already
        // knew - which would put the chip back to "Model" for a chat that has
        // been answering with one all along.
        if ErisHeraldClient.nonEmpty(refreshedConversation.model) == nil {
            refreshedConversation.model = localConversation.model
        }

        // Local id → index in refreshedConversation.messages, for messages the
        // server returned under a different id.  The anchor splice below needs
        // this: the server mints its own message ids (http_facade.py:281), so id
        // equality alone can never recognise a local message that the server
        // *did* return.
        var localToRefreshedIndex: [UUID: Int] = [:]

        // The app's live assistant rows that never learned a job id. Each one is a
        // turn the daemon finished but the app could not match to it.
        let unjobbedPlaceholders = localConversation.messages.filter {
            $0.sender == .herald && $0.isStreaming && $0.jobID == nil
        }

        for index in refreshedConversation.messages.indices {
            let remote = refreshedConversation.messages[index]

            // Prefer exact UUID match (works when the relay echoes back the same ID).
            var local: Message?
            if let byID = localConversation.messages.first(where: { $0.id == remote.id }) {
                local = byID
            } else if let remoteClientMessageID = remote.clientMessageID {
                local = localConversation.messages.first(where: {
                    $0.id == remoteClientMessageID || $0.clientMessageID == remoteClientMessageID
                })
            } else if let remoteJobID = remote.jobID {
                // Fallback: the streaming placeholder had a client-generated UUID that
                // differs from the server-assigned message ID.  Match on jobID + sender.
                //
                // B40: this used to additionally require the local message to
                // carry toolActivities/codeDiff/reasoning, so a plain-text reply
                // never matched — which also meant B39 T5's empty-content and
                // truncation guards below never ran for the most common shape of
                // answer. The artifact copies are each guarded on their own.
                local = localConversation.messages.first(where: {
                    $0.jobID == remoteJobID
                        && $0.sender == remote.sender
                        && $0.sender == .herald
                })
            }
            // A placeholder that never learned its job id cannot be matched by id,
            // clientMessageID or jobID. The id comes from the ack, and an ack that never
            // arrived leaves it without one - so every branch above finds nothing and the
            // daemon's finished answer sits in the transcript while the app shows an
            // empty bubble that no refresh will ever fill.
            //
            // This is not specific to a remote row that carries a job id. The daemon's
            // answer row can arrive with no job or client id at all, which is exactly
            // the case this fallback used to miss: it lived inside the `remoteJobID`
            // branch, so a refreshed answer without one left the placeholder stranded.
            // When there is exactly one such placeholder, it belongs to the server's
            // row: the app has one live assistant row and the daemon has one assistant
            // row it could not be matched to.
            if local == nil,
               remote.sender == .herald,
               unjobbedPlaceholders.count == 1,
               index == refreshedConversation.messages.lastIndex(where: { $0.sender == .herald })
            {
                local = unjobbedPlaceholders[0]
            }

            guard let local else { continue }

            localToRefreshedIndex[local.id] = index

            // A refresh can land while this turn is still streaming: the
            // daemon writes the answer row at turn start, so the fetched
            // conversation already carries it under the server's id. If the
            // merge adopted that id, every later stream frame - aimed at the
            // placeholder id - would miss, leaving the bubble blank and the
            // thinking indicator gone until a push. Keep the placeholder's
            // identity and liveness, and merge in whatever the server knows.
            if local.isStreaming {
                refreshedConversation.messages[index].id = local.id
                // The daemon's row knows whether the turn is over - but only when
                // the daemon said so. A row that arrives mid-turn carries no word,
                // and it must keep the placeholder's thinking state: the stream
                // still targets that placeholder, and a row that lost it froze on
                // its first words.
                //
                // A row the daemon has finished must not keep the app's streaming
                // state. That is an empty bubble that never fills, and no refresh
                // would ever change it.
                let finished = remote.serverState == "complete"
                    || remote.serverState == "failed"
                refreshedConversation.messages[index].isStreaming = !finished
                refreshedConversation.messages[index].status = finished
                    ? remote.status
                    : local.status
                if local.content.count > refreshedConversation.messages[index].content.count {
                    refreshedConversation.messages[index].content = local.content
                }
                if !local.attachments.isEmpty {
                    refreshedConversation.messages[index].attachments = local.attachments
                }
                if !local.toolActivities.isEmpty {
                    refreshedConversation.messages[index].toolActivities = local.toolActivities
                }
                if !local.reasoning.isEmpty {
                    refreshedConversation.messages[index].reasoning = local.reasoning
                    refreshedConversation.messages[index].reasoningDuration = local.reasoningDuration
                }
            }

            // B39 T5: defence in depth — if the local (streamed) message has
            // non-empty content and the server's version is empty or a strict
            // prefix, keep the locally-rendered text. This protects against a
            // server refetch clobbering a good streamed answer with a truncated
            // or empty version.
            //
            // Added in B39 (`6c90009`), reverted by the Build 41 refactor
            // (`71884b9`), restored for 2.4.0. Covered by
            // `B40ConversationMergeTests.emptyServerCopyDoesNotBlankAPlainReply`.
            let localContent = local.content.trimmingCharacters(in: .whitespacesAndNewlines)
            let remoteContent = refreshedConversation.messages[index].content
                .trimmingCharacters(in: .whitespacesAndNewlines)
            if !localContent.isEmpty {
                if remoteContent.isEmpty {
                    Self.logger.error(
                        "B39 T5: server returned empty content for message \(remote.id) (jobId=\(String(describing: remote.jobID))), keeping local text (len=\(localContent.count))"
                    )
                    refreshedConversation.messages[index].content = local.content
                } else if localContent.count > remoteContent.count,
                          localContent.hasPrefix(remoteContent) {
                    Self.logger.error(
                        "B39 T5: server content (len=\(remoteContent.count)) is a strict prefix of local (len=\(localContent.count)) for message \(remote.id) — keeping streamed text"
                    )
                    refreshedConversation.messages[index].content = local.content
                }
            }

            if !local.toolActivities.isEmpty {
                refreshedConversation.messages[index].toolActivities = local.toolActivities
                refreshedConversation.messages[index].toolActivity = local.toolActivity
            }

            if let diff = local.codeDiff, refreshedConversation.messages[index].codeDiff == nil {
                refreshedConversation.messages[index].codeDiff = diff
            }

            // The route arrived on the turn's opening frame, not on the row the
            // daemon stores, so a transcript refresh arrives without one. Keep
            // the local copy or the badge disappears on the next poll.
            if let route = local.route, refreshedConversation.messages[index].route == nil {
                refreshedConversation.messages[index].route = route
            }

            // The receipt under a live turn comes from the terminal frame, and a
            // refresh can land before the row it belongs to is readable: the row
            // is written by the worker that won the frame, a beat after the client
            // is told the turn finished. When that happened the refreshed row
            // carried no `accounting` at all, and adopting it erased the footer
            // that had just been drawn. That is why the footer looked like it
            // worked in some sessions and vanished in others: it depended on
            // whether a session refresh raced the row write.
            //
            // Keep whichever copy actually measured something. The refreshed row
            // wins on every field it has, because it is the record; the local one
            // fills a hole rather than being overwritten by one.
            let refreshedReceipt = refreshedConversation.messages[index].accounting
            let localReceipt = local.accounting
            if refreshedReceipt == nil, let localReceipt, !localReceipt.isEmpty {
                refreshedConversation.messages[index].accounting = localReceipt
            } else if let refreshedReceipt, let localReceipt, !localReceipt.isEmpty {
                refreshedConversation.messages[index].accounting = TurnAccounting(
                    model: refreshedReceipt.model ?? localReceipt.model,
                    provider: refreshedReceipt.provider ?? localReceipt.provider,
                    promptTokens: refreshedReceipt.promptTokens ?? localReceipt.promptTokens,
                    completionTokens: refreshedReceipt.completionTokens ?? localReceipt.completionTokens,
                    cachedTokens: refreshedReceipt.cachedTokens ?? localReceipt.cachedTokens,
                    durationMs: refreshedReceipt.durationMs ?? localReceipt.durationMs,
                    rounds: refreshedReceipt.rounds ?? localReceipt.rounds,
                    contextTokens: refreshedReceipt.contextTokens ?? localReceipt.contextTokens,
                    contextWindow: refreshedReceipt.contextWindow ?? localReceipt.contextWindow,
                    costUSD: refreshedReceipt.costUSD ?? localReceipt.costUSD,
                    sessionCostUSD: refreshedReceipt.sessionCostUSD ?? localReceipt.sessionCostUSD,
                    pricedAnswers: refreshedReceipt.pricedAnswers ?? localReceipt.pricedAnswers,
                    sessionAnswers: refreshedReceipt.sessionAnswers ?? localReceipt.sessionAnswers,
                    sessionTurns: refreshedReceipt.sessionTurns ?? localReceipt.sessionTurns,
                    toolCalls: refreshedReceipt.toolCalls ?? localReceipt.toolCalls,
                    capped: refreshedReceipt.capped ?? localReceipt.capped,
                    wrappedUp: refreshedReceipt.wrappedUp ?? localReceipt.wrappedUp
                )
            }

            if !local.reasoning.isEmpty {
                if refreshedConversation.messages[index].reasoning.isEmpty {
                    Self.logger.info("REASON_DBG merge COPY_LOCAL_TO_REFRESHED idx=\(index) localLen=\(local.reasoning.count) remoteLen=\(refreshedConversation.messages[index].reasoning.count)")
                } else {
                    Self.logger.warning("REASON_DBG merge OVERWRITE_NONEMPTY idx=\(index) localLen=\(local.reasoning.count) remoteLen=\(refreshedConversation.messages[index].reasoning.count) - remote wins (this is the bug if it happens)")
                }
                refreshedConversation.messages[index].reasoning = local.reasoning
                if local.reasoningDuration != nil {
                    refreshedConversation.messages[index].reasoningDuration = local.reasoningDuration
                }
            } else if !refreshedConversation.messages[index].reasoning.isEmpty {
                Self.logger.info("REASON_DBG merge LOCAL_EMPTY idx=\(index) remoteLen=\(refreshedConversation.messages[index].reasoning.count) - remote reasoning kept, no local to copy")
            }

            if !local.attachments.isEmpty {
                refreshedConversation.messages[index].attachments = mergeAttachments(
                    local.attachments,
                    onto: refreshedConversation.messages[index].attachments
                )
            }

            // Build 23: a remote user message with deliveryStatus "delivered"
            // must not overwrite a local user row that is still .sending or
            // .sent — the green check is a final-delivery signal, not a
            // connection signal.  Only a credible terminal result can mark
            // the outgoing row delivered.
            if local.sender == .user,
               refreshedConversation.messages[index].status == .delivered,
               local.status == .sending || local.status == .sent {
                refreshedConversation.messages[index].status = local.status
            }

            // Once identity reconciliation proves these are the same row, its
            // displayed creation time is immutable. This protects both user
            // and assistant bubbles when a later history timestamp lookup is
            // temporarily unavailable and the wire decoder falls back to now.
            refreshedConversation.messages[index].timestamp = local.timestamp
        }

        // Turn projection dedup.  Kallisti persists one assistant row per tool
        // boundary; the matching loop above copies the placeholder's reasoning and
        // tool timeline onto EVERY row sharing that jobId.  Keep those artifacts
        // only on the last row of each jobId so the UI shows one "Thought process"
        // card per turn.
        //
        // B18: grouped by jobId across the whole array rather than by contiguous
        // run.  The B17 contiguous scan broke on any interruption — a nil-jobId
        // tool row, a system row, or a local-only message spliced in by the anchor
        // pass — and each fragment then kept its own reasoning card, which is the
        // "thought bubbles above and below the answer" report.
        do {
            var lastIndexForJob: [UUID: Int] = [:]
            for (index, message) in refreshedConversation.messages.enumerated()
            where message.sender == .herald {
                guard let jobID = message.jobID else { continue }
                lastIndexForJob[jobID] = index
            }
            for (index, message) in refreshedConversation.messages.enumerated()
            where message.sender == .herald {
                guard let jobID = message.jobID,
                      let keepIndex = lastIndexForJob[jobID],
                      keepIndex != index else { continue }
                // B84: never strip a still-streaming row. The live placeholder
                // shares its jobId with server-persisted tool-boundary rows; the
                // lastIndexForJob scan sees the persisted rows AFTER the
                // placeholder and strips the placeholder's reasoning/tool rail
                // mid-stream, which is the "thinking bubble disappears when tool
                // bubbles appear below" report. A row that is streaming is the
                // CURRENT projection — keep its live artifacts until it settles.
                if message.isStreaming { continue }
                if !refreshedConversation.messages[index].reasoning.isEmpty {
                    Self.logger.debug(
                        "Turn projection: stripping reasoning from row \(index) of jobId \(jobID) (kept on row \(keepIndex))"
                    )
                    refreshedConversation.messages[index].reasoning = ""
                    refreshedConversation.messages[index].reasoningDuration = nil
                }
                if !refreshedConversation.messages[index].toolActivities.isEmpty {
                    refreshedConversation.messages[index].toolActivities = []
                    refreshedConversation.messages[index].toolActivity = nil
                }
            }
        }

        // B40 P0-1: preserve EVERY local message the refreshed payload is
        // missing — not just streaming placeholders and artifact-carrying
        // replies.
        //
        // This merge is fed `heraldClient.currentConversation`, which after a
        // send is the POST /v1/messages payload: a conversation containing
        // *only the user message just sent* (http_facade.py:795). The old
        // predicate kept a resolved reply only when it carried reasoning,
        // toolActivities or a codeDiff — so a plain-text answer (the normal
        // shape for models that emit no reasoning_content) matched nothing and
        // was dropped by `.finished` immediately after the delivered check and
        // the completion haptic. That is the "every indicator says done, no
        // reply on screen" P0.
        //
        // Dropping a message the server merely hasn't caught up on is never
        // correct here; keep it and let a real conversation fetch reconcile.
        //
        // Added in B40 (`dc151db`), reverted by the Build 41 refactor
        // (`71884b9`), restored for 2.4.0.
        let refreshedIDs = Set(refreshedConversation.messages.map(\.id))
        // Keyed by sender as well as jobID: a user message and the reply it
        // produced share a jobID, and dropping the prompt because the server
        // returned the answer would be its own bug.
        let refreshedJobKeys = Set(
            refreshedConversation.messages.compactMap { message in
                message.jobID.map { "\($0.uuidString)|\(message.sender)" }
            }
        )
        // Build 102 P0-C: clientMessageID is the AUTHORITATIVE identity for
        // a user row — it travels from the outbox primary key through every
        // connector response. session_store._message_to_dict returns it on
        // every user message (http_facade.py user rows). Keyed by sender so
        // an assistant row carrying the same clientMessageID is a different
        // identity and never collides. Identity-by-clientMessageID is checked
        // BEFORE fingerprint fallback per marching orders §7 reconciliation
        // hierarchy: (1) canonical id, (2) clientMessageID+sender,
        // (3) jobID+sender, (4) content fingerprint (legacy only).
        let refreshedClientMessageKeys = Set(
            refreshedConversation.messages.compactMap { message in
                message.clientMessageID.map { "\($0.uuidString)|\(message.sender)" }
            }
        )
        // Fingerprint → the refreshed indices carrying it, oldest first.  The
        // set is what the dedupe checks; the map is what makes a deduped local
        // message *anchorable* (see the claim loop below).
        var refreshedIndicesByFingerprint: [String: [Int]] = [:]
        for (index, message) in refreshedConversation.messages.enumerated() {
            refreshedIndicesByFingerprint[Self.messageFingerprint(message), default: []].append(index)
        }
        let refreshedFingerprints = Set(refreshedIndicesByFingerprint.keys)

        // A streamed agent turn is accumulated locally, while history stores
        // one assistant row per tool boundary. Recognize that complete run
        // before preserving the local bubble, then keep its artifacts on the
        // final persisted segment.
        var segmentedLocalIDs = Set<UUID>()
        for local in localConversation.messages where local.sender == .herald && !local.isStreaming {
            guard !refreshedIDs.contains(local.id),
                  !refreshedFingerprints.contains(Self.messageFingerprint(local)) else { continue }
            let localText = Self.normalizedMessageContent(local.content)
            guard !localText.isEmpty else { continue }
            for start in refreshedConversation.messages.indices {
                guard refreshedConversation.messages[start].sender == .herald else { continue }
                var end = start
                var pieces: [String] = []
                while end < refreshedConversation.messages.count,
                      refreshedConversation.messages[end].sender == .herald {
                    pieces.append(refreshedConversation.messages[end].content)
                    let joined = Self.normalizedMessageContent(pieces.joined(separator: " "))
                    if pieces.count >= 2, joined == localText,
                       joined.count >= Int(Double(localText.count) * 0.9) {
                        segmentedLocalIDs.insert(local.id)
                        refreshedConversation.messages[end].toolActivities = local.toolActivities
                        refreshedConversation.messages[end].toolActivity = local.toolActivity
                        refreshedConversation.messages[end].codeDiff = local.codeDiff
                        refreshedConversation.messages[end].reasoning = local.reasoning
                        refreshedConversation.messages[end].reasoningDuration = local.reasoningDuration
                        break
                    }
                    if joined.count > localText.count { break }
                    end += 1
                }
                if segmentedLocalIDs.contains(local.id) { break }
            }
        }

        // B21: a local message deduped by *fingerprint* must also be recorded in
        // `localToRefreshedIndex`, because that map is what the anchor walk-back
        // below treats as "this local message exists in the refreshed array".
        //
        // The matching loop above can only recognise a message by id,
        // clientMessageID or jobID — and the connector supplies none of those
        // for a **user** row.  `session_store._message_to_dict` hardcodes
        // `"clientMessageId": None`, and `jobId` comes from the
        // `get_message_job_id` map, which is only written for assistant rows and
        // only for 120s after the producing job completes.
        //
        // So on a real refresh the previous *reply* is matchable and the prompt
        // between it and the live placeholder is not.  The walk-back skipped the
        // prompt, anchored the placeholder to the reply above it, and spliced it
        // in one slot too high — the follow-up question rendering *below* the
        // answer it produced.  Observed 2.4.1(20), 2026-07-30 23:58.
        //
        // Deduping already proved these are the same message; recording where
        // the server put it costs nothing and closes the identity gap.
        // `B21FollowUpOrderTests` covers it.
        var claimedRefreshedIndices = Set(localToRefreshedIndex.values)
        var localOnly: [Message] = []
        for message in localConversation.messages {
            if segmentedLocalIDs.contains(message.id) { continue }
            if refreshedIDs.contains(message.id) { continue }
            // Build 102 P0-C: clientMessageID is the AUTHORITATIVE identity for
            // a user row. When the refreshed conversation carries a server
            // twin with the same clientMessageID+sender, the local optimistic
            // row is COLLASED onto it (per marching orders §7 step 6) — the
            // server's canonical message id takes over, and the local row's
            // attachment metadata is preserved by the post-merge attachment
            // logic below.  This is checked BEFORE the jobID+sender path so
            // a user prompt is matched to its server twin even when the
            // server's jobID lookup is stale or missing.
            if let clientMsgID = message.clientMessageID,
               refreshedClientMessageKeys.contains("\(clientMsgID.uuidString)|\(message.sender)") {
                // Find the matching refreshed index — there must be exactly
                // one (the server twin), claim it, and record the mapping.
                if let twinIdx = refreshedConversation.messages.firstIndex(where: {
                    $0.clientMessageID == clientMsgID && $0.sender == message.sender
                }) {
                    if !claimedRefreshedIndices.contains(twinIdx) {
                        claimedRefreshedIndices.insert(twinIdx)
                        localToRefreshedIndex[message.id] = twinIdx
                        continue
                    }
                    // Twin already claimed by a sibling local row (e.g.
                    // another optimistic copy). Fall through to localOnly.
                }
            }
            // The server assigns its own message ids; jobID and content are the
            // only cross-identity handles we have, and matching on them keeps
            // the same answer from appearing twice.
            if let jobID = message.jobID,
               refreshedJobKeys.contains("\(jobID.uuidString)|\(message.sender)") {
                // Build 28: a local terminal row with streamed content
                // must not be dropped just because the server snapshot
                // contains a partial/tool-boundary row tagged with the
                // same jobID.  The server tags every assistant row since
                // job_started_at with the job ID; only the final stop
                // row carries the complete answer.  If the local row has
                // content and the server row is a prefix/subset, keep
                // the local row so it reaches the splice.
                let localContent = message.content.trimmingCharacters(in: .whitespacesAndNewlines)
                if localContent.isEmpty {
                    // B84: keep a LIVE streaming placeholder even when its content
                    // is still empty (tools in flight, reasoning streaming). The
                    // B28 guard below was written for *terminal* rows; dropping a
                    // live placeholder here replaced the thinking bubble + tool
                    // rail with a stale server row mid-turn, which reads as
                    // "thinking gone once tool bubbles appear".
                    if !message.isStreaming { continue }
                }
                // Non-empty local content: keep and let the splice
                // anchor it.  The B39 T5 guard (above) already protects
                // against empty/prefix server copies for matched rows;
                // this extends that protection to the dedupe path.
                Self.logger.debug(
                    "B28: preserving local terminal row \(message.id.uuidString.prefix(8)) (jobId=\(jobID.uuidString.prefix(8))) despite refreshed jobKey match — local content is non-empty"
                )
            }
            if !message.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
               let candidates = refreshedIndicesByFingerprint[Self.messageFingerprint(message)] {
                // Claim the first row this fingerprint owns that no other local
                // message has taken, so a question asked twice in one chat maps
                // to two distinct rows rather than collapsing onto the first.
                if let claim = candidates.first(where: { !claimedRefreshedIndices.contains($0) }) {
                    claimedRefreshedIndices.insert(claim)
                    localToRefreshedIndex[message.id] = claim
                    continue
                }
                // Build 118: If the local message is a user prompt whose content is already
                // represented in the refreshed conversation, do NOT append as localOnly.
                if message.sender == .user {
                    Self.logger.info("Build 118: collapsing duplicate local user message \(message.id.uuidString.prefix(8)) matching existing claimed candidate")
                    continue
                }
                // Build 30: all fingerprint candidates were already claimed.
                // Fall through to append as a local-only message, which the
                // anchor-splice pass will re-insert after its nearest neighbour.
                // The old unconditional `continue` silently dropped the terminal
                // row — this was HOLE 1 in the 2:03:06 disappearance.
            }
            localOnly.append(message)
        }

        // A streaming placeholder that survives a merge has, by definition, no live
        // stream behind it any more — the stream that owned it is the one that triggered
        // this merge.  Leaving isStreaming=true renders a permanently animating bubble
        // that never receives its completion marker.
        //
        // Named separately rather than shadowing `localOnly`: Swift does not allow
        // redeclaring a binding in the same scope.
        // B19: the assumption above — that surviving a merge proves the stream
        // is gone — is false, and it was killing live turns.
        //
        // Conversation refreshes are also fired on a timer while a job is still
        // running, so a merge is NOT evidence that the stream ended.  On a
        // tool-heavy turn the agent emits tool events for tens of seconds before
        // any text, so the placeholder is legitimately empty at that moment.
        // The refresh then settled it and, finding no content and no reasoning,
        // marked it .failed/"empty_response" — which is the REGENERATE chip.
        // The real answer arrived seconds later and had nowhere to land.
        //
        // Observed 2026-07-30 23:15: job ran 23:15:42→23:16:35, refreshes at
        // :15:52, :16:00, :16:07, :16:12 killed the turn, and the reply (1357
        // chars, finish_reason=stop) was never rendered.  It only ever hit slow
        // turns, because a fast reply produces text before the first refresh.
        //
        // `activeStreams` is the authority on whether a stream still owns a
        // placeholder; only settle the ones nothing is streaming into.
        //
        // Build 108 WS-D: Do NOT settle as empty_response if the job is still
        // running. Stream ownership and server state, not empty text, decide
        // whether a response failed.
        var livePlaceholders = Set(activeStreams.values).union(pendingStreamPlaceholders)
        if let serverTurnPlaceholderID { livePlaceholders.insert(serverTurnPlaceholderID) }
        let settledLocalOnly: [Message] = localOnly.map { message in
            guard message.isStreaming else { return message }
            guard !livePlaceholders.contains(message.id) else { return message }
            var settled = message
            settled.isStreaming = false
            // Only mark as empty_response if we have a job that has definitively
            // ended (not running). If no job is associated, keep as in-progress
            // so the polling fallback can resolve it.
            if settled.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
               settled.reasoning.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                // Check if this placeholder has an associated job that is NOT running
                if let jobID = activeStreams.first(where: { $0.value == message.id })?.key {
                    // Job exists but is not in activeStreams (already removed)
                    // This means the job has ended - safe to mark as empty_response
                    settled.status = .failed
                    settled.errorCategory = "empty_response"
                }
                // If no job found, leave as in-progress - polling will resolve
            }
            return settled
        }

        if !localOnly.isEmpty {
            Self.logger.info(
                "Merge preserved \(localOnly.count) local message(s) absent from the refreshed conversation"
            )
            // D2b: Splice local-only messages at their anchored position
            // instead of sorting by timestamp.  Sorting mixed two clocks
            // (host utcnow() vs phone Date.now) and inverted order when
            // skew exceeded the inter-message gap (~sub-second).
            //
            // Algorithm: for each local-only message, find the last local
            // message that precedes it AND exists in the refreshed array.
            // Insert after that anchor.  Messages with no anchor append.
            //
            // Build 119 — sub-session truncation guard. When the server
            // history is truncated (server returned fewer messages than
            // local holds) the D2b walk-back's "last local predecessor
            // that exists in the refreshed array" is forced to be an OLD
            // row (no newer local row survives in the truncated payload).
            // The splice then inserts the new local-only message right
            // after that old anchor — visibly at the TOP of the thread,
            // above the older server rows it was supposed to follow. That
            // is the "follow-up lands above the conversation it belongs
            // to" bug seen when a sub-session (new native session_id) is
            // created and the server returns a partial history.
            //
            // Invariant: a stale/truncated server refresh must NEVER
            // move a local-only message above an older server row that
            // already exists locally. When the server is behind, append
            // all local-only messages to the END of the transcript so
            // they stay chronologically below the existing server rows.
            // A subsequent refresh that returns the full history will
            // re-anchor them properly via the D2b splice below.
            let serverIsTruncated = refreshedConversation.messages.count < localConversation.messages.count
                        if serverIsTruncated {
                            Self.logger.warning(
                                "Build 128.52: server history truncated (server=\\(refreshedConversation.messages.count) < local=\\(localConversation.messages.count)) - splicing \\(settledLocalOnly.count) local-only message(s) with successor-aware anchors instead of blind appending"
                            )
                            // Build 119 originally appended EVERY local-only row to the
                            // end whenever the server returned fewer rows than local
                            // holds. That prevented the follow-up-above-older-rows bug
                            // but created its mirror: STALE older local rows landed
                            // BELOW newer server rows in the same thread (2026-08-16
                            // screenshot: 7:29 PM prompts rendered below 7:37 PM
                            // content). Splice each row at its transcript anchor:
                            // insert immediately BEFORE the first local successor that
                            // exists in the refreshed array, which preserves local
                            // transcript order for both old and new local-only rows.
                            // Rows with no represented successor (true newest rows)
                            // append to the end, preserving the Build 119 invariant.
                            let localMessages = localConversation.messages
                            var refreshedIDsForAnchor = Set(refreshedConversation.messages.map(\.id))
                            refreshedIDsForAnchor.formUnion(localToRefreshedIndex.keys)
                            for localMsg in settledLocalOnly {
                                let localIdx = localMessages.firstIndex(where: { $0.id == localMsg.id })
                                var successorIndex: Int?
                                if let localIdx {
                                    for successor in localMessages[localMessages.index(after: localIdx)...] {
                                        if let index = refreshedConversation.messages.firstIndex(where: { $0.id == successor.id })
                                            ?? localToRefreshedIndex[successor.id] {
                                            successorIndex = index
                                            break
                                        }
                                    }
                                }
                                if let successorIndex {
                                    refreshedConversation.messages.insert(localMsg, at: successorIndex)
                                    for (localID, idx) in localToRefreshedIndex where idx >= successorIndex {
                                        localToRefreshedIndex[localID] = idx + 1
                                    }
                                    localToRefreshedIndex[localMsg.id] = successorIndex
                                } else {
                                    refreshedConversation.messages.append(localMsg)
                                    localToRefreshedIndex[localMsg.id] = refreshedConversation.messages.count - 1
                                }
                                refreshedIDsForAnchor.insert(localMsg.id)
                            }
                        } else {
                let localMessages = localConversation.messages
                // This is deliberately mutable.  Local-only messages are inserted
                // in transcript order, and each insertion must become an anchor for
                // the next one.  Keeping this set frozen meant a streamed assistant
                // placeholder could only anchor to the older server row, so it was
                // inserted *above* its just-inserted optimistic user prompt.
                // Anchorable = every id the refreshed array can be addressed by: its own ids
                // PLUS the local ids the matching loop proved are the same message under a
                // server-assigned id.  Without the second half the walk-back at :1743 falls off
                // the front of the array, anchorID stays nil, and the message is appended to the
                // end of the transcript — replies rendering above the prompt that produced them.
                var refreshedIDsForAnchor = Set(refreshedConversation.messages.map(\.id))
                refreshedIDsForAnchor.formUnion(localToRefreshedIndex.keys)

                for localMsg in settledLocalOnly {
                    // Find the anchor: the last message before localMsg in the
                    // local array that also exists in the refreshed array.
                    var anchorID: UUID? = nil
                    if let localIdx = localMessages.firstIndex(where: { $0.id == localMsg.id }) {
                        for predecessor in localMessages[..<localIdx].reversed() {
                            if refreshedIDsForAnchor.contains(predecessor.id) {
                                anchorID = predecessor.id
                                break
                            }
                        }
                    }

                    if let anchorID {
                        // The anchor may be addressed either by its own id in the refreshed
                        // array or by the local id of its server twin. Resolve both.
                        let anchorIdx = refreshedConversation.messages.firstIndex(where: { $0.id == anchorID })
                            ?? localToRefreshedIndex[anchorID]
                        if let anchorIdx {
                            refreshedConversation.messages.insert(localMsg, at: anchorIdx + 1)
                            // Every index at or past the insertion point shifted by one.
                            for (localID, idx) in localToRefreshedIndex where idx > anchorIdx {
                                localToRefreshedIndex[localID] = idx + 1
                            }
                            localToRefreshedIndex[localMsg.id] = anchorIdx + 1
                        } else {
                            refreshedConversation.messages.append(localMsg)
                            localToRefreshedIndex[localMsg.id] = refreshedConversation.messages.count - 1
                        }
                    } else if let localIdx = localMessages.firstIndex(where: { $0.id == localMsg.id }) {
                        // Build 114: a local-only row at the beginning of the local
                        // transcript has no predecessor to anchor to. Appending it
                        // moved old prompts below newer server history. Use the first
                        // represented successor as a right-hand anchor and insert the
                        // row immediately before it. Transcript identity, not clocks,
                        // remains the ordering authority.
                        var successorIndex: Int?
                        for successor in localMessages[localMessages.index(after: localIdx)...] {
                            if let index = refreshedConversation.messages.firstIndex(where: { $0.id == successor.id })
                                ?? localToRefreshedIndex[successor.id] {
                                successorIndex = index
                                break
                            }
                        }
                        if let successorIndex {
                            refreshedConversation.messages.insert(localMsg, at: successorIndex)
                            for (localID, idx) in localToRefreshedIndex where idx >= successorIndex {
                                localToRefreshedIndex[localID] = idx + 1
                            }
                            localToRefreshedIndex[localMsg.id] = successorIndex
                        } else {
                            refreshedConversation.messages.append(localMsg)
                            localToRefreshedIndex[localMsg.id] = refreshedConversation.messages.count - 1
                        }
                    } else {
                        refreshedConversation.messages.append(localMsg)
                        localToRefreshedIndex[localMsg.id] = refreshedConversation.messages.count - 1
                    }
                    refreshedIDsForAnchor.insert(localMsg.id)
                }
            }
        }

        // 2026-08-07: final invariant, not another targeted patch. This
        // function reconciles two independently-computed views of the same
        // conversation (an SSE-driven local update and a server refresh)
        // from multiple call sites, several of which run concurrently
        // against shared @MainActor state (the frequent background poll in
        // restartPendingPollingIfNeeded races the .finished handler's own
        // commit). The matching/dedup logic above is already extensive
        // (id, clientMessageID, jobID+sender, content fingerprint) and is
        // *supposed* to prevent two representations of the same reply from
        // both surviving into the result — but this function has been
        // patched for that exact failure mode roughly a dozen times across
        // this app's history (B18/B19/B21/B23/B26/B28/B30/B39/B40/B41,
        // Build 102/107/108/117/118) and duplicate replies resurfaced again
        // after the 2026-08-07 SSE wire-format fix made the local side of
        // the merge carry real content for the first time. Rather than add
        // a 13th targeted patch to logic that has repeatedly proven fragile
        // even when each individual fix was correct in isolation, enforce
        // the actual user-visible invariant directly: no two assistant
        // messages sharing a jobID survive in the returned conversation.
        // Keeps the richer (non-empty, longer) copy; logs when it fires so
        // a recurrence is visible instead of silently masked.
        var bestIndexForJob: [UUID: Int] = [:]
        var duplicateIndices: [Int] = []
        for (index, message) in refreshedConversation.messages.enumerated()
        where message.sender == .herald {
            guard let jobID = message.jobID else { continue }
            guard let existingIndex = bestIndexForJob[jobID] else {
                bestIndexForJob[jobID] = index
                continue
            }
            let existing = refreshedConversation.messages[existingIndex]
            let existingLen = existing.content.trimmingCharacters(in: .whitespacesAndNewlines).count
            let candidateLen = message.content.trimmingCharacters(in: .whitespacesAndNewlines).count
            // B84: a still-streaming row is the CURRENT projection of the turn —
            // keep it even when the server's persisted copy has more text, so a
            // mid-turn refresh can't replace the live bubble (with its reasoning
            // tail and tool rail) with a stale partial row.
            if message.isStreaming != existing.isStreaming {
                if message.isStreaming {
                    duplicateIndices.append(existingIndex)
                    bestIndexForJob[jobID] = index
                } else {
                    duplicateIndices.append(index)
                }
            } else if candidateLen > existingLen {
                duplicateIndices.append(existingIndex)
                bestIndexForJob[jobID] = index
            } else {
                duplicateIndices.append(index)
            }
        }
        if !duplicateIndices.isEmpty {
            Self.logger.error(
                "mergeConversationMetadata: collapsed \(duplicateIndices.count) duplicate assistant message(s) sharing a jobID — see kallisti-duplicate-reply-merge-race memory"
            )
            for index in duplicateIndices.sorted(by: >) {
                refreshedConversation.messages.remove(at: index)
            }
        }

        // The same invariant for the operator's own messages. The assistant pass
        // above only looks at rows with a jobID, and a prompt has none, so an
        // optimistic prompt plus a streamed copy plus a fetched copy all survived
        // and the message rendered three times. A clientMessageID is minted once
        // per send, so two rows sharing one are the same message; the later copy is
        // dropped and the first keeps its place in the transcript.
        var seenClientIDs: [UUID: Int] = [:]
        var duplicateUserIndices: [Int] = []
        for (index, message) in refreshedConversation.messages.enumerated()
        where message.sender == .user {
            guard let clientID = message.clientMessageID else { continue }
            if seenClientIDs[clientID] == nil {
                seenClientIDs[clientID] = index
            } else {
                duplicateUserIndices.append(index)
            }
        }
        if !duplicateUserIndices.isEmpty {
            Self.logger.error(
                "mergeConversationMetadata: collapsed \(duplicateUserIndices.count) duplicate user message(s) sharing a clientMessageID"
            )
            for index in duplicateUserIndices.sorted(by: >) {
                refreshedConversation.messages.remove(at: index)
            }
        }

        return refreshedConversation
    }

    /// Sender + normalized content, used to recognize the same message across
    /// the local/server id boundary.
    private static func messageFingerprint(_ message: Message) -> String {
        "\(message.sender)|\(normalizedMessageContent(message.content))"
    }

    private static func normalizedMessageContent(_ content: String) -> String {
        // Build 112: attachment directives are transport noise, not content.
        // The server stores user attachments as `@image:`/`@file:` lines
        // appended to content; the local optimistic row holds them as real
        // attachments. Strip the directives before fingerprinting so the
        // server twin collapses onto the local row instead of duplicating.
        let withoutDirectives = content
            .replacingOccurrences(
                of: #"@(?:image|file):\s*(?:`[^`\n]+`|"[^"\n]+"|'[^'\n]+'|\S+)"#,
                with: "",
                options: [.regularExpression, .caseInsensitive]
            )
        return withoutDirectives.trimmingCharacters(in: .whitespacesAndNewlines)
            .replacingOccurrences(of: #"\s+"#, with: " ", options: .regularExpression)
    }

    private func mergeAttachments(_ localAttachments: [MessageAttachment], onto remoteAttachments: [MessageAttachment]) -> [MessageAttachment] {
        guard !remoteAttachments.isEmpty else { return localAttachments }

        return remoteAttachments.enumerated().map { index, remote in
            let match = localAttachments.first(where: {
                $0.fileName == remote.fileName && $0.mimeType == remote.mimeType
            }) ?? localAttachments[safe: index]
            guard let match else { return remote }
            return MessageAttachment(
                id: remote.id,
                kind: remote.kind,
                fileName: remote.fileName,
                mimeType: remote.mimeType,
                thumbnailBase64: remote.thumbnailBase64 ?? match.thumbnailBase64,
                localStoragePath: match.localStoragePath,
                // Build 116: preserve the remote's native-media URL. The remote
                // history row carries mediaURL (connector /v1/native/media);
                // dropping it left the merged attachment with only a local
                // staged path that is often gone after a relaunch or cleanup,
                // so image loads failed and Retry had nothing to fetch.
                mediaURL: remote.mediaURL ?? match.mediaURL,
                messageID: remote.messageID ?? match.messageID,
                remoteIndex: remote.remoteIndex ?? match.remoteIndex
            )
        }
    }

    /// Clear response banners left by builds that keyed them per message.
    ///
    /// Those identifiers were one per turn, so nothing can replace them. This removes only
    /// the `herald-response-<uuid>` shape, leaving the per-conversation banner this build
    /// posts and every other category alone.
    private static func removeLegacyResponseBanners() {
        let center = UNUserNotificationCenter.current()
        Task {
            let delivered = await center.deliveredNotifications()
            let legacy = delivered.compactMap { notification -> String? in
                let identifier = notification.request.identifier
                guard identifier.hasPrefix("herald-response-") else { return nil }
                // The current shape is herald-response-<conversation uuid>, which is 36
                // characters of UUID. Anything longer carries a message id as well.
                let suffix = identifier.dropFirst("herald-response-".count)
                return suffix.count > 36 ? identifier : nil
            }
            if !legacy.isEmpty {
                center.removeDeliveredNotifications(withIdentifiers: legacy)
            }
        }
    }

    /// Remove delivered notifications for the currently active conversation.
    /// Prevents Notification Center clutter when the user is already viewing
    /// a conversation — stale notifications for it are cleared.
    private func clearNotificationsForCurrentConversation() {
        guard let convId = conversation?.id else { return }
        let center = UNUserNotificationCenter.current()
        Task {
            let delivered = await center.deliveredNotifications()
            let staleIDs = delivered.compactMap { notification -> String? in
                let info = notification.request.content.userInfo
                guard let notificationConvId = info["conversationId"] as? String else {
                    return nil
                }
                return notificationConvId == convId.uuidString.lowercased()
                    ? notification.request.identifier
                    : nil
            }
            if !staleIDs.isEmpty {
                center.removeDeliveredNotifications(withIdentifiers: staleIDs)
            }
        }
    }

    private func normalizedRetryContent(for message: Message) -> String {
        if !message.attachments.isEmpty,
           message.content.range(of: #"^\[\d+ attachment"#, options: .regularExpression) != nil {
            return ""
        }
        return message.content.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private func attachmentSignature(for attachments: [MessageAttachment]) -> String {
        attachments
            .map { "\($0.kind)|\($0.fileName)|\($0.mimeType)" }
            .sorted()
            .joined(separator: "||")
    }

    // MARK: - Profile Switch Detection

    /// Detect a profile switch from the agent's response text.
    /// Updates the active profile name on ProfileStore immediately so the
    /// toolbar chip reflects the change in the same render frame.
    private func detectProfileSwitch(in text: String) async {
        let patterns: [Regex<(Substring, Substring)>] = [
            /[Ss]witched\s+(?:to\s+)?profile\s+["'`]?(\w+)["'`]?/,
            /[Cc]hanged\s+(?:to\s+)?profile\s+["'`]?(\w+)["'`]?/,
            /[Aa]ctivated\s+(?:profile\s+)?["'`]?(\w+)["'`]?\s+profile/,
            /[Pp]rofile\s+switched\s+(?:to\s+)?["'`]?(\w+)["'`]?/,
            /[Pp]rofile\s+["'`]?(\w+)["'`]?\s+activated/,
        ]
        for pattern in patterns {
            if let match = text.firstMatch(of: pattern) {
                let profileName = String(match.1)
                profileStore?.markActive(profileName)
                // Refresh the catalog so activeProfile computed property
                // resolves immediately instead of waiting for the next
                // automatic load (up to 60s away).
                await profileStore?.loadProfiles(force: true)
                return
            }
        }
    }

    /// Fallback-only lookup for cases where the connector has not yet provided
    /// an explicit context window. This should never overwrite a known value.
    // REMOVED: inferredContextWindow — all context info now comes from the
    // relay model catalog. Never fabricate context limits client-side.
}

private extension Array {
    subscript(safe index: Int) -> Element? {
        guard indices.contains(index) else { return nil }
        return self[index]
    }
}
