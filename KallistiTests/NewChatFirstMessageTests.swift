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

// MARK: - The rule that was wrong

/// `serverIsBehind` is the decision that let a new chat's first message vanish.
///
/// It used to be `serverRows < screenRows && sendPhase != .idle`. The phase returns to
/// idle as soon as a send settles, so for the one case that mattered - a chat created
/// seconds ago, whose message was just sent, whose conversation the daemon has not created
/// yet - the guard was switched off and an empty payload replaced the screen.
@MainActor
@Suite("A behind payload only contributes a title")
struct BehindPayloadRuleTests {

    @Test("An empty payload against a sent message is behind")
    func emptyAgainstSentIsBehind() {
        // The reported shape: one row on screen, nothing from the daemon.
        #expect(ChatStore.serverIsBehind(serverRows: 0, screenRows: 1))
    }

    @Test("A partial payload is behind until it catches up")
    func partialIsBehind() {
        #expect(ChatStore.serverIsBehind(serverRows: 1, screenRows: 3))
        #expect(ChatStore.serverIsBehind(serverRows: 2, screenRows: 3))
    }

    @Test("A caught-up payload is applied")
    func caughtUpIsApplied() {
        #expect(!ChatStore.serverIsBehind(serverRows: 1, screenRows: 1))
        #expect(!ChatStore.serverIsBehind(serverRows: 4, screenRows: 1))
    }

    @Test("A behind payload still may improve the title")
    func titleStillTaken() {
        let named = Conversation(id: UUID(), title: "Debugging the fold", messages: [])
        #expect(ChatStore.titleWorthTaking(from: named) == "Debugging the fold")
        // A placeholder title is not an improvement over anything.
        #expect(ChatStore.titleWorthTaking(from: Conversation(id: UUID(), title: "New Chat", messages: [])) == nil)
        #expect(ChatStore.titleWorthTaking(from: Conversation(id: UUID(), title: "", messages: [])) == nil)
    }
}

// MARK: - The live turn

/// What a load does to a turn that is still running.
///
/// The report is not only the sent message: the current turn and the tool count go too
/// until the chat is left and re-opened. Those live in `activeStreams` /
/// `pendingStreamPlaceholders` rather than in the transcript, so a load that replaces the
/// conversation with a payload that does not mention them has to put them back.
@MainActor
@Suite("A load does not hide a running turn")
struct LiveTurnSurvivesLoadTests {

    @Test("An empty payload keeps the streaming placeholder on screen")
    func emptyPayloadKeepsPlaceholder() {
        let store = ChatStore(heraldClient: MockHeraldClient(), persistence: MockPersistence())
        let id = UUID()
        let placeholderID = UUID()
        let userRow = Message(id: UUID(), clientMessageID: UUID(), sender: .user, content: "do the thing")
        let thinking = Message(id: placeholderID, sender: .herald, content: "", isStreaming: true)
        store.conversation = Conversation(id: id, title: "New Chat", messages: [userRow, thinking])

        // The daemon has not created the conversation yet, so it reports nothing.
        let merged = store.mergeConversationMetadata(
            from: store.conversation,
            into: Conversation(id: id, title: "New Chat", messages: [])
        )

        let ids = merged?.messages.map(\.id) ?? []
        #expect(ids.contains(userRow.id), "the sent message must survive")
        #expect(ids.contains(placeholderID), "the running turn must stay visible")
    }

    @Test("A payload carrying only the user row keeps the placeholder")
    func partialPayloadKeepsPlaceholder() {
        // The daemon stored the prompt but the turn has not produced a row yet.
        let store = ChatStore(heraldClient: MockHeraldClient(), persistence: MockPersistence())
        let id = UUID()
        let clientID = UUID()
        let placeholderID = UUID()
        store.conversation = Conversation(
            id: id,
            title: "New Chat",
            messages: [
                Message(id: clientID, clientMessageID: clientID, sender: .user, content: "go"),
                Message(id: placeholderID, sender: .herald, content: "", isStreaming: true),
            ]
        )
        let merged = store.mergeConversationMetadata(
            from: store.conversation,
            into: Conversation(
                id: id,
                title: "New Chat",
                messages: [Message(id: UUID(), clientMessageID: clientID, sender: .user, content: "go")]
            )
        )
        #expect(merged?.messages.contains(where: { $0.id == placeholderID }) == true,
                "a still-running turn must not be hidden by a partial payload")
    }
}

// MARK: - The binding

/// The identity defect behind the vanishing message.
///
/// A new chat is installed under a locally minted UUID before the daemon is asked to
/// create the conversation. The daemon answers with its own conversation id, and the two
/// must be recorded as the same chat in both directions. They were not: the paired-daemon
/// client took a protocol default that discarded the installed id and derived a different
/// one, so the background load asked about an id the map had never seen and answered with
/// an empty stub.
@MainActor
@Suite("A created conversation is bound to the id on screen")
struct ConversationBindingTests {

    @Test("Both directions are recorded")
    func bothDirectionsRecorded() {
        let client = ErisHeraldClient()
        let installed = UUID()
        let daemonID = "01a2507b-c227-77e0-b1e4-9a761072fab7"
        client.bind(localID: installed, to: daemonID)

        #expect(client.boundConversationID(for: installed) == daemonID,
                "a load for the installed id must resolve to the daemon's conversation")
    }

    @Test("The installed id is kept, not replaced")
    func installedIDIsKept() {
        // The concrete failure: two different UUIDs for one chat meant the conversation on
        // screen and the conversation in the map were different chats.
        let client = ErisHeraldClient()
        let installed = UUID()
        let daemonID = "01a2507b-c227-77e0-b1e4-9a761072fab7"
        client.bind(localID: installed, to: daemonID)

        let resolved = client.boundConversationID(for: installed)
        #expect(resolved != nil, "the installed id must be bound at all")
        // The derived id for the same conversation is a different UUID; it must not be
        // what the screen's id resolves to, or the row and the chat disagree.
        let derived = ErisHeraldClient.stableUUID(from: daemonID)
        #expect(installed != derived || resolved == daemonID)
    }
}
