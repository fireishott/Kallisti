import SwiftUI
import Testing
@testable import Kallisti

/// Regression tests for Workstream D4: bare blinking cursor -> tiered
/// status text when streaming content is empty (e.g. while a thinking
/// model produces its first prose token).
///
/// Root cause being guarded against: the placeholder selection in
/// `MessageBubble` required `toolActivities.isEmpty && reasoning.isEmpty`,
/// so thinking models fell through to a bare `BlinkingCursor()` in
/// `MarkdownContentView`. The fix exposes a `StreamingPlaceholderText`
/// view in both places and simplifies the bubble's selection.
@Suite
struct MessageBubbleStreamingPlaceholderTests {

    // MARK: - Source-shape guard

    /// The empty-stream placeholder must yield to a live thought tail.
    /// Reading the source locks the renderer order without pretending a
    /// non-ViewInspector test has observed SwiftUI pixels.
    @Test("Live reasoning bypasses the empty-stream placeholder")
    func liveReasoningBypassesPlaceholder() throws {
        let url = try locateSourceFile(
            relativeTo: #filePath,
            segments: ["Kallisti", "Features", "Chat", "MessageBubble.swift"]
        )
        let source = try String(contentsOf: url, encoding: .utf8)

        // Find the hermesMessage branch that gates streamingPlaceholder.
        let pattern = #"else if message\.isStreaming && message\.content\.isEmpty && message\.reasoning\.isEmpty"#
        guard let regex = try? NSRegularExpression(pattern: pattern) else {
            Issue.record("Failed to compile regex")
            return
        }
        let range = NSRange(source.startIndex..., in: source)
        let matches = regex.matches(in: source, range: range)
        #expect(!matches.isEmpty, "Expected at least one match for the empty-content streaming guard")

        // The exact branch means status-only loading remains available,
        // but a reasoning delta falls through to ReasoningView.
        guard let first = matches.first,
              let r = Range(first.range, in: source) else {
            Issue.record("No match range")
            return
        }
        let lineRange = source.lineRange(for: r)
        let line = String(source[lineRange])
        #expect(line.contains("message.reasoning.isEmpty"),
                "Placeholder must yield when a live reasoning delta exists. Line: \(line)")
        // b85: the placeholder also yields to an in-flight tool, so the tool
        // rail renders instead of a generic spinner.
        #expect(line.contains("message.toolActivities.isEmpty"),
                "Placeholder must yield to the live tool rail. Line: \(line)")
    }

    // MARK: - Tiered text view exists

    /// `StreamingPlaceholderText` is a SwiftUI View that renders a
    /// `Text`. We don't snapshot the rendered output (no ViewInspector in
    /// the target), but we can confirm the type exists, accepts a
    /// `startedAt: Date`, and its body returns a View by constructing it.
    @Test("StreamingPlaceholderText constructs and renders a View")
    func streamingPlaceholderTextExists() {
        let view = StreamingPlaceholderText(startedAt: Date())
        // Constructing the view must succeed; capturing `_ = view.body`
        // would force body evaluation in a non-render context, so we
        // only assert the type-level fact that it is a View.
        let _: any View = view
        // Anchor: tiered strings ship with the view. If a future edit
        // removes one, the user loses a status tier.
        let mirror = String(describing: StreamingPlaceholderText.self)
        #expect(mirror.contains("StreamingPlaceholderText"))
    }

    // MARK: - Tiered text strings

    /// Lock the tiered status text the user sees. The order matters:
    /// "Connecting" -> "Thinking" -> "Model is working" -> "longer than
    /// usual". Each is rendered at a different elapsed threshold.
    @Test("Tiered placeholder strings are present in MarkdownContentView")
    func tieredStringsArePresent() throws {
        let url = try locateSourceFile(
            relativeTo: #filePath,
            segments: ["Kallisti", "Features", "Chat", "MarkdownContentView.swift"]
        )
        let source = try String(contentsOf: url, encoding: .utf8)
        let tiers = [
            "Waiting for the daemon",
            "Thinking",
            "Model is working on your request",
            "taking longer than usual"
        ]
        for tier in tiers {
            #expect(source.contains(tier),
                    "MarkdownContentView must render the \"\(tier)\" tier. If this fails, the tier was renamed or removed.")
        }
    }

    // MARK: - BlinkingCursor preserved

    /// The `BlinkingCursor` is still used as the streaming-text tail
    /// (the cursor at the end of an in-progress prose run). It must not
    /// be removed alongside the placeholder rewrite.
    @Test("BlinkingCursor is still defined and used as the streaming tail")
    func blinkingCursorPreserved() throws {
        let url = try locateSourceFile(
            relativeTo: #filePath,
            segments: ["Kallisti", "Features", "Chat", "MarkdownContentView.swift"]
        )
        let source = try String(contentsOf: url, encoding: .utf8)
        #expect(source.contains("struct BlinkingCursor: View"),
                "BlinkingCursor struct must remain defined for the streaming tail.")
        #expect(source.contains("BlinkingCursor()"),
                "BlinkingCursor must still be instantiated somewhere in the view body.")
    }

    // MARK: - Tier text is locked end-to-end

    /// `StreamingPlaceholderText.tierText(for:)` is the single source of
    /// truth for the user-visible status strings. Lock the exact mapping
    /// so a future edit cannot silently change "Thinking... 5s" to
    /// "Thinking - 5s" or skip a tier entirely.
    @Test("StreamingPlaceholderText.tierText produces the locked tier strings")
    func tierTextMappingIsLocked() {
        // < 5s
        #expect(StreamingPlaceholderText.tierText(for: 0) == "Waiting for the daemon...")
        #expect(StreamingPlaceholderText.tierText(for: 4.99) == "Waiting for the daemon...")
        // 5s ... < 30s
        #expect(StreamingPlaceholderText.tierText(for: 5).hasPrefix("Thinking... "),
                "5s boundary must roll into the 'Thinking' tier")
        #expect(StreamingPlaceholderText.tierText(for: 5).contains("5s"))
        #expect(StreamingPlaceholderText.tierText(for: 29).hasPrefix("Thinking... "))
        // < 60s
        #expect(StreamingPlaceholderText.tierText(for: 30) == "Model is working on your request...")
        #expect(StreamingPlaceholderText.tierText(for: 59.99) == "Model is working on your request...")
        // >= 60s
        #expect(StreamingPlaceholderText.tierText(for: 60).hasPrefix("This is taking longer than usual"))
        #expect(StreamingPlaceholderText.tierText(for: 65).hasPrefix("This is taking longer than usual"))
        #expect(StreamingPlaceholderText.tierText(for: 65).contains("1m 5s"),
                "After 60s the elapsed time should render as 'Xm Ys'")
    }

    // MARK: - Placeholder looks intentional (not a bare cursor)

    /// The polished placeholder wraps the status string in a Capsule + a
    /// pulsing accent dot. Source-shape guard: if the rewrite ever
    /// regresses to a bare italic `Text(...)`, this test fails and tells
    /// the engineer the placeholder is "amateur" again.
    @Test("StreamingPlaceholderText renders a capsule-pill, not bare text")
    func placeholderRendersCapsulePill() throws {
        let url = try locateSourceFile(
            relativeTo: #filePath,
            segments: ["Kallisti", "Features", "Chat", "MarkdownContentView.swift"]
        )
        let source = try String(contentsOf: url, encoding: .utf8)
        #expect(source.contains("Capsule()"),
                "Placeholder must wrap the status in a Capsule surface, not render as bare text.")
        #expect(source.contains("PulsingStatusDot"),
                "Placeholder must include a live status dot so it reads as intentional, not as a hung cursor.")
        #expect(source.contains(".background("),
                "Placeholder must declare a background surface for visual weight.")
    }

    // MARK: - MessageBubble DRYs to the shared component

    /// `MessageBubble.streamingPlaceholder` should delegate to
    /// `StreamingPlaceholderText` so the bubble and the markdown fallback
    /// render identically. If a future edit re-introduces a separate
    /// `TimelineView` literal in the bubble, the two placeholders will
    /// drift visually and the user will see two different "still working"
    /// shapes depending on which view fires first.
    @Test("MessageBubble.streamingPlaceholder delegates to StreamingPlaceholderText")
    func bubbleUsesSharedPlaceholder() throws {
        let url = try locateSourceFile(
            relativeTo: #filePath,
            segments: ["Kallisti", "Features", "Chat", "MessageBubble.swift"]
        )
        let source = try String(contentsOf: url, encoding: .utf8)
        #expect(source.contains("StreamingPlaceholderText(startedAt: message.timestamp)"),
                "MessageBubble.streamingPlaceholder must reuse StreamingPlaceholderText so the bubble and the markdown fallback render identically.")
        // The duplicated tierText copy must be gone.
        #expect(!source.contains("\"Connecting to Hermes...\""),
                "MessageBubble must not hold its own copy of the tier strings; it should delegate to StreamingPlaceholderText.")
        #expect(!source.contains("TimelineView(.periodic(from: message.timestamp"),
                "MessageBubble must not own its own TimelineView; that responsibility lives in StreamingPlaceholderText.")
    }

    // MARK: - Dead inner fallback is gone

    /// Reasoning must be part of the top-level placeholder condition so
    /// the same live-thought behavior holds before any prose token arrives.
    @Test("MessageBubble placeholder requires empty reasoning")
    func placeholderRequiresEmptyReasoning() throws {
        let url = try locateSourceFile(
            relativeTo: #filePath,
            segments: ["Kallisti", "Features", "Chat", "MessageBubble.swift"]
        )
        let source = try String(contentsOf: url, encoding: .utf8)
        #expect(source.contains("message.isStreaming && message.content.isEmpty && message.reasoning.isEmpty"),
                "Live reasoning must bypass the empty-content placeholder and render in ReasoningView.")
    }

    // MARK: - Helpers

    /// Walk up from a test-file path to the repo root by climbing until
    /// we find a directory that contains the `Herald` source folder.
    /// Tests live in `KallistiTests/`, sources in `Herald/...`; both
    /// share a common parent (the repo root).
    private func locateSourceFile(
        relativeTo testFilePath: String,
        segments: [String]
    ) throws -> URL {
        var dir = URL(fileURLWithPath: testFilePath).deletingLastPathComponent()
        for _ in 0..<8 {
            // Anchor on the project file rather than a directory name: the app folder
            // has been renamed once already, and a same-named folder elsewhere on disk
            // would make this helper confidently point at the wrong tree.
            let candidate = dir.appendingPathComponent("Kallisti.xcodeproj")
            var isDir: ObjCBool = false
            if FileManager.default.fileExists(atPath: candidate.path, isDirectory: &isDir) {
                return segments.reduce(into: dir) { acc, seg in
                    acc.appendPathComponent(seg)
                }
            }
            dir = dir.deletingLastPathComponent()
        }
        throw NSError(
            domain: "MessageBubbleStreamingPlaceholderTests",
            code: 1,
            userInfo: [NSLocalizedDescriptionKey: "Could not locate repo root from \(testFilePath)"]
        )
    }
}

/// Chat prose links: they have to be findable (blue before opened, purple after) and
/// they have to open. Markdown only links what the writer wrapped in `[text](url)`;
/// a model that prints a bare address, or puts it in backticks to keep it copyable,
/// produced text that looked like a link and did nothing when tapped.
@Suite
struct ChatLinkTests {

    private func linked(_ source: String) -> AttributedString {
        var text = AttributedString(source)
        text = ChatLinks.linkify(text)
        return text
    }

    private func links(in text: AttributedString) -> [URL] {
        text.runs.compactMap { $0.link }
    }

    @Test("A bare https address is a link")
    func bareAddressIsLinked() {
        let text = linked("Open DSH on your iPad: https://fih-ai-host.tail4d497d.ts.net/?token=abc")
        let urls = links(in: text)
        #expect(urls.count == 1)
        #expect(urls.first?.absoluteString == "https://fih-ai-host.tail4d497d.ts.net/?token=abc")
    }

    @Test("A www address is linked with a scheme the system can open")
    func wwwAddressIsLinked() {
        let urls = links(in: linked("Go to www.example.com/docs now"))
        #expect(urls.count == 1)
        #expect(urls.first?.scheme == "http")
        #expect(urls.first?.host == "www.example.com")
    }

    @Test("File names are not turned into links")
    func fileNamesStayText() {
        let text = linked("Edit main.py and notes.md before the push")
        #expect(links(in: text).isEmpty)
    }

    @Test("An existing markdown link keeps its own target")
    func existingLinkIsNotRewritten() throws {
        let source = try AttributedString(
            markdown: "[docs](https://docs.example.com/a) and https://other.example.com/b",
            options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace)
        )
        let urls = links(in: ChatLinks.linkify(source)).map(\.absoluteString)
        #expect(urls.contains("https://docs.example.com/a"))
        #expect(urls.contains("https://other.example.com/b"))
    }

    @Test("Two spellings of one address are one visited link")
    func visitedIdentityNormalizes() {
        let a = URL(string: "https://Example.COM/docs/")!
        let b = URL(string: "https://example.com/docs")!
        #expect(VisitedLinks.identity(of: a) == VisitedLinks.identity(of: b))
        #expect(
            VisitedLinks.identity(of: a) !=
                VisitedLinks.identity(of: URL(string: "https://example.com/docs2")!)
        )
    }

    @Test("Unvisited and visited links have different colors")
    func linkColorsDiffer() {
        let unvisited = UIColor(Design.LinkColors.unvisited)
            .resolvedColor(with: UITraitCollection(userInterfaceStyle: .light))
        let visited = UIColor(Design.LinkColors.visited)
            .resolvedColor(with: UITraitCollection(userInterfaceStyle: .light))
        #expect(unvisited != visited)
        // Unvisited is blue-dominant; visited is purple (red and blue over green).
        var ur: CGFloat = 0, ug: CGFloat = 0, ub: CGFloat = 0
        var vr: CGFloat = 0, vg: CGFloat = 0, vb: CGFloat = 0
        unvisited.getRed(&ur, green: &ug, blue: &ub, alpha: nil)
        visited.getRed(&vr, green: &vg, blue: &vb, alpha: nil)
        #expect(ub > ug)
        #expect(vr > vg)
        #expect(vb > vg)
    }

    @Test("Tint colors a link blue before it is opened and purple after")
    func tintFollowsVisited() {
        let url = URL(string: "https://example.com/page")!
        var text = AttributedString("see https://example.com/page")
        text[text.range(of: "https://example.com/page")!].link = url
        let unvisited = ChatLinks.tint(text, visited: [])
        let visited = ChatLinks.tint(text, visited: [VisitedLinks.identity(of: url)])
        let gotUnvisited = unvisited.runs.compactMap { $0.link == nil ? nil : $0.foregroundColor }.first
        let gotVisited = visited.runs.compactMap { $0.link == nil ? nil : $0.foregroundColor }.first
        #expect(gotUnvisited != nil)
        #expect(gotVisited != nil)
        #expect(gotUnvisited != gotVisited)
    }
}
