import Foundation
import Testing
@testable import Kallisti

/// A pairing must survive a network blip at launch.
///
/// The phone kept losing its pair, and the VPN coming up a moment late was the trigger.
/// Rotation retires the refresh token when the daemon answers and returns the replacement
/// in the response; a phone that loses that response holds a dead token and never sees the
/// live one. The next launch gets a 401 and the app used to discard everything.
@MainActor
@Suite("A launch-time blip does not cost the pair")
struct PairingSurvivesBlipTests {

    /// One attempt is not enough. The window this covers is a tunnel still settling, and
    /// a single try reports that as an answer.
    @Test("Launch verification tries more than once")
    func verificationRetries() {
        #expect(
            ErisDaemonStore.verifyAttempts > 1,
            "a single attempt cannot tell a settling tunnel from a rejected pair"
        )
    }

    /// The backoff has to be short: it runs while the screen is waiting, and the case it
    /// covers is seconds, not minutes.
    @Test("The backoff stays short and grows")
    func backoffIsShortAndIncreases() {
        let first = ErisDaemonStore.verifyBackoffMs(0)
        let second = ErisDaemonStore.verifyBackoffMs(1)
        #expect(first > 0)
        #expect(second > first, "a second attempt should wait longer than the first")
        // Three attempts means two waits, not three: the last attempt is not followed by
        // one. Summing every index over-counts by a whole wait.
        let total = (0..<(ErisDaemonStore.verifyAttempts - 1)).reduce(0) {
            $0 + ErisDaemonStore.verifyBackoffMs($1)
        }
        #expect(total <= 3_000, "launch must not appear hung; total wait was \(total)ms")
    }

    /// The distinction that matters: an unauthorized answer is the daemon talking, and
    /// everything else is the link. Only the first is worth believing.
    @Test("Only a 401 is the daemon's answer")
    func only401IsAnAnswer() {
        let unauthorized = ErisError.server(status: 401, code: "token_invalid", message: "nope")
        #expect(unauthorized.isUnauthorized)

        // A transport failure has no status, so it cannot be mistaken for a rejection.
        let transport = ErisError.transport("The network connection was lost.")
        #expect(!transport.isUnauthorized)
        #expect(transport.status == nil)

        // And neither can a 500, which is the provider failing rather than refusing.
        let server = ErisError.server(status: 500, code: "upstream", message: "boom")
        #expect(!server.isUnauthorized)
    }
}
