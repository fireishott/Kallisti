import Foundation
import Testing
@testable import Kallisti

/// The initial message on a brand-new chat sometimes disappears until the chat is left
/// and re-opened.
///
/// A chat that has just been started has no server-side id yet. The optimistic row is
/// appended locally and the daemon is asked to create the conversation. Between those two
/// moments a load can run against a conversation the daemon does not know about, or a
/// refreshed payload can come back with no rows at all. Either one replacing the
/// conversation wholesale is what makes the operator's own words vanish.
@MainActor
@Suite("New chat keeps its first message")
struct NewChatFirstMessageTests {

    private func store() -> ChatStore {
        ChatStore(heraldClient: MockHeraldClient(), persistence: MockPersistence())
    }

    private func userRow(_ text: String) -> Message {
        Message(id: UUID(), clientMessageID: UUID(), sender: .user, content: text)
    }

    @Test("A merge into an empty server response keeps the local row")
    func emptyRefreshKeepsLocalRow() {
        let s = store()
        let id = UUID()
        let row = userRow("the very first thing I said")
        let local = Conversation(id: id, title: "New Chat", messages: [row])
        let refreshed = Conversation(id: id, title: "New Chat", messages: [])

        let merged = s.mergeConversationMetadata(from: local, into: refreshed)
        #expect(merged?.messages.count == 1, "the optimistic row must survive an empty refresh")
        #expect(merged?.messages.first?.content == "the very first thing I said")
    }

    @Test("A merge into a nil refresh keeps the local row")
    func nilRefreshKeepsLocalRow() {
        let s = store()
        let id = UUID()
        let row = userRow("hello")
        let local = Conversation(id: id, title: "New Chat", messages: [row])

        let merged = s.mergeConversationMetadata(from: local, into: nil)
        #expect(merged?.messages.count == 1)
    }

    @Test("A merge across different conversations does not leak the row")
    func differentConversationDoesNotLeak() {
        // The other half of the contract: the guard that protects against leakage must
        // keep working, so the fix for the case above cannot be "merge everything".
        let s = store()
        let row = userRow("belongs to chat A")
        let local = Conversation(id: UUID(), title: "A", messages: [row])
        let refreshed = Conversation(id: UUID(), title: "B", messages: [])

        let merged = s.mergeConversationMetadata(from: local, into: refreshed)
        #expect(merged?.messages.isEmpty == true, "a row must never cross into another chat")
    }
}

// MARK: - The load path

/// The merge is not what dropped the row; the load that fed it was.
///
/// `loadConversationInBackground` refuses to replace a transcript with a shorter one, but
/// that refusal used to require `sendPhase != .idle`. A send returns the phase to idle
/// while the daemon is still creating the conversation, so a load in that window was
/// unguarded and its short payload replaced the screen.
@MainActor
@Suite("A load does not shorten the transcript")
struct ShorterPayloadDoesNotReplaceTests {

    /// Only the title from a behind payload is taken.
    @Test("A shorter server payload leaves the rows alone")
    func shorterPayloadKeepsRows() {
        let store = ChatStore(heraldClient: MockHeraldClient(), persistence: MockPersistence())
        let id = UUID()
        store.conversation = Conversation(
            id: id,
            title: "New Chat",
            messages: [
                Message(id: UUID(), clientMessageID: UUID(), sender: .user, content: "first"),
                Message(id: UUID(), sender: .herald, content: "reply"),
            ]
        )
        // A load that finds the daemon still creating the conversation reports nothing.
        let behind = Conversation(id: id, title: "A Better Title", messages: [])
        let merged = store.mergeConversationMetadata(from: store.conversation, into: behind)
        // The merge alone would keep both rows - which is why the guard has to be in the
        // load path, and why this test pins the merge's half of the contract.
        #expect(merged?.messages.count == 2, "merge must not drop rows")
    }
}

// MARK: - Through the real load path

/// The guard actually under test.
///
/// These drive `loadConversationInBackground` itself rather than the merge, because the
/// defect was in the load: a shorter payload was allowed through whenever the send phase
/// happened to be idle, which is exactly the window a brand-new chat sits in.
@MainActor
@Suite("Load path keeps a new chat's first message")
struct LoadPathKeepsFirstMessageTests {

    private func makeStore(_ mock: MockHeraldClient) -> ChatStore {
        ChatStore(heraldClient: mock, persistence: MockPersistence())
    }

    @Test("A behind payload does not erase the sent message")
    func behindPayloadKeepsSentMessage() async {
        let mock = MockHeraldClient()
        let store = makeStore(mock)
        let id = UUID()
        let sent = Message(id: UUID(), clientMessageID: UUID(), sender: .user, content: "first words")
        store.conversation = Conversation(id: id, title: "New Chat", messages: [sent])

        // The daemon is still creating the conversation: it reports no rows yet.
        mock.currentConversation = Conversation(id: id, title: "A Good Title", messages: [])

        await store.loadConversationInBackground(
            id: id,
            capturedGeneration: 0,
            errorRelay: { _ in }
        )

        #expect(store.conversation?.messages.count == 1,
                "a load must not erase the message that was just sent")
        #expect(store.conversation?.messages.first?.content == "first words")
        // The title is still accepted from a payload that is behind on rows.
        print("PROBE1 title=\(store.conversation?.title ?? "nil") count=\(store.conversation?.messages.count ?? -1)")
        #expect(store.conversation?.title == "A Good Title")
    }

    @Test("A payload with the row is accepted normally")
    func completePayloadIsApplied() async {
        // The other half: the guard must not freeze a transcript forever. A payload that
        // does contain the row renders it, with the server's own id.
        let mock = MockHeraldClient()
        let store = makeStore(mock)
        let id = UUID()
        store.conversation = Conversation(
            id: id,
            title: "New Chat",
            messages: [Message(id: UUID(), clientMessageID: UUID(), sender: .user, content: "first words")]
        )
        let serverRowID = UUID()
        mock.currentConversation = Conversation(
            id: id,
            title: "New Chat",
            messages: [Message(id: serverRowID, sender: .user, content: "first words")]
        )

        await store.loadConversationInBackground(
            id: id,
            capturedGeneration: 0,
            errorRelay: { _ in }
        )

        print("PROBE2 id=\(store.conversation?.id == id) count=\(store.conversation?.messages.count ?? -1) ids=\(store.conversation?.messages.map { $0.id == serverRowID ? "SERVER" : "local" } ?? [])")
        #expect(store.conversation?.messages.contains(where: { $0.id == serverRowID }) == true,
                "the server's row must render once it arrives")
    }
}
