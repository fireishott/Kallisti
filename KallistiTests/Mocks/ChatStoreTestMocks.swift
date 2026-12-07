import Foundation
@testable import Kallisti

// MARK: - Minimal mocks for ChatStore testing

@MainActor
final class MockHeraldClient: HeraldClientProtocol {
    var connectionStatus: ConnectionStatus = .disconnected
    var currentConversation: Conversation?

    /// Pages the store will be handed, oldest answer first, and how often it asked.
    var pages: [([Message], Bool)] = []
    private(set) var pagesAsked = 0

    func loadOlder(conversationID: UUID, before: String) async -> (messages: [Message], hasMore: Bool) {
        pagesAsked += 1
        guard !pages.isEmpty else { return ([], false) }
        return pages.removeFirst()
    }

    func connect() async {}
    func disconnect() async {}
    func send(message: String, attachments: [PendingAttachment], clientMessageID: UUID, continuationContext: String? = nil) async -> Message {
        Message(sender: .user, content: message)
    }
    func sendStreaming(message: String, attachments: [PendingAttachment], clientMessageID: UUID, continuationContext: String? = nil) -> AsyncStream<StreamingUpdate> {
        AsyncStream { $0.finish() }
    }
    func ensureConversation(id: UUID) async -> Bool {
        true
    }
    func loadConversation() async -> Conversation {
        // Hand back what the test set, so a store that reloads does not wipe the
        // transcript a paging test just built.
        currentConversation ?? Conversation(id: UUID(), title: "")
    }
    func clearConversation() async throws -> Conversation { Conversation(id: UUID(), title: "") }

    /// Explicit compaction is inert here: this double only models the calls it needs.
    func compressConversation(id: UUID) async throws -> ErisCompressResult {
        ErisCompressResult(ok: false, reason: "unsupported", message: nil, covered: nil, summaryChars: nil)
    }
    func injectVoiceTranscript(voiceSessionId: UUID) async throws -> Conversation { Conversation(id: UUID(), title: "") }
    func listSessions(limit: Int, offset: Int, allDevices: Bool) async throws -> SessionListResponse {
        SessionListResponse(sessions: [], total: 0)
    }
    func searchSessions(query: String, allDevices: Bool) async throws -> [SessionSummary] { [] }
    func createSession(title: String) async throws -> SessionSummary {
        SessionSummary(title: title)
    }
    func deleteSession(id: UUID) async throws {}
    func archiveSession(id: UUID) async throws {}
    func togglePinSession(id: UUID) async throws -> SessionSummary {
        SessionSummary(title: "")
    }
    func renameSession(id: UUID, title: String) async throws -> SessionSummary {
        SessionSummary(title: title)
    }
    func generateSessionTitle(sessionId: UUID, userMessage: String, assistantMessage: String) async throws -> String { "" }
    func loadConversation(id: UUID) async throws -> Conversation { Conversation(id: UUID(), title: "") }
    func getJobStatus(_ jobId: UUID) async -> LiveHeraldClient.JobStatusResponse? { nil }
    func sendMessage(_ text: String, conversationID: UUID, clientMessageID: UUID) async throws -> Message {
        Message(sender: .user, content: text)
    }
    func cancelJob(jobID: UUID) async throws {}
}

@MainActor
final class MockPersistence: AppPersistenceStoreProtocol {
    var currentSessionId: UUID?
    func loadUserSettings() -> UserSettings? { nil }
    func saveUserSettings(_ settings: UserSettings) {}
    func loadSessionState() -> AppSessionState? { nil }
    func saveSessionState(_ state: AppSessionState) {}
    func clearSessionState() {}
    func loadInboxState() -> InboxLocalState { InboxLocalState() }
    func saveInboxState(_ state: InboxLocalState) {}
    func clearInboxState() {}
    func loadPairedRelayConfiguration() -> PairedRelayConfiguration? { nil }
    func savePairedRelayConfiguration(_ configuration: PairedRelayConfiguration) {}
    func clearPairedRelayConfiguration() {}
    func loadSensorOutboxState() -> SensorOutboxState { SensorOutboxState() }
    func saveSensorOutboxState(_ state: SensorOutboxState) {}
    func clearSensorOutboxState() {}
    func loadConversationCache() -> Conversation? { nil }
    func saveConversationCache(_ conversation: Conversation) {}
    func clearConversationCache() {}

    /// Explicit compaction is inert here: this double only models the calls it needs.
    func compressConversation(id: UUID) async throws -> ErisCompressResult {
        ErisCompressResult(ok: false, reason: "unsupported", message: nil, covered: nil, summaryChars: nil)
    }
    func loadHealthQueryAnchorData(for identifier: String) -> Data? { nil }
    func saveHealthQueryAnchorData(_ data: Data?, for identifier: String) {}
    func clearHealthQueryAnchorData() {}
    func loadSessionCache(key: String) -> [SessionSummary]? { nil }
    func saveSessionCache(_ sessions: [SessionSummary], key: String) {}
    func loadLogEntries() -> [LogEntry]? { nil }
    func saveLogEntries(_ entries: [LogEntry]) {}
}
