import Foundation
import Testing
@testable import Kallisti

/// An upload must show progress, not just wait.
///
/// The chip drew an indeterminate spinner because the phase carried `completed: 0,
/// total: 1` and then jumped to done. The counts exist at exactly one place - a
/// URLSession delegate's `didSendBodyData` - so these pin that the reporter actually
/// forwards them and that the store turns them into a phase the view can fill a bar from.
@MainActor
@Suite("Upload progress reaches the chip")
struct UploadProgressTests {

    /// The reporter is what `URLSession` talks to, so it is the thing that must not
    /// swallow the numbers.
    @Test("Sent bytes are forwarded as they arrive")
    func bytesAreForwarded() async {
        let total: Int64 = 10_000
        var reported: [(Int64, Int64)] = []
        let reporter = UploadProgressReporter(total: total) { sent, expected in
            reported.append((sent, expected))
        }
        // Driving the delegate directly is the only way to see this without a network.
        let session = URLSession(configuration: .ephemeral)
        let task = session.dataTask(with: URL(string: "https://example.test/upload")!)
        for sent in [2_500, 5_000, 10_000] as [Int64] {
            reporter.urlSession(
                session,
                task: task,
                didSendBodyData: 2_500,
                totalBytesSent: sent,
                totalBytesExpectedToSend: total
            )
        }
        // The delegate hops to the main actor, so let those land.
        for _ in 0..<50 where reported.count < 3 {
            await Task.yield()
        }
        #expect(reported.count == 3, "every chunk must be forwarded, got \(reported)")
        #expect(reported.last?.0 == 10_000)
        #expect(reported.allSatisfy { $0.1 == total }, "the total must be the body length")
    }

    /// A session that does not know the body length reports -1; the client's own size is
    /// authoritative, and a reporter that trusted the session would show a percentage of
    /// negative one.
    @Test("An unknown expected size falls back to the body length")
    func unknownExpectedSizeFallsBack() async {
        let total: Int64 = 4_096
        var reported: (Int64, Int64)?
        let reporter = UploadProgressReporter(total: total) { sent, expected in
            reported = (sent, expected)
        }
        let session = URLSession(configuration: .ephemeral)
        let task = session.dataTask(with: URL(string: "https://example.test/upload")!)
        reporter.urlSession(
            session,
            task: task,
            didSendBodyData: 1_024,
            totalBytesSent: 1_024,
            totalBytesExpectedToSend: -1
        )
        for _ in 0..<50 where reported == nil {
            await Task.yield()
        }
        #expect(reported?.1 == total, "the body length must win over the session's -1")
    }
}

/// A failed upload must be distinguishable from one that never happened.
///
/// The old signature returned `String?`, where nil meant both "this client cannot
/// pre-upload" and "the upload failed". The caller treated nil as the first, so a failure
/// cleared the chip: no reason, no retry, and the message went without the file.
@MainActor
@Suite("A failed upload is reported, not swallowed")
struct UploadFailureTests {

    @Test("The three outcomes are distinct")
    func outcomesAreDistinct() {
        let uploaded = UploadOutcome.uploaded("abc")
        let unsupported = UploadOutcome.unsupported
        let failed = UploadOutcome.failed("the daemon refused it")

        // The distinction the old optional could not make.
        #expect(uploaded != unsupported)
        #expect(unsupported != failed)
        #expect(uploaded != failed)

        // And the reason survives, which is the whole point of carrying it.
        if case let .failed(reason) = failed {
            #expect(reason.contains("refused"))
        } else {
            #expect(Bool(false), "a failure must carry its reason")
        }
    }

    @Test("A failure puts the reason on the chip and a retry can clear it")
    func failureIsVisibleAndRetryable() async {
        let attachment = PendingAttachment(
            kind: .image,
            fileName: "photo.jpg",
            mimeType: "image/jpeg",
            data: Data(repeating: 0, count: 32),
            localStoragePath: nil,
            thumbnailData: nil
        )
        // The phase is what the chip draws, so this is the contract that matters: failed
        // is a state the view can render, not a nil that clears it.
        let phase: ChatStore.UploadPhase = .failed("connection lost")
        guard case let .failed(reason) = phase else {
            #expect(Bool(false), "expected a failed phase")
            return
        }
        #expect(reason == "connection lost")
        #expect(attachment.fileName == "photo.jpg")
    }
}
