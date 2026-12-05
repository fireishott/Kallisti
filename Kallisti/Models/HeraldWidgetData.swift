import Foundation

/// Snapshot of app state shared between the main app and the widget extension
/// through App Group UserDefaults.
///
/// Build 273: there used to be two hand-maintained copies of this struct, one per
/// target. They had already drifted, and because JSON decoding drops unknown keys
/// the drift was silent - the widget rendered stale defaults instead of failing.
/// There is now one definition, at this path, compiled into both targets.
///
/// Every field is optional or defaulted on purpose: the app and the widget
/// extension ship as separate binaries, and an older reader must decode a newer
/// snapshot rather than fail. A widget that cannot decode shows nothing at all.
struct KallistiWidgetData: Codable, Sendable {
    // MARK: Identity

    var hostName: String?
    var hostOnline: Bool = false

    // MARK: Conversation

    var lastMessagePreview: String?
    var lastMessageSender: String?   // "assistant", "user", "system"
    var lastMessageAt: Date?

    /// True while the app is streaming an answer.
    var turnInFlight: Bool = false

    /// A turn the daemon needs a decision on. This is the most important thing a
    /// widget can surface, because the turn is blocked without it.
    var awaitingApprovalCount: Int = 0

    /// A turn that asked a clarifying question and is waiting for the answer.
    var pendingClarifyCount: Int = 0

    /// Messages that arrived while the app was away and have not been seen.
    var unreadCount: Int = 0

    /// Inbox items that need action.
    var inboxActionableCount: Int = 0

    var voiceSessionActive: Bool = false

    /// The user's local draft, so the widget can offer "continue".
    var draftPreview: String?

    // MARK: Schedule

    /// The next scheduled automation, if any.
    var nextScheduledTitle: String?
    var nextScheduledAt: Date?

    // MARK: Health (only when HealthKit is authorised)

    var steps: Int?
    var activeCalories: Int?
    var sleepHours: Double?
    var heartRate: Int?

    // MARK: Housekeeping

    var updatedAt: Date = .now
    /// Relay base URL for the Intents Extension to communicate with the relay.
    var relayBaseURL: String?

    static let empty = KallistiWidgetData()

    // MARK: - Derived state

    /// What the widget should lead with.
    ///
    /// Ordered by how blocked the person is: a decision the daemon cannot proceed
    /// without beats a question, which beats unread messages, which beats a
    /// scheduled job, which beats idle status. That ordering is the whole point of
    /// the widget - the top line should be the thing that actually wants
    /// something.
    enum Attention: Equatable {
        case approval(count: Int)
        case clarify(count: Int)
        case unread(count: Int)
        case streaming
        case scheduled(title: String, at: Date)
        case draft(String)
        case idle(online: Bool)
        case unpaired
    }

    var attention: Attention {
        if awaitingApprovalCount > 0 { return .approval(count: awaitingApprovalCount) }
        if pendingClarifyCount > 0 { return .clarify(count: pendingClarifyCount) }
        if unreadCount > 0 { return .unread(count: unreadCount) }
        if turnInFlight { return .streaming }
        if let title = nextScheduledTitle, let at = nextScheduledAt, at > .now {
            return .scheduled(title: title, at: at)
        }
        if let draft = draftPreview, !draft.isEmpty { return .draft(draft) }
        if relayBaseURL?.isEmpty ?? true, hostName == nil { return .unpaired }
        return .idle(online: hostOnline)
    }

    /// True when something is genuinely waiting on the person.
    var needsAttention: Bool {
        switch attention {
        case .approval, .clarify, .unread: return true
        case .streaming, .scheduled, .draft, .idle, .unpaired: return false
        }
    }
}

/// The pre-rebrand name, kept so existing call sites keep reading naturally.
typealias HeraldWidgetData = KallistiWidgetData
