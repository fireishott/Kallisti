import Foundation

struct Conversation: Codable, Identifiable, Hashable, Sendable {
    let id: UUID
    var title: String
    var messages: [Message]
    var lastActivity: Date
    var latestUsage: TokenUsage?
    var contextPercent: Double?

    /// Where compaction stands, when the daemon reported it.
    ///
    /// Held on the conversation rather than derived in the view: it describes this
    /// conversation's window, and the view has no way to know the daemon's trigger,
    /// its breaker state, or how many rows the planner would drop.
    var compaction: CompactionStatus?
    /// Build 128.45: the native gateway session_id this conversation's
    /// messages actually live under. Persisted with the cache so a merge can
    /// detect when a local conversation has been re-pointed at a DIFFERENT
    /// server session (resume/switch after a gateway restart). Without this,
    /// the old session's cached rows get spliced into the new session's
    /// thread - the out-of-order cross-session mix. Optional so caches
    /// written before this build decode cleanly.
    var sessionKey: String?
    /// The model THIS conversation is on, provider-qualified, as the daemon
    /// records it.
    ///
    /// The picker used to read one process-global value, so opening a chat that
    /// had run on the default model showed whichever model was picked last in a
    /// different chat - while a turn in it kept using its own recorded model,
    /// which is why the chip and the footer disagreed. The daemon already stores
    /// this per conversation and returns it on the transcript, so the chat carries
    /// it too. Optional: a cache written before this build, or a conversation that
    /// has never run a turn, has no answer and must not invent one.
    var model: String?

    init(
        id: UUID = UUID(),
        title: String,
        messages: [Message] = [],
        lastActivity: Date = .now,
        latestUsage: TokenUsage? = nil,
        contextPercent: Double? = nil,
        sessionKey: String? = nil,
        model: String? = nil,
        compaction: CompactionStatus? = nil
    ) {
        self.id = id
        self.title = title
        self.messages = messages
        self.lastActivity = lastActivity
        self.latestUsage = latestUsage
        self.contextPercent = contextPercent
        self.sessionKey = sessionKey
        self.model = model
        self.compaction = compaction
    }

    var lastMessage: Message? {
        messages.last
    }

    var previewText: String {
        lastMessage?.content ?? "No messages yet"
    }
}
