import Foundation

/// Snapshot of app state shared between the main app and the widget extension
/// through App Group UserDefaults.
///
/// The main app writes it whenever something a person would care about changes;
/// the widget reads it to answer "is anything waiting for me?" without being
/// opened.
///
/// Every field is optional or defaulted on purpose. A widget extension and the
/// app ship independently, and an older widget reading a newer snapshot (or the
/// reverse) must decode rather than fail - a widget that cannot decode shows
/// nothing at all.
struct KallistiWidgetData: Codable, Sendable {
    // MARK: Identity

    var hostName: String?
    var hostOnline: Bool = false

    // MARK: Conversation

    var lastMessagePreview: String?
    var lastMessageSender: String?   // "assistant", "user", "system"
    var lastMessageAt: Date?

    /// True while the app is streaming an answer. The widget shows a live
    /// indicator rather than a stale preview.
    var turnInFlight: Bool = false

    /// A turn the daemon needs a decision on. This is the single most important
    /// thing a widget can surface, because the turn is blocked without it.
    var awaitingApprovalCount: Int = 0

    /// A turn that asked a clarifying question and is waiting for the answer.
    var pendingClarifyCount: Int = 0

    /// Messages that arrived while the app was away and the person has not seen.
    var unreadCount: Int = 0

    /// Items in the inbox that need action.
    var inboxActionableCount: Int = 0

    var voiceSessionActive: Bool = false

    /// Message in the user's local draft, so the widget can offer "continue"
    /// instead of a cold start.
    var draftPreview: String?

    // MARK: Schedule

    /// The next scheduled automation, if any. A cron job that fires in ten
    /// minutes is worth knowing about before it fires.
    var nextScheduledTitle: String?
    var nextScheduledAt: Date?

    // MARK: Health (optional, only when HealthKit is authorised)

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
    /// Ordered by how blocked the person is: a decision the daemon cannot
    /// proceed without beats a question, which beats unread messages, which
    /// beats a scheduled job, which beats idle status. This ordering is the
    /// whole point of the widget - the top line should be the thing that
    /// actually wants something.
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

    /// True when something is genuinely waiting on the person, which the widget
    /// uses to switch its accent colour and to decide whether to schedule an
    /// earlier refresh.
    var needsAttention: Bool {
        switch attention {
        case .approval, .clarify, .unread: return true
        case .streaming, .scheduled, .draft, .idle, .unpaired: return false
        }
    }
}
