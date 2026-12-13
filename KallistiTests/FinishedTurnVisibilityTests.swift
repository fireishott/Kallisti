import Foundation
import Testing
@testable import Kallisti

/// A turn that finished on the daemon has to be visible.
///
/// The shape it takes: the daemon writes the answer and marks the row complete,
/// and the app keeps showing an empty bubble. The operator's report was "it showed
/// no response after multiple refreshing" - and the refreshing is the part that
/// matters, because a refresh is exactly what should have recovered it.
///
/// Two faults, both invisible until the app and the daemon disagreed about one
/// turn:
///
/// The refresh skipped the message merge entirely, because the app's own live
/// placeholder - a row the daemon had not been told about - made the daemon look
/// permanently behind. "Behind" was a raw count comparison, so the app's own row
/// counted against the daemon forever, and no number of refreshes would change it.
///
/// And the merge could not match the placeholder to the daemon's finished row,
/// because the match needs the job id and the job id comes from the ack. An ack
/// that never arrived left the placeholder without one.
@MainActor
@Suite("A finished turn is visible")
struct FinishedTurnVisibilityTests {

    private func makeMsg(
        _ id: UUID,
        _ sender: MessageSender,
        _ content: String,
        jobID: UUID? = nil,
        isStreaming: Bool = false,
        status: MessageStatus = .sent,
        serverState: String? = nil
    ) -> Message {
        var message = Message(
            id: id,
            sender: sender,
            content: content,
            jobID: jobID,
            status: status,
            serverState: serverState
        )
        message.isStreaming = isStreaming
        return message
    }

    private func merge(local: [Message], refreshed: [Message]) -> [Message] {
        let localConv = Conversation(id: UUID(), title: "Test", messages: local)
        let refreshedConv = Conversation(id: localConv.id, title: "Test", messages: refreshed)
        let store = ChatStore(heraldClient: MockHeraldClient(), persistence: MockPersistence())
        return store.mergeConversationMetadata(from: localConv, into: refreshedConv)?.messages ?? []
    }

    /// The daemon's own live rows are not rows the daemon owes.
    ///
    /// Counting them as missing made the daemon look permanently behind, and the
    /// refresh then skipped the merge - so a turn that had finished kept showing
    /// an empty bubble for as long as the app kept the placeholder.
    @Test("The app's own live rows do not make the daemon look behind")
    func liveRowsAreNotRowsTheDaemonOwes() {
        // The daemon has two rows; the screen has three, because the app is
        // holding a live placeholder the daemon does not know about.
        #expect(ChatStore.serverIsBehind(serverRows: 2, screenRows: 3))
        #expect(!ChatStore.serverIsBehind(serverRows: 2, screenRows: 3, inFlightRows: 1))

        // With the live row accounted for, the daemon is caught up.
        #expect(!ChatStore.serverIsBehind(serverRows: 2, screenRows: 3, inFlightRows: 1))

        // A daemon that really is behind is still behind.
        #expect(ChatStore.serverIsBehind(serverRows: 1, screenRows: 3, inFlightRows: 1))
    }

    /// A placeholder that never learned its job id still belongs to the daemon's row.
    ///
    /// The job id comes from the ack, and an ack that never arrived leaves the
    /// placeholder without one - so the job-id match finds nothing and the daemon's
    /// finished answer sits in the transcript while the app shows an empty bubble.
    @Test("A placeholder with no job id takes the daemon's finished answer")
    func anUnjobbedPlaceholderTakesTheFinishedAnswer() {
        let placeholder = UUID()
        let serverRow = UUID()

        let local = [
            makeMsg(UUID(), .user, "look at dispatcharr"),
            makeMsg(placeholder, .herald, "", isStreaming: true, status: .sending)
        ]
        let refreshed = [
            makeMsg(UUID(), .user, "look at dispatcharr"),
            makeMsg(
                serverRow,
                .herald,
                "The stream was up and the picture was fine.",
                serverState: "complete"
            )
        ]

        let merged = merge(local: local, refreshed: refreshed)
        let answer = merged.first { $0.sender == .herald }
        #expect(answer?.content == "The stream was up and the picture was fine.")
        #expect(answer?.isStreaming == false, "a finished row must not keep the app's streaming state")
    }

    /// A row that arrives mid-turn keeps the placeholder's thinking state.
    ///
    /// The daemon writes the answer row at turn start, so a refresh during the turn
    /// can return the same reply under the server's id. The stream still targets the
    /// placeholder, and a row that lost its thinking state froze on its first words.
    @Test("A row that arrives mid-turn keeps the placeholder's thinking state")
    func aMidTurnRowKeepsTheThinkingState() {
        let placeholder = UUID()
        let job = UUID()

        let local = [
            makeMsg(placeholder, .herald, "I'll dig", jobID: job, isStreaming: true)
        ]
        let refreshed = [
            makeMsg(UUID(), .herald, "I'll dig", jobID: job)
        ]

        let merged = merge(local: local, refreshed: refreshed)
        #expect(merged.first?.isStreaming == true, "the row lost its thinking state")
        #expect(merged.first?.id == placeholder, "the stream's target id was replaced")
    }

    /// A placeholder with a job id still matches the way it always did.
    @Test("A placeholder with a job id still matches by job id")
    func aJobbedPlaceholderStillMatches() {
        let placeholder = UUID()
        let job = UUID()

        let local = [
            makeMsg(UUID(), .user, "look at dispatcharr"),
            makeMsg(placeholder, .herald, "", jobID: job, isStreaming: true, status: .sending)
        ]
        let refreshed = [
            makeMsg(UUID(), .user, "look at dispatcharr"),
            makeMsg(UUID(), .herald, "The stream was up.", jobID: job)
        ]

        let merged = merge(local: local, refreshed: refreshed)
        let answer = merged.first { $0.sender == .herald }
        #expect(answer?.content == "The stream was up.")
    }
}
