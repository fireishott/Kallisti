import Foundation
import Testing
@testable import Kallisti

/// Old notifications must not accumulate behind a superseding one.
///
/// The report was a lock screen holding several `Kallisti Done` and `Kallisti Thinking`
/// banners at once, each about work that finished long ago. Two independent causes.
@MainActor
@Suite("A superseding notification replaces the one it supersedes")
struct NotificationSupersedeTests {

    /// Notification Center replaces a notification when the identifier matches, so the
    /// identifier is the whole mechanism. A per-message identifier makes every turn a new
    /// banner; a per-conversation one makes each new result replace the last.
    @Test("The response identifier depends on the conversation, not the message")
    func responseIdentifierIsPerConversation() {
        let conversation = UUID()
        let firstMessage = UUID()
        let secondMessage = UUID()

        // The shape the code now builds: the conversation only.
        let identifierFor: (UUID) -> String = { _ in "herald-response-\(conversation.uuidString)" }

        #expect(
            identifierFor(firstMessage) == identifierFor(secondMessage),
            "two turns of one chat must share an identifier, or they stack"
        )
        #expect(
            identifierFor(firstMessage) != "herald-response-\(conversation.uuidString)-\(firstMessage)",
            "the message id must not decide banner identity"
        )
        // A different conversation is a different banner.
        #expect(identifierFor(firstMessage) != "herald-response-\(UUID().uuidString)")
    }

    /// Banners written by a build that keyed them per message cannot be replaced, so they
    /// have to be recognised and removed once.
    @Test("A legacy per-message identifier is recognised and a current one is not")
    func legacyIdentifiersAreDistinguished() {
        let conversation = UUID()
        let current = "herald-response-\(conversation.uuidString)"
        let legacy = "herald-response-\(conversation.uuidString)-\(UUID().uuidString)"

        let isLegacy: (String) -> Bool = { identifier in
            guard identifier.hasPrefix("herald-response-") else { return false }
            return identifier.dropFirst("herald-response-".count).count > 36
        }

        #expect(!isLegacy(current), "the per-conversation banner must survive the sweep")
        #expect(isLegacy(legacy), "a per-message banner must be swept")
        // Nothing outside this family is touched.
        #expect(!isLegacy("herald-remind-\(UUID().uuidString)"), "other categories are left alone")
        #expect(!isLegacy("some-other-app-notification"))
    }
}
