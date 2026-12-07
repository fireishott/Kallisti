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
