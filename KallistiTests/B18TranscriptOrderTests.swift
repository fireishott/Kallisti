import Foundation
import Testing
@testable import Kallisti

@MainActor
@Suite("B18 transcript ordering — local-only anchoring and identity-map resolution")
struct B18TranscriptOrderTests {

    // MARK: - Helpers

    private func makeMsg(_ id: UUID, _ sender: MessageSender, _ content: String,
                         jobID: UUID? = nil, clientMessageID: UUID? = nil,
                         isStreaming: Bool = false, reasoning: String = "") -> Message {
        Message(id: id, clientMessageID: clientMessageID, sender: sender,
                content: content, jobID: jobID, isStreaming: isStreaming,
                reasoning: reasoning)
    }

    private func merge(local: [Message], refreshed: [Message]) -> [Message] {
        let localConv = Conversation(id: UUID(), title: "Test", messages: local)
        let refreshedConv = Conversation(id: localConv.id, title: "Test", messages: refreshed)
        let store = ChatStore(heraldClient: MockHeraldClient(), persistence: MockPersistence())
        let merged = store.mergeConversationMetadata(from: localConv, into: refreshedConv)
        return merged?.messages ?? []
    }

    // MARK: - Tests

    @Test("Assistant reply never precedes its own prompt")
    func assistantReplyNeverPrecedesItsPrompt() {
        let u1ID = UUID(), a1ID = UUID(), u2ID = UUID(), a2ID = UUID()
        let job2 = UUID()

        let local: [Message] = [
            makeMsg(u1ID, .user, "First question"),
            makeMsg(a1ID, .herald, "First answer", jobID: UUID()),
            makeMsg(u2ID, .user, "Second question", jobID: job2),
            makeMsg(a2ID, .herald, "", jobID: job2, isStreaming: true, reasoning: "thinking..."),
        ]

        // Full refresh (GET /conversation): the server returns u1 and a1 under
        // their original ids, but u2 under a server-assigned id with
        // clientMessageId pointing at the local u2.  a2 is absent (streaming
        // placeholder not yet persisted).  This is the exact D1 scenario.
        let serverU2ID = UUID()
        let refreshed: [Message] = [
            makeMsg(u1ID, .user, "First question"),
            makeMsg(a1ID, .herald, "First answer", jobID: UUID()),
            makeMsg(serverU2ID, .user, "Second question",
                    jobID: job2, clientMessageID: u2ID),
        ]

        let merged = merge(local: local, refreshed: refreshed)

        // The merged array must end with a2 (the streaming reply, now settled).
        guard let lastMsg = merged.last else {
            Issue.record("merged array is empty")
            return
        }
        #expect(lastMsg.sender == .herald)
        #expect(lastMsg.id == a2ID, "Streaming placeholder should be last")

        // u2 must appear BEFORE a2.
        let u2Idx = merged.firstIndex(where: { $0.id == serverU2ID })
        let a2Idx = merged.firstIndex(where: { $0.id == a2ID })
        #expect(u2Idx != nil)
        #expect(a2Idx != nil)
        #expect(u2Idx! < a2Idx!)
    }

    @Test("History is not appended after the newest turn")
    func historyIsNotAppendedAfterTheNewestTurn() {
        let u1ID = UUID(), a1ID = UUID(), u2ID = UUID()
        let job2 = UUID()

        let local: [Message] = [
            makeMsg(u1ID, .user, "Old question"),
            makeMsg(a1ID, .herald, "Old answer", jobID: UUID()),
            makeMsg(u2ID, .user, "New question", jobID: job2),
        ]

        let serverU2ID = UUID()
        let refreshed: [Message] = [
            makeMsg(u1ID, .user, "Old question"),
            makeMsg(a1ID, .herald, "Old answer", jobID: UUID()),
            makeMsg(serverU2ID, .user, "New question",
                    jobID: job2, clientMessageID: u2ID),
        ]

        let merged = merge(local: local, refreshed: refreshed)

        // u1 and a1 must appear at indices 0 and 1, not appended at the end.
        let u1Idx = merged.firstIndex(where: { $0.id == u1ID })
        let a1Idx = merged.firstIndex(where: { $0.id == a1ID })
        #expect(u1Idx == 0)
        #expect(a1Idx == 1)
    }

    @Test("Interleaved local-only runs keep transcript order")
    func interleavedLocalOnlyRunsKeepTranscriptOrder() {
        // Two consecutive local-only turns — neither has a server twin.
        let l1ID = UUID(), l2ID = UUID()

        let local: [Message] = [
            makeMsg(l1ID, .user, "Local-only one"),
            makeMsg(l2ID, .user, "Local-only two"),
        ]

        let refreshed: [Message] = []

        let merged = merge(local: local, refreshed: refreshed)

        #expect(merged.count == 2)
        // Must keep original relative order, not reversed.
        guard merged.count == 2 else { return }
        #expect(merged[0].id == l1ID)
        #expect(merged[1].id == l2ID)
    }

    // MARK: - WP2: D2

    @Test("Non-contiguous jobID group keeps exactly one reasoning card on the last row")
    func nonContiguousJobIDGroupKeepsOneReasoningCard() {
        let jobA = UUID()
        let serverRow1ID = UUID(), serverRow2ID = UUID()

        // Simulate: herald(job A, reasoning) → system(nil) → herald(job A, reasoning)
        // The system row breaks contiguity. Only the LAST herald row keeps reasoning.
        let refreshed: [Message] = [
            makeMsg(serverRow1ID, .herald, "Tool output",
                    jobID: jobA, reasoning: "Searching the database…"),
            Message(sender: .system, content: "--- tool boundary ---",
                    jobID: nil),  // ← nil jobId breaks contiguity
            makeMsg(serverRow2ID, .herald, "Final answer",
                    jobID: jobA, reasoning: "Cross-referencing results…"),
        ]

        let merged = merge(local: [], refreshed: refreshed)

        // Count rows with non-empty reasoning for job A.
        let reasoningRows = merged.filter { $0.jobID == jobA && !$0.reasoning.isEmpty }
        #expect(reasoningRows.count == 1,
                "Expected 1 reasoning row but got \(reasoningRows.count)")

        // It must be the LAST herald row of job A.
        if let lastIdx = merged.lastIndex(where: { $0.jobID == jobA && $0.sender == .herald }) {
            #expect(!merged[lastIdx].reasoning.isEmpty, "Last row should keep reasoning")
        }
    }
}
// Appended 2026-11-16 with the transcript fixes.
//
// The view used to re-sort the merged transcript by timestamp, mixing the phone's
// clock (optimistic rows) with the daemon's (fetched rows). A prompt stored a few
// hundred milliseconds before the phone's own timestamp sorted below the reply it
// produced, which reads as a transcript out of order. These tests pin the invariant
// that replaced it: the merged order is the order, and the live placeholder stays
// at the bottom.

@MainActor
@Suite("Transcript rows keep the merged order")
struct TranscriptRowOrderTests {

    private func makeMsg(
        _ id: UUID,
        _ sender: MessageSender,
        _ content: String,
        at timestamp: Date,
        jobID: UUID? = nil,
        isStreaming: Bool = false
    ) -> Message {
        var message = Message(id: id, clientMessageID: nil, sender: sender, content: content)
        message.timestamp = timestamp
        message.jobID = jobID
        message.isStreaming = isStreaming
        return message
    }

    /// A prompt that carries a later local timestamp than the reply it produced
    /// must still render above that reply, because the array says so.
    @Test("A clock that disagrees with the array does not reorder the transcript")
    func clocksDoNotReorder() {
        let prompt = UUID(), reply = UUID()
        let now = Date()
        let messages = [
            makeMsg(prompt, .user, "question", at: now.addingTimeInterval(5)),
            makeMsg(reply, .herald, "answer", at: now, jobID: UUID()),
        ]

        let rows = ChatScreen.transcriptRows(messages)
        #expect(rows.map(\.id) == [prompt, reply])
    }

    /// The live placeholder keeps its place at the bottom even when its creation
    /// timestamp is the oldest part of the turn.
    @Test("The streaming row is pinned last")
    func streamingRowIsPinnedLast() {
        let earlier = UUID(), live = UUID(), later = UUID()
        let now = Date()
        let messages = [
            makeMsg(earlier, .user, "question", at: now),
            makeMsg(live, .herald, "", at: now.addingTimeInterval(-30), jobID: UUID(), isStreaming: true),
            makeMsg(later, .user, "another", at: now.addingTimeInterval(10)),
        ]

        let rows = ChatScreen.transcriptRows(messages)
        #expect(rows.last?.id == live)
        #expect(rows.count == 3)
    }

    /// Nothing is dropped or duplicated on the way through.
    @Test("Every row survives exactly once")
    func rowsAreComplete() {
        let ids = (0..<6).map { _ in UUID() }
        let now = Date()
        let messages = ids.enumerated().map { index, id in
            makeMsg(id, index.isMultiple(of: 2) ? .user : .herald,
                    "row \(index)", at: now.addingTimeInterval(Double(index)))
        }

        let rows = ChatScreen.transcriptRows(messages)
        #expect(rows.map(\.id) == ids)
    }
}

// Appended 2026-11-16 with the transcript fixes.
//
// The three layers that decide whether a phone can find its own history:
//   1. the map from local chat id to daemon conversation id,
//   2. which chat is open,
//   3. binding before the turn is created.
// Each of these was missing at some point, and each produced the same symptom: an
// empty transcript. They are tested here rather than assumed.

@Suite("The conversation map survives a relaunch")
@MainActor
struct ConversationPersistenceTests {

    private func freshDefaults() {
        UserDefaults.standard.removeObject(forKey: "eris.conversationMap.v1")
        UserDefaults.standard.removeObject(forKey: "eris.openConversation.v1")
    }

    /// A map written by one client is read by the next one.
    @Test("A bound conversation is remembered")
    func mapIsRestored() {
        freshDefaults()
        let local = UUID()
        UserDefaults.standard.set(
            [local.uuidString: "conversation-abc"],
            forKey: "eris.conversationMap.v1"
        )

        let client = ErisHeraldClient()
        #expect(client.boundConversationID(for: local) == "conversation-abc")
        freshDefaults()
    }

    /// The open chat comes back, with its id and title, so the app reopens the
    /// transcript instead of minting a new chat id that the map cannot resolve.
    @Test("The open chat is reopened, not replaced")
    func openConversationIsRestored() async {
        freshDefaults()
        let id = UUID()
        UserDefaults.standard.set([id.uuidString, "Tide pools"], forKey: "eris.openConversation.v1")

        let client = ErisHeraldClient()
        let reopened = await client.loadConversation()
        #expect(reopened.id == id)
        #expect(reopened.title == "Tide pools")
        freshDefaults()
    }

    /// A first launch has nothing stored and gets a new chat, rather than a
    /// failure.
    @Test("A first launch starts a new chat")
    func firstLaunchStartsFresh() async {
        freshDefaults()
        let client = ErisHeraldClient()
        let fresh = await client.loadConversation()
        #expect(fresh.messages.isEmpty)
        #expect(fresh.title == "New Chat")
        freshDefaults()
    }
}

// Appended 2026-11-16 with the transcript fixes.
//
// The operator saw one prompt three times: an optimistic copy, a streamed copy and
// a fetched copy all survived the merge. The assistant pass collapsed rows sharing
// a jobID; a user row has no jobID, so it was invisible to that pass. These tests
// pin the second invariant: one clientMessageID, one bubble.

@MainActor
@Suite("A prompt is shown once")
struct PromptDedupeTests {

    private func makeMsg(
        _ id: UUID,
        _ sender: MessageSender,
        _ content: String,
        clientMessageID: UUID? = nil,
        jobID: UUID? = nil
    ) -> Message {
        Message(id: id, clientMessageID: clientMessageID, sender: sender, content: content, jobID: jobID)
    }

    private func merged(local: [Message], refreshed: [Message]) -> [Message] {
        let localConv = Conversation(id: UUID(), title: "Test", messages: local)
        let refreshedConv = Conversation(id: localConv.id, title: "Test", messages: refreshed)
        let store = ChatStore(heraldClient: MockHeraldClient(), persistence: MockPersistence())
        return store.mergeConversationMetadata(from: localConv, into: refreshedConv)?.messages ?? []
    }

    /// Three copies of one prompt, all carrying the same client message id, become
    /// one row.
    @Test("Three copies of one prompt collapse to one")
    func threeCopiesBecomeOne() {
        let clientID = UUID()
        let copies = [
            makeMsg(UUID(), .user, "How is the iOS side of things?", clientMessageID: clientID),
            makeMsg(UUID(), .user, "How is the iOS side of things?", clientMessageID: clientID),
            makeMsg(UUID(), .user, "How is the iOS side of things?", clientMessageID: clientID),
        ]
        let rows = merged(local: copies, refreshed: copies)
        let prompts = rows.filter { $0.sender == .user && $0.content.hasPrefix("How is") }
        #expect(prompts.count == 1)
    }

    /// Two different prompts, each sent once, both survive: the collapse must not
    /// eat a conversation.
    @Test("Different prompts are not collapsed")
    func differentPromptsSurvive() {
        let first = makeMsg(UUID(), .user, "first question", clientMessageID: UUID())
        let second = makeMsg(UUID(), .user, "second question", clientMessageID: UUID())
        let rows = merged(local: [first, second], refreshed: [first, second])
        #expect(rows.filter { $0.sender == .user }.count == 2)
    }

    /// The same prompt sent twice on purpose is two prompts, because the ids differ.
    @Test("The same text sent twice stays two prompts")
    func repeatedTextIsNotCollapsed() {
        let a = makeMsg(UUID(), .user, "yes", clientMessageID: UUID())
        let b = makeMsg(UUID(), .user, "yes", clientMessageID: UUID())
        let rows = merged(local: [a, b], refreshed: [a, b])
        #expect(rows.filter { $0.sender == .user }.count == 2)
    }
}

// Appended 2026-11-16 with the transcript fixes.
//
// Scrolling to the top of a transcript asks for the page before the oldest message
// held. These tests drive ChatStore.loadOlderMessagesIfNeeded with a client that
// answers a page, and pin what the store does with it: prepend, keep the existing
// rows, and stop asking once the daemon says there is no more.

@MainActor
@Suite("Scrolling to the top loads the page before it")
struct OlderPageTests {

    private func makeMsg(_ content: String, sender: MessageSender = .user) -> Message {
        // A row the daemon could page from: paging anchors on its own message id,
        // and a row built only from a derived UUID has nowhere to anchor.
        Message(
            id: UUID(),
            clientMessageID: nil,
            sender: sender,
            content: content,
            erisID: "daemon-" + UUID().uuidString
        )
    }

    private func store(_ mock: MockHeraldClient, messages: [Message]) async -> ChatStore {
        let conversation = Conversation(id: UUID(), title: "Test", messages: messages)
        mock.currentConversation = conversation
        let store = ChatStore(heraldClient: mock, persistence: MockPersistence())
        // Finish the store's own load first. Its load replaces the transcript, so a
        // page requested before that finished was requested against nothing - which
        // is exactly what the xcresult showed: pagesAsked == 0.
        await store.loadConversationIfNeeded()
        store.conversation = conversation
        return store
    }

    /// The older page goes above what is already there, and nothing is lost.
    @Test("An older page is prepended")
    func olderPageIsPrepended() async {
        let mock = MockHeraldClient()
        let held = [makeMsg("current one"), makeMsg("current two", sender: .herald)]
        let older = [makeMsg("ancient one"), makeMsg("ancient two", sender: .herald)]
        mock.pages = [(older, true)]
        let chat = await store(mock, messages: held)

        await chat.loadOlderMessagesIfNeeded()

        #expect(chat.conversation?.messages.map(\.content) == [
            "ancient one", "ancient two", "current one", "current two",
        ])
        #expect(mock.pagesAsked == 1)
        #expect(chat.canLoadOlder)
    }

    /// Once the daemon answers no more, the store stops asking - a transcript at
    /// the true beginning must not hammer the route.
    @Test("No more pages stops the asking")
    func exhaustedStopsAsking() async {
        let mock = MockHeraldClient()
        let held = [makeMsg("only one")]
        mock.pages = [([makeMsg("older")], false)]
        let chat = await store(mock, messages: held)

        await chat.loadOlderMessagesIfNeeded()
        await chat.loadOlderMessagesIfNeeded()

        #expect(chat.canLoadOlder == false)
        #expect(mock.pagesAsked == 1)
    }

    /// An empty answer leaves the transcript alone rather than clearing it.
    @Test("An empty page changes nothing")
    func emptyPageIsHarmless() async {
        let mock = MockHeraldClient()
        let held = [makeMsg("kept")]
        let chat = await store(mock, messages: held)

        await chat.loadOlderMessagesIfNeeded()

        #expect(mock.pagesAsked == 1)
        #expect(chat.conversation?.messages.count == 1)
        #expect(chat.canLoadOlder == false)
    }
}

// Appended 2026-11-16 with the transcript fixes.
//
// The send path's last unproven piece: deciding which conversation a message is
// written to. Everything in this area that looked right and was not - the wrong
// function fixed, an in-memory map, a dispatch that resolved to an empty default -
// argued for making the decision a function and exercising it.

@MainActor
@Suite("A send is bound to a conversation before it goes out")
struct SendBindingTests {

    /// Already bound: no second conversation, and the same one comes back.
    @Test("An existing binding is reused")
    func existingBindingIsReused() async {
        let local = UUID()
        let binding = await ErisHeraldClient.bindForSend(
            localID: local,
            lookup: { _ in "conversation-existing" },
            ensure: { _ in
                Issue.record("ensure must not run when a conversation is already bound")
                return true
            }
        )
        #expect(binding == .ready("conversation-existing"))
    }

    /// Unbound: one bind, then the new conversation.
    @Test("An unbound chat is bound once")
    func unboundChatIsBound() async {
        let local = UUID()
        var attempts = 0
        let binding = await ErisHeraldClient.bindForSend(
            localID: local,
            lookup: { _ in attempts > 0 ? "conversation-new" : nil },
            ensure: { _ in
                attempts += 1
                return true
            }
        )
        #expect(binding == .ready("conversation-new"))
        #expect(attempts == 1)
    }

    /// A bind that fails twice must refuse, not send into nothing.
    @Test("A failed bind refuses the send")
    func failedBindRefuses() async {
        let binding = await ErisHeraldClient.bindForSend(
            localID: UUID(),
            lookup: { _ in nil },
            ensure: { _ in false }
        )
        #expect(binding == .refused)
    }

    /// With no local chat there is nothing to bind, so it refuses rather than
    /// sending a turn that cannot be stored.
    @Test("No chat means no send")
    func noChatRefuses() async {
        let binding = await ErisHeraldClient.bindForSend(
            localID: nil,
            lookup: { _ in "should-not-happen" },
            ensure: { _ in true }
        )
        #expect(binding == .refused)
    }

    /// A bind that only works on the second attempt still sends: a cold launch can
    /// lose the first to the pairing handshake.
    @Test("The second attempt is given a chance")
    func secondAttemptCounts() async {
        var attempts = 0
        let binding = await ErisHeraldClient.bindForSend(
            localID: UUID(),
            lookup: { _ in attempts >= 2 ? "conversation-after-retry" : nil },
            ensure: { _ in
                attempts += 1
                return true
            }
        )
        #expect(binding == .ready("conversation-after-retry"))
        #expect(attempts == 2)
    }
}

// Appended 2026-11-16: the attachments the operator's turn carried.
//
// Taken from the live daemon - `GET /v1/conversations/{id}` on the conversation
// where the agent attached a PDF - so this decodes what the phone actually
// receives, not a hand-made approximation.

@Suite("A turn's attachments decode")
struct AttachmentDecodeTests {

    /// The exact keys the daemon sends, including `media_type`.
    private let messageJSON = """
    {
      "id": "01a1e389-cfb0-7000-8000-000000000000",
      "role": "assistant",
      "body": "Attached.",
      "state": "complete",
      "created_at": "2026-11-16T08:47:00.000Z",
      "reasoning": null,
      "tools": [],
      "client_message_id": null,
      "job_id": "01a1e389-cfb0-7000-8000-000000000001",
      "attachments": [
        {
          "id": "01a1e389-ddb2-729b-89a1-1e3d905cfef2",
          "name": "HYTE-Y70-Touch-Infinite-Unraid-Architecture-v1.1.pdf",
          "size": 664296,
          "media_type": "application/pdf"
        }
      ]
    }
    """

    @Test("A PDF attachment survives decoding")
    func pdfDecodes() throws {
        let data = Data(messageJSON.utf8)
        let message = try JSONDecoder().decode(ErisConversationMessage.self, from: data)
        #expect(message.attachments.count == 1)
        #expect(message.attachments.first?.name.hasSuffix(".pdf") == true)
        #expect(message.attachments.first?.mediaType == "application/pdf")
        #expect(message.attachments.first?.size == 664296)
    }

    /// A daemon that predates the key still decodes.
    @Test("A message without attachments decodes to none")
    func missingAttachmentsAreEmpty() throws {
        let json = """
        {"id":"x","role":"assistant","body":"hi","state":"complete","created_at":"2026-01-01T00:00:00.000Z","reasoning":null,"tools":[],"client_message_id":null,"job_id":null}
        """
        let message = try JSONDecoder().decode(ErisConversationMessage.self, from: Data(json.utf8))
        #expect(message.attachments.isEmpty)
    }
}

// Appended 2026-11-16: a reply cannot render above its own prompt.
//
// Both rows of a turn carry the same job id, so this is checkable rather than a
// matter of opinion. The operator saw the answer above the message it answered.

@MainActor
@Suite("A turn renders prompt first, answer second")
struct TurnOrderTests {

    private func row(_ sender: MessageSender, _ text: String, job: UUID?) -> Message {
        Message(
            id: UUID(),
            clientMessageID: nil,
            sender: sender,
            content: text,
            timestamp: .now,
            jobID: job
        )
    }

    @Test("An answer below its prompt is left alone")
    func correctOrderIsKept() {
        let job = UUID()
        let prompt = row(.user, "Good morning.", job: job)
        let answer = row(.herald, "Morning, Curtis.", job: job)
        let rows = ChatScreen.transcriptRows([prompt, answer])
        #expect(rows.map(\.content) == ["Good morning.", "Morning, Curtis."])
    }

    @Test("An answer above its prompt is repaired")
    func answerAbovePromptIsMoved() {
        let job = UUID()
        let answer = row(.herald, "Morning, Curtis.", job: job)
        let prompt = row(.user, "Good morning.", job: job)
        let rows = ChatScreen.transcriptRows([answer, prompt])
        #expect(rows.map(\.content) == ["Good morning.", "Morning, Curtis."])
    }

    @Test("A different turn is not dragged along")
    func otherTurnsAreUntouched() {
        let first = UUID(), second = UUID()
        let a1 = row(.user, "one", job: first)
        let b1 = row(.herald, "two", job: first)
        let a2 = row(.user, "three", job: second)
        let b2 = row(.herald, "four", job: second)
        let rows = ChatScreen.transcriptRows([a1, b1, a2, b2])
        #expect(rows.map(\.content) == ["one", "two", "three", "four"])
    }
}


/// ---------------------------------------------------------------------------
/// A latched stream phase must not be able to hold the queue forever.
///
/// Reported 2026-11-28, twice, with screenshots: "app looking like no activity
/// going on and user is having to put in a nudge... not a nudge to the agent but
/// more of a refresh of the app". Then, exactly: "a banner across the bottom to
/// queue the message will come but no turn to stop or steer. Message just stuck
/// in a hold."
///
/// The mechanism these tests pin: `drainQueueIfIdle` refused to advance while
/// `streamingPhase != .idle`, and the one thing that sets that phase after a
/// stall - the watchdog - has no stream left to clear it. So every tick answered
/// "something is running" about a turn that no longer existed, the banner
/// promised the message would "send after this turn", and it never did.
///
/// Live daemon job `01a22578-0ae9` is the turn behind that screenshot: it held a
/// live lease and kept writing frames while the phone showed no active turn.

@MainActor
@Suite("A stalled turn cannot latch the queue")
struct StalledQueueDrainTests {

    private func makeStallScratchDirectory() -> URL {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("stalled-queue-\(UUID().uuidString)", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    private func makeStallPersistence() -> any AppPersistenceStoreProtocol {
        let suiteName = "stalled-queue-\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suiteName)!
        defaults.removePersistentDomain(forName: suiteName)
        return UserDefaultsAppPersistenceStore(defaults: defaults)
    }

    /// A client that reports a connected transport but knows no live turn, which
    /// is what the phone had after the watchdog gave up: the daemon socket was
    /// there, the turn it had been reading was not.
    private final class StallBlindClient: HeraldClientProtocol, @unchecked Sendable {
        var connectionStatus: ConnectionStatus = .connected
        var streamsOnly: Bool { true }
        private(set) var currentConversation: Conversation?
        var probeCalls = 0
        /// Whether the daemon still owns a turn for this conversation.
        var live = false

        init(conversation: Conversation) {
            currentConversation = conversation
        }

        func connect() async {}
        func disconnect() async {}
        func send(message: String, attachments: [PendingAttachment], clientMessageID: UUID, continuationContext: String?) async -> Message {
            Message(id: clientMessageID, clientMessageID: clientMessageID, sender: .herald, content: "ok", status: .delivered)
        }
        func sendStreaming(message: String, attachments: [PendingAttachment], clientMessageID: UUID, continuationContext: String?) -> AsyncStream<StreamingUpdate> {
            AsyncStream { $0.finish() }
        }
        func resumeStreaming(jobID: String) -> AsyncStream<StreamingUpdate> {
            AsyncStream { $0.finish() }
        }
        func loadConversation() async -> Conversation { currentConversation ?? Conversation(title: "New Chat") }
        func loadConversation(id: UUID) async throws -> Conversation {
            currentConversation ?? Conversation(id: id, title: "New Chat")
        }
        func clearConversation() async throws -> Conversation { Conversation(title: "New Chat") }

        /// Explicit compaction is inert here: this double only models the calls it needs.
        func compressConversation(id: UUID) async throws -> ErisCompressResult {
            ErisCompressResult(ok: false, reason: "unsupported", message: nil, covered: nil, summaryChars: nil)
        }
        func injectVoiceTranscript(voiceSessionId: UUID) async throws -> Conversation { Conversation(title: "New Chat") }
        func listSessions(limit: Int, offset: Int, allDevices: Bool) async throws -> SessionListResponse {
            SessionListResponse(sessions: [], total: 0)
        }
        func searchSessions(query: String, allDevices: Bool) async throws -> [SessionSummary] { [] }
        func createSession(title: String) async throws -> SessionSummary { SessionSummary(id: UUID(), title: title) }
        func ensureConversation(id: UUID) async -> Bool { true }
        func deleteSession(id: UUID) async throws {}
        func archiveSession(id: UUID) async throws {}
        func togglePinSession(id: UUID) async throws -> SessionSummary { SessionSummary(id: id, title: "T") }
        func renameSession(id: UUID, title: String) async throws -> SessionSummary { SessionSummary(id: id, title: title) }
        func generateSessionTitle(sessionId: UUID, userMessage: String, assistantMessage: String) async throws -> String { "T" }
        func getJobStatus(_ jobId: UUID) async -> LiveHeraldClient.JobStatusResponse? { nil }
        func sendMessage(_ text: String, conversationID: UUID, clientMessageID: UUID) async throws -> Message {
            Message(sender: .herald, content: "ok", status: .delivered)
        }
        func cancelJob(jobID: UUID) async throws {}
        /// No live turn behind this conversation, which is the truth after a
        /// stall: the daemon settled it or this device stopped tracking it.
        /// `live` flips it for the test that checks a real turn is respected.
        func resumeActiveSessionIfNeeded() async -> Bool {
            probeCalls += 1
            return live
        }
    }

    /// RED without the fix: with no stream and no in-flight item, a non-idle
    /// phase must not stop the queue from advancing. Before the fix this
    /// returned early on `streamingPhase == .idle` and the queued message sat
    /// there for good.
    @Test("A stalled phase with no stream behind it does not hold the queue")
    func stalledPhaseDoesNotHoldQueue() async throws {
        let conversation = Conversation(title: "Stalled")
        let client = StallBlindClient(conversation: conversation)
        let store = ChatStore(
            heraldClient: client,
            persistence: makeStallPersistence(),
            outboxBaseDirectory: makeStallScratchDirectory()
        )
        store.useStreaming = true
        store.setPollingEnabled(true)
        store.conversation = conversation

        // The state the screenshot showed: a latched phase, nothing streaming.
        store.streamingPhase = .stalled
        #expect(!store.isStreaming, "the precondition is a phase with no stream")

        let record = store.enqueueMessage("Follow-up that must send", clientMessageID: UUID())
        #expect(record?.state == .queued, "the message lands in the queue")

        await store.drainQueueIfIdle()

        // The latch is gone, which is the whole claim. It is deliberately NOT
        // `== .idle`: once the drain actually advances, the submit sets `.sending`,
        // and asserting a post-submit phase made this test fail for the right
        // reason at the wrong moment.
        #expect(
            store.streamingPhase != .stalled,
            "a phase no stream owns must be cleared so the queue can advance"
        )
        #expect(
            client.probeCalls > 0,
            "the daemon is asked before the app declares its own turn gone"
        )
    }

    /// The other half of the contract: a phase that DOES have a live turn behind
    /// it must not be cleared, or the app would abandon a turn that is working.
    @Test("A phase the daemon still reports live is left alone")
    func liveTurnIsNeverCleared() async throws {
        let conversation = Conversation(title: "Live")
        let client = StallBlindClient(conversation: conversation)
        client.live = true
        let store = ChatStore(
            heraldClient: client,
            persistence: makeStallPersistence(),
            outboxBaseDirectory: makeStallScratchDirectory()
        )
        store.useStreaming = true
        store.setPollingEnabled(true)
        store.conversation = conversation
        store.streamingPhase = .streaming

        _ = store.enqueueMessage("Queued behind a live turn", clientMessageID: UUID())
        await store.drainQueueIfIdle()

        #expect(
            store.streamingPhase == .streaming,
            "a turn the daemon still owns must keep its phase"
        )
    }
}

/// ---------------------------------------------------------------------------
/// A chat's model belongs to that chat.
///
/// Reported 2026-11-29: "user can use default model in one chat then start a new
/// chat and change to minimax m3. And when going back to chat A the model picker
/// will display the last selected model BUT, the chat session continues to use the
/// model the chat was started with".
///
/// The daemon records a model PER CONVERSATION (`chat_conversations.model`),
/// writes it on every turn and returns it on the transcript. The picker read one
/// PROCESS-GLOBAL instead, so the chip showed whichever chat was switched last
/// while the turn kept using this chat's own model. These pin the two halves that
/// make the chip agree with the turn: the transcript decode carries the model, and
/// a switch is recorded against the chat it was made in.
@MainActor
@Suite("A chat's model belongs to that chat")
struct ConversationModelTests {

    /// The daemon's own answer decodes onto the chat, rather than being dropped.
    @Test("The transcript carries the conversation's model")
    func transcriptCarriesModel() throws {
        let payload = """
        {"id":"conv-1","title":"Tide pools","model":"commandcode/minimax-m3.1-flash",
         "messages":[],"truncated":false}
        """
        let detail = try JSONDecoder().decode(
            ErisConversationDetail.self,
            from: Data(payload.utf8)
        )
        #expect(detail.model == "commandcode/minimax-m3.1-flash")
    }

    /// A daemon that sends no model must not invent one: absent is absent, and the
    /// picker falls back to the global rather than drawing an empty chip.
    @Test("A transcript with no model decodes to nil")
    func transcriptWithoutModelIsNil() throws {
        let payload = #"{"id":"conv-2","title":"New Chat","messages":[],"truncated":false}"#
        let detail = try JSONDecoder().decode(
            ErisConversationDetail.self,
            from: Data(payload.utf8)
        )
        #expect(detail.model == nil)
        #expect(ErisHeraldClient.nonEmpty(detail.model) == nil)
    }

    /// `""` and absent must mean the same thing at the boundary, or a blank chip
    /// renders with no text at all.
    @Test("A blank model is treated as absent")
    func blankModelIsAbsent() {
        #expect(ErisHeraldClient.nonEmpty("") == nil)
        #expect(ErisHeraldClient.nonEmpty("   ") == nil)
        #expect(ErisHeraldClient.nonEmpty(" minimax/m3 ") == "minimax/m3")
    }

    /// A switch made while one chat is open is recorded against THAT chat, and
    /// leaves the other chat's model alone. This is the reported bug in one test.
    @Test("Switching a model does not move another chat's model")
    func switchingDoesNotMoveAnotherChat() async {
        let suiteName = "conversation-model-\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suiteName)!
        defaults.removePersistentDomain(forName: suiteName)
        let persistence = UserDefaultsAppPersistenceStore(defaults: defaults)
        let scratch = FileManager.default.temporaryDirectory
            .appendingPathComponent("conv-model-\(UUID().uuidString)", isDirectory: true)
        try? FileManager.default.createDirectory(at: scratch, withIntermediateDirectories: true)

        let store = ChatStore(
            heraldClient: MockHeraldClient(),
            persistence: persistence,
            outboxBaseDirectory: scratch
        )
        // Chat A ran on the default model and the daemon said so.
        let chatA = Conversation(title: "A", model: "commandcode/deepseek-v4.1-flash")
        store.conversation = chatA
        #expect(store.conversation?.model == "commandcode/deepseek-v4.1-flash")

        // The operator switches chat A to MiniMax. A records it...
        store.noteModelSwitched("commandcode/minimax-m3.1-flash")
        #expect(store.conversation?.model == "commandcode/minimax-m3.1-flash")

        // ...and then opens chat B, which is on its own model. B's model must be
        // B's, not the one just picked in A.
        let chatB = Conversation(title: "B", model: "commandcode/deepseek-v4.1-flash")
        store.conversation = chatB
        #expect(
            store.conversation?.model == "commandcode/deepseek-v4.1-flash",
            "opening another chat must show that chat's model, not the last pick"
        )
    }
}

/// ---------------------------------------------------------------------------
/// A turn's round badge belongs to the chat that is running it.
///
/// Reported 2026-11-29: "if a session is mid turn the turn counter in the top
/// left will still show activity for whatever session that is, across every chat
/// session".
///
/// `liveRound` is one value drawn once in the toolbar, and `.round` wrote it
/// unconditionally. A stream keeps running after the operator leaves its
/// conversation - that is what the detach-and-resume paths are for - so its
/// frames painted another chat's counter onto a thread that had done nothing.
@MainActor
@Suite("A round badge belongs to its own chat")
struct LiveRoundScopingTests {

    @Test("Only the chat that owns the turn may move the badge")
    func onlyOwningChatMovesBadge() {
        let running = UUID()
        let showingSomethingElse = UUID()

        #expect(ChatStore.isCurrentConversation(running, showing: running))
        #expect(!ChatStore.isCurrentConversation(running, showing: showingSomethingElse))
        // An attempt with no chat cannot be attributed, so it must not write:
        // skipping a cosmetic update is recoverable, painting it on the wrong
        // chat is not.
        #expect(!ChatStore.isCurrentConversation(nil, showing: running))
        #expect(!ChatStore.isCurrentConversation(running, showing: nil))
    }

    /// The badge is visible state, so the guard has to be reachable from the
    /// store's own consumer as well as from a test.
    @Test("LiveRoundProgress hides itself at zero")
    func badgeIsHiddenAtZero() {
        #expect(!LiveRoundProgress().isVisible)
        #expect(LiveRoundProgress(count: 1, total: 100).isVisible)
        #expect(LiveRoundProgress(count: 44, total: 100).isVisible)
    }
}

/// ---------------------------------------------------------------------------
/// A round badge must not outlive the turn that showed it.
///
/// Reported 2026-11-29, after the scoping fix shipped: "Still getting the ghost
/// round counting in the top left corner".
///
/// The first fix stopped the WRONG chat writing the badge. It did not help a value
/// nobody ever cleared: `.finished` was the only terminal frame that reset it, so a
/// turn ending any other way - a Stop tap, a provider refusal, a job the daemon
/// dropped - left `round 44/100` in the toolbar permanently. The badge is drawn
/// once for the whole app, so it read as a live turn in whatever chat was opened
/// next.
@MainActor
@Suite("A round badge does not outlive its turn")
struct GhostRoundTests {

    /// The reported sequence: a turn is running, the operator opens another chat.
    ///
    /// "Still getting the ghost round counting in the top left corner". The badge
    /// is drawn once for the whole app, and a stream keeps producing `.round`
    /// frames after the operator leaves its conversation - navigation detaches
    /// rather than cancels, which is what the resume paths are for. So the guard
    /// has to be on the CONSUMER, not only on the write.
    @Test("A turn running in another chat does not show its round here")
    func anotherChatsRunningTurnShowsNoBadge() async {
        let client = RoundThenFailClient()
        let scratch = FileManager.default.temporaryDirectory
            .appendingPathComponent("ghost-switch-\(UUID().uuidString)", isDirectory: true)
        try? FileManager.default.createDirectory(at: scratch, withIntermediateDirectories: true)
        let suiteName = "ghost-switch-\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suiteName)!
        defaults.removePersistentDomain(forName: suiteName)

        let store = ChatStore(
            heraldClient: client,
            persistence: UserDefaultsAppPersistenceStore(defaults: defaults),
            outboxBaseDirectory: scratch
        )
        store.useStreaming = true
        let chatA = UUID()
        store.conversation = Conversation(id: chatA, title: "A")

        let send = Task { await store.sendMessage("work in A") }
        // Let the turn start and emit at least one round.
        try? await Task.sleep(for: .milliseconds(250))
        // The operator opens a different chat while A is still running.
        store.conversation = Conversation(title: "B")
        // Let the still-running A stream keep emitting rounds.
        try? await Task.sleep(for: .milliseconds(400))
        send.cancel()

        #expect(
            !store.liveRound.isVisible,
            "chat B must not inherit A's round: \(store.liveRound.text ?? "none")"
        )

        // And the structural half, which is what makes this unable to regress: the
        // badge is read through the OPEN conversation, so switching back to A shows
        // A's round again and switching away hides it - no clearing required.
        store.conversation = Conversation(id: chatA, title: "A")
        #expect(
            store.liveRound.isVisible,
            "returning to the chat that IS running a turn must show its round"
        )
        store.conversation = Conversation(title: "B")
        #expect(!store.liveRound.isVisible, "and leaving it hides it again")
    }

    /// Emits a round, then fails. The shape of the reported ghost.
    private final class RoundThenFailClient: HeraldClientProtocol, @unchecked Sendable {
        var connectionStatus: ConnectionStatus = .connected
        var streamsOnly: Bool { true }
        private(set) var currentConversation: Conversation?

        init() { currentConversation = Conversation(title: "Failing chat") }

        func connect() async {}
        func disconnect() async {}
        func send(message: String, attachments: [PendingAttachment], clientMessageID: UUID, continuationContext: String?) async -> Message {
            Message(id: clientMessageID, clientMessageID: clientMessageID, sender: .herald, content: "ok", status: .delivered)
        }
        func sendStreaming(message: String, attachments: [PendingAttachment], clientMessageID: UUID, continuationContext: String?) -> AsyncStream<StreamingUpdate> {
            AsyncStream { continuation in
                Task { @MainActor in
                    continuation.yield(.messageSent(jobID: UUID(), daemonJobID: nil))
                    try? await Task.sleep(for: .milliseconds(120))
                    // The badge appears, and KEEPS appearing: a real stream emits
                    // a round per tool call, so the switch below lands mid-stream.
                    for round in 1...8 {
                        continuation.yield(.round(count: round, total: 100))
                        try? await Task.sleep(for: .milliseconds(100))
                    }
                    // ...and the turn ends without `.finished`.
                    continuation.yield(.failed("provider refused", category: "rate_limited", action: nil))
                    continuation.finish()
                }
            }
        }
        func resumeStreaming(jobID: String) -> AsyncStream<StreamingUpdate> { AsyncStream { $0.finish() } }
        func loadConversation() async -> Conversation { currentConversation ?? Conversation(title: "New Chat") }
        func loadConversation(id: UUID) async throws -> Conversation { currentConversation ?? Conversation(id: id, title: "New Chat") }
        func clearConversation() async throws -> Conversation { Conversation(title: "New Chat") }

        /// Explicit compaction is inert here: this double only models the calls it needs.
        func compressConversation(id: UUID) async throws -> ErisCompressResult {
            ErisCompressResult(ok: false, reason: "unsupported", message: nil, covered: nil, summaryChars: nil)
        }
        func injectVoiceTranscript(voiceSessionId: UUID) async throws -> Conversation { Conversation(title: "New Chat") }
        func listSessions(limit: Int, offset: Int, allDevices: Bool) async throws -> SessionListResponse {
            SessionListResponse(sessions: [], total: 0)
        }
        func searchSessions(query: String, allDevices: Bool) async throws -> [SessionSummary] { [] }
        func createSession(title: String) async throws -> SessionSummary { SessionSummary(id: UUID(), title: title) }
        func ensureConversation(id: UUID) async -> Bool { true }
        func deleteSession(id: UUID) async throws {}
        func archiveSession(id: UUID) async throws {}
        func togglePinSession(id: UUID) async throws -> SessionSummary { SessionSummary(id: id, title: "T") }
        func renameSession(id: UUID, title: String) async throws -> SessionSummary { SessionSummary(id: id, title: title) }
        func generateSessionTitle(sessionId: UUID, userMessage: String, assistantMessage: String) async throws -> String { "T" }
        func getJobStatus(_ jobId: UUID) async -> LiveHeraldClient.JobStatusResponse? { nil }
        func sendMessage(_ text: String, conversationID: UUID, clientMessageID: UUID) async throws -> Message {
            Message(sender: .herald, content: "ok", status: .delivered)
        }
        func cancelJob(jobID: UUID) async throws {}
        func resumeActiveSessionIfNeeded() async -> Bool { false }
    }
}
