import Foundation

/// Response from a paginated session list request.
struct SessionListResponse: Codable, Sendable {
    let sessions: [SessionSummary]
    let total: Int
}

@MainActor
protocol HeraldClientProtocol {
    /// The page of transcript before `before`, for a transcript at the top.
    ///
    /// A requirement, not just an extension: ChatStore holds this as
    /// `any HeraldClientProtocol`, so an extension-only method would be dispatched
    /// statically to the default that answers nothing. That is exactly what
    /// happened - paging compiled, shipped, and was never called.
    func loadOlder(conversationID: UUID, before: String) async -> (messages: [Message], hasMore: Bool)
    /// The daemon's schedules. A transport without the concept throws.
    func cronJobs() async throws -> [ErisCronJob]
    /// Create one schedule and return the row the daemon read back.
    func createCronJob(name: String, schedule: String, prompt: String) async throws -> ErisCronJob
    /// Turn one schedule on or off.
    func setCronJobEnabled(id: String, enabled: Bool) async throws -> ErisCronJob
    /// Delete one schedule and its run history.
    func deleteCronJob(id: String) async throws
    /// The daemon's skill catalogue. A transport without the concept throws.
    func skillCatalog() async throws -> [ErisSkill]
    /// Audit the skill library and open a report session. A transport without
    /// the concept refuses rather than silently doing nothing.
    func skillAudit() async throws -> ErisSkillAudit
    /// Whether this transport has only a streaming form.
    ///
    /// The Eris daemon answers a turn as a stream of frames, so a request/response
    /// send loses the Thinking row, the live text, and - on this app - the finished
    /// row until a refresh. A transport that can only stream says so, and the store
    /// streams for it regardless of the setting.
    var streamsOnly: Bool { get }
    /// Upload a picked file before the send, so its chip can show progress.
    ///
    /// `progress` is called with (sent, total) bytes while the body is being written. A
    /// client that cannot report it ignores the closure and the chip shows a spinner -
    /// which is the honest fallback, because inventing a percentage is worse than none.
    func preuploadAttachment(
        _ attachment: PendingAttachment,
        conversationID: UUID?,
        progress: (@MainActor @Sendable (Int64, Int64) -> Void)?
    ) async -> UploadOutcome

    var connectionStatus: ConnectionStatus { get set }
    var currentConversation: Conversation? { get }
    func connect() async
    func disconnect() async
    func send(message: String, attachments: [PendingAttachment], clientMessageID: UUID, continuationContext: String?) async -> Message
    func sendStreaming(message: String, attachments: [PendingAttachment], clientMessageID: UUID, continuationContext: String?) -> AsyncStream<StreamingUpdate>
    /// Send to the conversation the queued message belongs to, not whichever
    /// conversation happens to be on screen when the outbox drains it.
    func send(to conversationID: UUID, message: String, attachments: [PendingAttachment], clientMessageID: UUID, continuationContext: String?) async -> Message
    func sendStreaming(to conversationID: UUID, message: String, attachments: [PendingAttachment], clientMessageID: UUID, continuationContext: String?) -> AsyncStream<StreamingUpdate>
    /// Reattach to a turn this device already sent, by the daemon's own job id.
    ///
    /// A stream that was live when the app went to the background is not live
    /// on return: iOS reaps the socket without surfacing an error, so the send
    /// path's stream neither ends nor yields again. The daemon still holds the
    /// turn, so a transport that can resume answers its remaining frames here
    /// and the chat applies them through the same consumer it uses for a live
    /// send.
    ///
    /// A requirement, not an extension-only method: ChatStore holds this as
    /// `any HeraldClientProtocol`, so an extension-only default would be
    /// dispatched statically and the transport would silently never be asked -
    /// the exact defect `loadOlder` above documents.
    func resumeStreaming(jobID: String) -> AsyncStream<StreamingUpdate>
    /// Send a message to a SPECIFIC conversation/session (used by note-as-session
    /// sync). Default implementation reports the capability is unavailable;
    /// the native gateway client overrides it with a real targeted send.
    func sendNoteMessage(text: String, attachments: [PendingAttachment], clientMessageID: UUID, conversationID: UUID, title: String) async -> Message
    /// Streaming variant of sendNoteMessage for note-as-session sync. Yields
    /// live reasoning deltas plus text, tool, and terminal events so the notes
    /// UI can render the agent's ACTUAL reasoning bubble (same component chat
    /// uses) while a note syncs. Default implementation reports the capability
    /// is unavailable; the native gateway client overrides it.
    ///
    /// `enrichmentModelName` and `enrichmentProvider` are the per-note model
    /// from Settings; nil means follow the chat model.
    func sendNoteMessageStreaming(text: String, attachments: [PendingAttachment], clientMessageID: UUID, conversationID: UUID, title: String, enrichmentModelName: String?, enrichmentProvider: String?) -> AsyncStream<StreamingUpdate>
    func loadConversation() async -> Conversation
    func clearConversation() async throws -> Conversation

    /// Summarise a conversation now, on the operator's request.
    ///
    /// The automatic trigger is a share of the model's window, so on a large-window model
    /// a conversation someone types may never reach it. A refusal comes back as a result
    /// with a reason rather than an error, because "nothing to summarise" is an answer.
    func compressConversation(id: UUID) async throws -> ErisCompressResult
    func injectVoiceTranscript(voiceSessionId: UUID) async throws -> Conversation

    // MARK: - Session Management

    /// List sessions with pagination.
    /// - Parameter allDevices: When true, includes sessions from every device on the account
    ///   instead of just this device's (+ user-scoped) sessions.
    func listSessions(limit: Int, offset: Int, allDevices: Bool) async throws -> SessionListResponse

    /// Search sessions by query string.
    func searchSessions(query: String, allDevices: Bool) async throws -> [SessionSummary]

    /// Create a new session.
    func createSession(title: String) async throws -> SessionSummary

    /// Build 128: create a new session bound to a caller-minted conversation
    /// UUID. Used by SessionListStore.createNewSession so the local empty
    /// chat it installed via chatStore.installLocalConversation already
    /// matches the server-side session id — on the very next streaming
    /// send, idMap.nativeId(for: conversation.id) returns the freshly bound
    /// native id instead of minting a NEW one and orphaning the previous
    /// chat (the b127/b128 bug class).
    ///
    /// The native gateway uses this to register the caller's UUID (NOT a
    /// fresh random UUID) in its idMap. Default: delegates to the single-arg
    /// overload — mock and legacy relay clients ignore the conversationID.
    func createSession(title: String, conversationID: UUID?) async throws -> SessionSummary

    /// The subagents a chat dispatched, newest first. Legacy transports have
    /// none, so the default answers an empty list rather than failing the UI.
    func subagents(for localID: UUID?) async -> [ErisSubagent]

    /// Delete a session by ID.
    func deleteSession(id: UUID) async throws

    /// Archive a session by ID.
    func archiveSession(id: UUID) async throws

    /// Toggle pin state for a session.
    func togglePinSession(id: UUID) async throws -> SessionSummary

    /// Rename a session.
    func renameSession(id: UUID, title: String) async throws -> SessionSummary

    /// Generate a concise title via LLM for a session.
    func generateSessionTitle(sessionId: UUID, userMessage: String, assistantMessage: String) async throws -> String

    /// Load a specific conversation by session ID.
    func loadConversation(id: UUID) async throws -> Conversation

    /// Build 31: ensure a server conversation exists for the given local UUID.
    /// Called before the first message so the connector can create a Kallisti
    /// session and bind the mapping before the job runs.
    /// - Returns: `true` if the server session was created or already existed.
    func ensureConversation(id: UUID) async -> Bool

    /// Adopt a locally-minted conversation id as the active native
    /// conversation without going through the network. Used by ChatStore
    /// when it installs an empty local conversation immediately and binds
    /// the server session in the background, so the next streaming turn
    /// resolves the right session UUID without waiting for the round trip.
    /// Clients with a backing store (the native gateway) should also
    /// persist the mapping here if they maintain one, so a follow-up send
    /// in the same tick finds the local id already registered.
    func adoptConversation(id: UUID, title: String)

    /// Get the authoritative status of a job.
    func getJobStatus(_ jobId: UUID) async -> LiveHeraldClient.JobStatusResponse?
    /// One job's state, asked with the daemon's own id.
    ///
    /// `getJobStatus` takes the UUID the UI keys its rows by, which is a hash of the
    /// daemon's id and therefore useless to the daemon. A transport that can ask must
    /// implement this or an accepted send can never be settled, and an unsettled send
    /// is resent on every reload.
    func jobState(daemonJobID: String) async -> LiveHeraldClient.JobStatusResponse?

    /// Reattach to a gateway session that is still running a job after the
    /// app was suspended (desktop parity: Electron calls session.resume on
    /// reconnect). Returns true when the session is live and still running,
    /// so the caller can keep the stream alive instead of declaring a stall.
    func resumeActiveSessionIfNeeded() async -> Bool

    /// Whether the turn this conversation is showing is still running on the daemon.
    ///
    /// Three answers, not two, because "could not tell" is not "gone".
    ///
    /// The stall watchdog asks this before declaring that a turn has died, and it
    /// used to get a plain boolean. A failed read came back as `false`, which the
    /// watchdog read as a finished job - so a turn the daemon was still working
    /// was declared dead, and the operator was told the model had timed out while
    /// the daemon was twenty minutes into the same turn. A read that fails says
    /// nothing about the turn, and the watchdog's own deadline is what governs then.
    func turnLiveness() async -> TurnLiveness
    /// Whether the server-side turn is parked waiting on the USER
    /// (a clarify question or approval prompt) rather than the model working.
    /// Server-turn watch uses this to tear down the synthetic Thinking bubble:
    /// when control has passed to the user, a spinner is a lie.
    func isServerTurnAwaitingUserInput() async -> Bool

    /// Build 128.76: fetch the full pending clarify payload (question +
    /// choices + request_id) for the current session, if the gateway parked
    /// the turn on one. Used on reconnect/refresh so the ClarifyCard can be
    /// re-shown after a missed live `clarify.request` event. Returns nil
    /// when no clarify is pending or the transport cannot probe.
    func fetchPendingClarify() async -> PendingClarify?

    /// Build 128.76: answer a clarify question the agent parked on. Sends
    /// `clarify.respond` with the request_id from the clarify.request event
    /// and the user's chosen answer so the gateway unblocks the turn.
    func respondToClarify(requestID: String, answer: String) async throws

    /// Build 84 Option C-A (probe-through-phantom): force a real liveness
    /// probe on the transport even when `connectionStatus == .connected`.
    /// A zombie socket (iOS suspended the WS in background, receive() never
    /// surfaced the error) reports connected but delivers nothing, which
    /// fools the stall watchdog into declaring a stall while the turn is
    /// still running server-side. The native client probes with the short
    /// session.list timeout and forces a fresh connect when the probe
    /// fails; on a live socket it returns immediately. The watchdog calls
    /// this before declaring a no-progress stall.
    func reconnectIfNeeded() async

    /// Returns the gateway session keys (e.g. 20260816_144338_2bbd59) that
    /// currently have an active turn in flight (status working). Used by the
    /// sidebar to render the blue "has action" dot. Clients without a native
    /// gateway connection return an empty set (default no-op).
    func activeSessionKeys() async -> Set<String>

    /// Send a message to a specific conversation with a specific client message ID.
    /// Used by notification actions where the target conversation may not be the current one.
    func sendMessage(_ text: String, conversationID: UUID, clientMessageID: UUID) async throws -> Message

    /// Cancel a running or queued job.
    func cancelJob(jobID: UUID) async throws

    /// Build 128.50: interrupt the CURRENT session's running turn server-side
    /// via session.interrupt. Unlike cancelJob (which needs the local jobID
    /// from activeStreams), this works when dropping into a session that is
    /// mid-turn on the server from another device - the app has no jobID for
    /// that turn, only the session. Returns true when the gateway accepted
    /// the interrupt.
    func interruptSession() async -> Bool

    /// Build 128.50: whether this client implementation can interrupt a
    /// server-side turn at all (relay path has no session.interrupt).
    var supportsServerTurnInterrupt: Bool { get }
}

/// What a liveness probe could say about a turn.
public enum TurnLiveness: Sendable {
    /// The daemon is still working on it.
    case live
    /// The daemon has finished with it.
    case gone
    /// The probe could not read the turn. Nothing is claimed either way.
    case unknown
}

// MARK: - Default implementations
extension HeraldClientProtocol {
    /// A client that cannot tell must not invent death.
    ///
    /// The stall watchdog treats `.gone` as a finished turn and `.unknown` as "leave it
    /// to my own deadline". A default of `.unknown` is the safe one: it can only ever
    /// delay a stall, never cause a false one.
    func turnLiveness() async -> TurnLiveness { .unknown }

    /// Legacy transports never dispatch subagents.
    func subagents(for localID: UUID?) async -> [ErisSubagent] { [] }

    /// Default: no-op for clients that do not support session resume (mocks,
    /// legacy relay path). The native gateway client overrides this.
    func resumeActiveSessionIfNeeded() async -> Bool {
        false
    }

    /// The daemon job id of any turn the daemon still holds for one chat.
    ///
    /// The app's own record of a send can be settled while the daemon is still
    /// working on the turn - the stream dropped, the app was reloaded - and then
    /// the app has no way back to it. The daemon knows. A client that cannot ask
    /// says nothing, which leaves the caller with what it already had.
    func runningJobID(forConversation localID: UUID) async -> String? { nil }

    /// Default: no-op for clients without a probeable transport (mocks,
    /// legacy relay path). The native gateway client overrides this with
    /// its 8s session.list probe + forced fresh connect.
    func reconnectIfNeeded() async {}

    /// Default: no active sessions for clients without a native gateway
    /// connection (mocks, legacy relay path). The native gateway client
    /// overrides this with a session.active_list probe.
    func activeSessionKeys() async -> Set<String> { [] }

    /// Default: no-op for clients without a clarify respond path (mocks,
    /// legacy relay path). The native gateway client overrides this to
    /// send clarify.respond over the WS.
    func respondToClarify(requestID: String, answer: String) async throws {}

    /// Default: no pending clarify for clients without a probeable transport
    /// (mocks, legacy relay path). The native gateway client overrides this
    /// to decode pending_clarify from the session.resume payload.
    func fetchPendingClarify() async -> PendingClarify? { nil }

    /// Default: no-op for clients without a backing idMap (mocks, legacy
    /// relay path). The native gateway client overrides this to re-point
    /// `currentConversation` and register the local UUID so the next send
    /// resolves the right session without a redundant transcript download.
    func adoptConversation(id: UUID, title: String) {}

    /// Default: delegates to the single-arg overload so conformances that
    /// pre-date the b128 conversation-binding change keep working. The
    /// native gateway client overrides this to bind the caller's UUID.
    func createSession(title: String, conversationID: UUID?) async throws -> SessionSummary {
        try await createSession(title: title)
    }

    /// Default: no-op for clients without session.interrupt (mocks, legacy
    /// relay path). The native gateway client overrides this with the
    /// real gateway call.
    func interruptSession() async -> Bool { false }

    /// Default: assume the server turn is NOT parked waiting on the user.
    /// Only transports that can decode pending_clarify/pending_approval
    /// (native gateway) override this.
    func isServerTurnAwaitingUserInput() async -> Bool { false }

    /// Default: only the native gateway client can interrupt a server-side
    /// turn; relay/mock clients return false so the UI falls back to local
    /// teardown only.
    var supportsServerTurnInterrupt: Bool { false }

    /// Default: a transport with no resume route answers an empty stream, not a
    /// failure. The row on screen keeps what it already has and the existing
    /// watchdog / polling fallback settles the turn; a transport that cannot
    /// resume must not write an error onto it.
    func resumeStreaming(jobID: String) -> AsyncStream<StreamingUpdate> {
        AsyncStream { $0.finish() }
    }
}


// MARK: - Default sendNoteMessage (unavailable for non-native clients)

extension HeraldClientProtocol {
    func sendNoteMessage(text: String, attachments: [PendingAttachment], clientMessageID: UUID, conversationID: UUID, title: String) async -> Message {
        Message(
            id: clientMessageID,
            clientMessageID: clientMessageID,
            sender: .herald,
            content: "Note sync requires the native gateway client.",
            status: .failed
        )
    }

    func sendNoteMessageStreaming(text: String, attachments: [PendingAttachment], clientMessageID: UUID, conversationID: UUID, title: String, enrichmentModelName: String? = nil, enrichmentProvider: String? = nil) -> AsyncStream<StreamingUpdate> {
        AsyncStream { continuation in
            continuation.yield(.failed("Note sync requires the native gateway client."))
            continuation.finish()
        }
    }
}



extension HeraldClientProtocol {
    /// The page before a message, for a transcript at the top.
    ///
    /// A default that answers nothing: the daemon transport implements real
    /// paging, and a client without the concept (the legacy gateway) must still
    /// compile rather than be forced to pretend.
    func loadOlder(conversationID: UUID, before: String) async -> (messages: [Message], hasMore: Bool) {
        ([], false)
    }
}

extension HeraldClientProtocol {
    /// A client without upload support answers nil, and the send path falls back
    /// to uploading at send time.
    func preuploadAttachment(_ attachment: PendingAttachment, conversationID: UUID?) async -> UploadOutcome {
        await preuploadAttachment(attachment, conversationID: conversationID, progress: nil)
    }

    func preuploadAttachment(
        _ attachment: PendingAttachment,
        conversationID: UUID?,
        progress: (@MainActor @Sendable (Int64, Int64) -> Void)?
    ) async -> UploadOutcome {
        _ = progress
        _ = attachment
        _ = conversationID
        return .unsupported
    }
}

extension HeraldClientProtocol {
    /// A transport that also has a request/response form is not stream-only.
    var streamsOnly: Bool { false }

    /// Default: a transport without a targeted send uses its selected
    /// conversation, exactly as before. Eris implements the targeted form.
    func send(to conversationID: UUID, message: String, attachments: [PendingAttachment], clientMessageID: UUID, continuationContext: String?) async -> Message {
        await send(message: message, attachments: attachments, clientMessageID: clientMessageID, continuationContext: continuationContext)
    }

    func sendStreaming(to conversationID: UUID, message: String, attachments: [PendingAttachment], clientMessageID: UUID, continuationContext: String?) -> AsyncStream<StreamingUpdate> {
        sendStreaming(message: message, attachments: attachments, clientMessageID: clientMessageID, continuationContext: continuationContext)
    }
}

extension HeraldClientProtocol {
    func cronJobs() async throws -> [ErisCronJob] { [] }
    func skillCatalog() async throws -> [ErisSkill] { [] }
    func skillAudit() async throws -> ErisSkillAudit {
        throw ErisError.server(
            status: 501,
            code: "skill_audit_unsupported",
            message: "this transport cannot audit the skill library"
        )
    }
    /// A transport with no schedule write answers a refusal, not silence: a
    /// create button that does nothing is indistinguishable from a network drop.
    func createCronJob(name: String, schedule: String, prompt: String) async throws -> ErisCronJob {
        throw ErisError.server(
            status: 501,
            code: "schedule_unsupported",
            message: "this transport cannot write schedules"
        )
    }
    func setCronJobEnabled(id: String, enabled: Bool) async throws -> ErisCronJob {
        throw ErisError.server(
            status: 501,
            code: "schedule_unsupported",
            message: "this transport cannot write schedules"
        )
    }
    func deleteCronJob(id: String) async throws {
        throw ErisError.server(
            status: 501,
            code: "schedule_unsupported",
            message: "this transport cannot write schedules"
        )
    }
}

extension HeraldClientProtocol {
    /// Transports without a job-state route cannot settle a send.
    func jobState(daemonJobID: String) async -> LiveHeraldClient.JobStatusResponse? { nil }
}

/// What happened to a pre-upload.
///
/// Three outcomes, not an optional. The previous signature returned `String?` where nil
/// meant BOTH "this client cannot pre-upload" and "the upload failed" - opposite facts
/// with opposite remedies. The caller folded them into one, so a failed upload showed
/// nothing at all: no reason, no retry, and a file that simply never appeared.
enum UploadOutcome: Equatable {
    /// The daemon stored it, under this id.
    case uploaded(String)
    /// This client has no pre-upload path; the send will carry the file instead.
    ///
    /// Not an error, and the chip must not show one.
    case unsupported
    /// The upload was attempted and did not land.
    case failed(String)
}
