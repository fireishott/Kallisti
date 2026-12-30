import AVKit
import Observation
import Photos
import SwiftUI
import UIKit

// MARK: - Link colors

extension Design {
    /// Colors for a link in chat prose.
    ///
    /// A link in a message used to be indistinguishable from the words around it, so
    /// nobody could tell that a thing could be tapped. Blue says "not opened yet" and
    /// purple says "you have been here", the convention every browser teaches.
    ///
    /// Both resolve against the system appearance because a link has to stay readable on
    /// the near-black ground and on the light one; a single mid-tone fails one of them.
    enum LinkColors {
        static let unvisited = Color(uiColor: UIColor { traits in
            traits.userInterfaceStyle == .dark
                ? UIColor(red: 0.36, green: 0.65, blue: 1.00, alpha: 1)
                : UIColor(red: 0.00, green: 0.33, blue: 0.80, alpha: 1)
        })
        static let visited = Color(uiColor: UIColor { traits in
            traits.userInterfaceStyle == .dark
                ? UIColor(red: 0.72, green: 0.52, blue: 0.96, alpha: 1)
                : UIColor(red: 0.42, green: 0.20, blue: 0.67, alpha: 1)
        })
    }
}

// MARK: - Visited links

/// The links this phone has opened from a chat.
///
/// Kept on the device and across launches, because a "visited" color that reset each
/// time the app started would only tell the operator about the last few minutes.
/// Bounded: the newest links win, so a long-lived install cannot grow this forever.
@MainActor
@Observable
final class VisitedLinks {
    static let shared = VisitedLinks()

    private static let key = "kallisti.visitedLinks"
    private static let limit = 500

    private(set) var urls: Set<String>
    private var order: [String]

    private let defaults: UserDefaults

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
        let stored = defaults.stringArray(forKey: Self.key) ?? []
        order = stored
        urls = Set(stored)
    }

    func contains(_ url: URL) -> Bool {
        urls.contains(Self.identity(of: url))
    }

    func mark(_ url: URL) {
        let id = Self.identity(of: url)
        guard !urls.contains(id) else { return }
        urls.insert(id)
        order.append(id)
        if order.count > Self.limit {
            let dropped = order.prefix(order.count - Self.limit)
            order.removeFirst(dropped.count)
            urls.subtract(dropped)
        }
        defaults.set(order, forKey: Self.key)
    }

    /// Two spellings of one address are one link: a trailing slash or a different
    /// letter case in the host must not leave a visited link looking unvisited.
    nonisolated static func identity(of url: URL) -> String {
        var text = url.absoluteString
        if text.hasSuffix("/") { text.removeLast() }
        guard let comps = URLComponents(string: text), let host = comps.host else { return text }
        var normalized = comps
        normalized.host = host.lowercased()
        normalized.scheme = comps.scheme?.lowercased()
        return normalized.string ?? text
    }
}

// MARK: - Finding and coloring links

/// Makes the links in chat prose findable and tappable.
///
/// Markdown only links what the writer wrapped in `[text](url)`. A model that prints a
/// bare address, or puts it in backticks so it is easy to copy, produces text that looks
/// like a link and does nothing when tapped. The address is the thing the operator
/// asked for, so it has to open.
enum ChatLinks {

    /// Adds a link to every web address in `input` that is not already one.
    ///
    /// Only text that is written as an address counts: `https://...`, `http://...` or
    /// `www....`. The detector would also treat `main.py` or `notes.md` as a link, since
    /// `.py` and `.md` are country domains, and a chat full of file names must not turn
    /// into a chat full of links.
    static func linkify(_ input: AttributedString) -> AttributedString {
        let plain = String(input.characters)
        guard plain.contains("://") || plain.localizedCaseInsensitiveContains("www."),
              let detector = try? NSDataDetector(
                  types: NSTextCheckingResult.CheckingType.link.rawValue
              )
        else { return input }

        var output = input
        let whole = NSRange(plain.startIndex..<plain.endIndex, in: plain)
        for match in detector.matches(in: plain, options: [], range: whole) {
            guard let range = Range(match.range, in: plain), let url = match.url else { continue }
            let written = plain[range].lowercased()
            guard written.hasPrefix("http://") || written.hasPrefix("https://") || written.hasPrefix("www."),
                  let scheme = url.scheme?.lowercased(), scheme == "http" || scheme == "https",
                  let lower = AttributedString.Index(range.lowerBound, within: output),
                  let upper = AttributedString.Index(range.upperBound, within: output)
            else { continue }
            let span = lower..<upper
            // A link the writer already made keeps its own target.
            if output[span].runs.contains(where: { $0.link != nil }) { continue }
            output[span].link = url
        }
        return output
    }

    static func hasLinks(_ text: AttributedString) -> Bool {
        text.runs.contains { $0.link != nil }
    }

    /// Colors every link: blue until it has been opened, purple after, and underlined
    /// either way so it reads as a link without relying on color alone.
    static func tint(_ input: AttributedString, visited: Set<String>) -> AttributedString {
        var output = input
        let spans = input.runs.compactMap { run -> (Range<AttributedString.Index>, URL)? in
            guard let url = run.link else { return nil }
            return (run.range, url)
        }
        for (range, url) in spans {
            let seen = visited.contains(VisitedLinks.identity(of: url))
            output[range].foregroundColor = seen ? Design.LinkColors.visited : Design.LinkColors.unvisited
            output[range].underlineStyle = .single
        }
        return output
    }
}

/// Renders message content with inline markdown formatting, fenced code blocks,
/// inline images, thinking blocks, tool calls, and tables.
/// Images from markdown (`![alt](url)`) are rendered as tappable async-loaded
/// previews that open in a fullscreen viewer.
struct MarkdownContentView: View {
    let content: String
    let isStreaming: Bool
    var showCursor: Bool = false
    var showReasoning: Bool = true
    var hasStreamedReasoning: Bool = false
    var toolActivities: [ToolActivity] = []
    /// Timestamp the bubble started streaming. Drives the tiered status text
    /// rendered when content is empty but we are still streaming (e.g. while
    /// a thinking model produces its first prose token). Defaults to "now"
    /// so existing call sites keep working.
    var startedAt: Date = Date()
    /// Text color for prose. Defaults to the theme foreground; MessageBubble
    /// passes the user-chosen chat text color so the picker actually applies
    /// (a hard-coded foreground here was overriding the bubble's style).
    var textColor: Color = Design.Colors.foreground

    @State private var fullscreenImage: MarkdownSegment?
    @State private var cachedSegments: [MarkdownSegment] = []
    @State private var cachedContent: String = ""
    @State private var cachedStreaming: Bool = false

    /// Parse markdown at most once per content change. SwiftUI re-evaluates
    /// `body` any time an ancestor invalidates; without this cache the parser
    /// (line split + regex scan + AttributedString coercion) runs even when
    /// `content` hasn't changed, which dominated streaming CPU.
    private func currentSegments() -> [MarkdownSegment] {
        if cachedContent == content && cachedStreaming == isStreaming {
            return cachedSegments
        }
        return parseMarkdownSegments(content, isStreaming: isStreaming, toolActivities: toolActivities)
    }

    var body: some View {
        let segments = currentSegments()

        if segments.isEmpty && showCursor {
            StreamingPlaceholderText(startedAt: startedAt)
        } else {
            VStack(alignment: .leading, spacing: Design.Spacing.xs) {
                ForEach(Array(segments.enumerated()), id: \.element.id) { index, segment in
                    switch segment {
                    case .prose(_, let text):
                        proseView(text, isLast: index == segments.count - 1)
                    case .codeBlock(_, let language, let code):
                        CodeBlockView(language: language, code: code)
                    case .image(_, let url, let altText):
                        inlineImageView(url: url, altText: altText, segment: segment)
                    case .video(_, let url, let altText):
                        inlineVideoView(url: url, altText: altText)
                    case .thinking(_, let thinkContent):
                        if showReasoning {
                            ThinkingBlockView(content: thinkContent, isStreaming: isStreaming)
                        }
                    case .toolCall(_, let name, let args, let result):
                        ToolCallBubbleView(name: name, args: args, result: result)
                    case .table(_, let rows):
                        TableBlockView(rows: rows)
                    }
                }
            }
            // Opening a link is what turns it purple. The system still opens it; this
            // only notes that it was opened.
            .environment(\.openURL, OpenURLAction { url in
                Task { @MainActor in VisitedLinks.shared.mark(url) }
                return .systemAction
            })
            .fullScreenCover(item: $fullscreenImage) { segment in
                if case .image(_, let url, let altText) = segment {
                    ImageViewerScreen(url: url, altText: altText)
                }
            }
            .onChange(of: content, initial: true) { _, _ in
                updateCache(segments)
            }
            .onChange(of: isStreaming) { _, _ in
                updateCache(segments)
            }
        }
    }

    private func updateCache(_ segments: [MarkdownSegment]) {
        guard cachedContent != content || cachedStreaming != isStreaming else { return }
        cachedSegments = segments
        cachedContent = content
        cachedStreaming = isStreaming
    }

    @ViewBuilder
    private func proseView(_ text: String, isLast: Bool) -> some View {
        if showCursor && isLast {
            HStack(alignment: .lastTextBaseline, spacing: 0) {
                formattedText(text)
                BlinkingCursor()
            }
        } else {
            formattedText(text)
        }
    }

    /// Inline markdown, parsed once per string.
    ///
    /// Build 287: this used to construct `AttributedString(markdown:)` on EVERY
    /// body evaluation. The watchdog report for the outside-to-inside fold names
    /// exactly that work in its faulting stack -
    ///
    ///   _StringGuts.prepareForAppendInPlace -> _StringGuts.append
    ///     -> SwiftUI -> SwiftUICore -> AttributeGraph::UpdateStack::update
    ///
    /// - with 40.88s of CPU against a 5s allowance. `AttributedString(markdown:)`
    /// is a full parse plus string building; doing it per prose segment, per
    /// bubble, per layout pass, is what exhausts the budget. `static` storage
    /// keyed by the source string means a fold re-layout costs a dictionary
    /// lookup instead.
    /// One prose string, parsed. `hasLinks` is decided once here so a bubble with no
    /// link never pays to look for one again on a re-layout.
    private struct InlineText {
        let text: AttributedString
        let hasLinks: Bool
    }

    @MainActor private static var inlineCache: [String: InlineText] = [:]

    /// Links are colored here, at render time, and not in the cache: whether a link is
    /// blue or purple depends on what has been opened since the string was parsed.
    private var visitedLinks: VisitedLinks { VisitedLinks.shared }

    private func formattedText(_ text: String) -> Text {
        let inline: InlineText
        if let cached = Self.inlineCache[text] {
            inline = cached
        } else if let parsed = try? AttributedString(
            markdown: text,
            options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace)
        ) {
            // A bare address, or one in backticks, is not a markdown link and would not
            // open. Linkify before caching so the detector runs once per string.
            let linked = ChatLinks.linkify(parsed)
            let built = InlineText(text: linked, hasLinks: ChatLinks.hasLinks(linked))
            // Bounded so a long session cannot grow this without limit; the
            // visible transcript is far smaller than the cap.
            if Self.inlineCache.count > 512 { Self.inlineCache.removeAll(keepingCapacity: true) }
            Self.inlineCache[text] = built
            inline = built
        } else {
            return Text(text)
                .font(Design.Typography.body)
                .foregroundColor(textColor)
        }
        let shown = inline.hasLinks
            ? ChatLinks.tint(inline.text, visited: visitedLinks.urls)
            : inline.text
        return Text(shown)
            .font(Design.Typography.body)
            .foregroundColor(textColor)
    }

    // MARK: - Inline Image

    private func inlineImageView(url: URL, altText: String, segment: MarkdownSegment) -> some View {
        Button {
            fullscreenImage = segment
        } label: {
            AuthenticatedAsyncImage(url: url) { phase in
                switch phase {
                case .success(let image):
                    image
                        .resizable()
                        .aspectRatio(contentMode: .fit)
                        .frame(maxWidth: 260, maxHeight: 200)
                        .clipShape(RoundedRectangle(cornerRadius: Design.CornerRadius.md))

                case .failure:
                    HStack(spacing: Design.Spacing.xxs) {
                        Image(systemName: "photo.badge.exclamationmark")
                            .font(.caption)
                        Text(altText.isEmpty ? "Image failed to load" : altText)
                            .font(Design.Typography.caption)
                    }
                    .foregroundStyle(Design.Colors.secondaryForeground)
                    .padding(Design.Spacing.sm)
                    .background(Design.Colors.surface)
                    .clipShape(RoundedRectangle(cornerRadius: Design.CornerRadius.md))

                case .empty:
                    RoundedRectangle(cornerRadius: Design.CornerRadius.md)
                        .fill(Design.Colors.surface)
                        .frame(width: 200, height: 140)
                        .overlay {
                            ProgressView()
                                .tint(Design.Colors.secondaryForeground)
                        }

                @unknown default:
                    EmptyView()
                }
            }
        }
        .buttonStyle(.plain)
    }

    // MARK: - Inline Video

    @ViewBuilder
    private func inlineVideoView(url: URL, altText: String) -> some View {
        let isYouTube = url.host?.contains("youtube") == true
            || url.host?.contains("youtu.be") == true
            || url.host?.contains("vimeo") == true
        if isYouTube {
            Link(destination: url) {
                HStack(spacing: Design.Spacing.sm) {
                    Image(systemName: "play.rectangle.fill")
                        .font(.system(size: 28))
                        .foregroundStyle(Design.Brand.accent)
                    VStack(alignment: .leading) {
                        Text(altText.isEmpty ? "Watch Video" : altText)
                            .font(Design.Typography.callout)
                            .foregroundStyle(Design.Colors.foreground)
                        Text(url.host ?? "Video")
                            .font(Design.Typography.caption)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    }
                }
                .padding(Design.Spacing.sm)
                .background(Design.Colors.surface)
                .clipShape(RoundedRectangle(cornerRadius: Design.CornerRadius.md))
                .overlay(RoundedRectangle(cornerRadius: Design.CornerRadius.md).stroke(Design.Colors.border, lineWidth: 1))
            }
            .buttonStyle(.plain)
        } else {
            VideoPlayerView(url: url)
                .frame(maxWidth: 300, maxHeight: 200)
                .clipShape(RoundedRectangle(cornerRadius: Design.CornerRadius.md))
        }
    }
}

// MARK: - Fullscreen Image Viewer

struct ImageViewerScreen: View {
    let url: URL
    let altText: String

    @Environment(\.dismiss) private var dismiss
    @Environment(AttachmentService.self) private var attachmentService
    @State private var savedToPhotos = false
    // Build 78.6: pinch-to-zoom with pan and double-tap, mirroring the
    // attachment full-screen viewer so inline images behave the same.
    @State private var scale: CGFloat = 1
    @State private var lastScale: CGFloat = 1
    @State private var offset: CGSize = .zero
    @State private var lastOffset: CGSize = .zero

    var body: some View {
        ZStack {
            Color.black.ignoresSafeArea()

            AuthenticatedAsyncImage(url: url) { phase in
                switch phase {
                case .success(let image):
                    image
                        .resizable()
                        .aspectRatio(contentMode: .fit)
                        .scaleEffect(scale)
                        .offset(offset)
                        .gesture(
                            MagnificationGesture()
                                .onChanged { value in scale = min(max(lastScale * value, 1), 5) }
                                .onEnded { _ in
                                    lastScale = scale
                                    if scale <= 1 {
                                        withAnimation(.spring) { offset = .zero; lastOffset = .zero }
                                    }
                                }
                        )
                        .simultaneousGesture(
                            DragGesture()
                                .onChanged { value in
                                    guard scale > 1 else { return }
                                    offset = CGSize(width: lastOffset.width + value.translation.width,
                                                    height: lastOffset.height + value.translation.height)
                                }
                                .onEnded { _ in lastOffset = offset }
                        )
                        .onTapGesture(count: 2) {
                            withAnimation(.spring) {
                                if scale > 1 { scale = 1; lastScale = 1; offset = .zero; lastOffset = .zero }
                                else { scale = 2.5; lastScale = 2.5 }
                            }
                        }
                        .ignoresSafeArea()

                case .failure:
                    VStack(spacing: Design.Spacing.md) {
                        Image(systemName: "exclamationmark.triangle")
                            .font(.largeTitle)
                            .foregroundStyle(.secondary)
                        Text("Failed to load image")
                            .foregroundStyle(.secondary)
                    }

                case .empty:
                    ProgressView()
                        .tint(.white)
                        .scaleEffect(1.5)

                @unknown default:
                    EmptyView()
                }
            }
        }
        .overlay(alignment: .topTrailing) {
            Button { dismiss() } label: {
                Image(systemName: "xmark")
                    .font(.system(size: 16, weight: .bold))
                    .foregroundStyle(.white)
                    .frame(width: 36, height: 36)
                    .background(.ultraThinMaterial)
                    .clipShape(Circle())
            }
            .padding()
        }
        .overlay(alignment: .bottom) {
            HStack(spacing: Design.Spacing.lg) {
                // Download to Photos
                Button {
                    downloadToPhotos()
                } label: {
                    Label(
                        savedToPhotos ? "Saved" : (saveError ?? "Save to Photos"),
                        systemImage: savedToPhotos ? "checkmark.circle.fill" : (saveError != nil ? "exclamationmark.triangle" : "arrow.down.to.line")
                    )
                    .font(Design.Typography.eyebrow)
                    .textCase(.uppercase)
                    .tracking(1.2)
                    .foregroundStyle(saveError != nil ? Design.Colors.danger : .white)
                    .padding(.horizontal, Design.Spacing.md)
                    .padding(.vertical, Design.Spacing.sm)
                    .background(.ultraThinMaterial)
                    .clipShape(Capsule())
                }
                .disabled(savedToPhotos)

                // Share
                ShareLink(item: url) {
                    Image(systemName: "square.and.arrow.up")
                        .font(.system(size: 16, weight: .medium))
                        .foregroundStyle(.white)
                        .frame(width: 44, height: 44)
                        .background(.ultraThinMaterial)
                        .clipShape(Circle())
                }
            }
            .padding(.bottom, Design.Spacing.xxl)
        }
        .statusBarHidden(true)
    }

    @State private var saveError: String?

    /// Build 78.7: nonisolated helper that bridges PHPhotoLibrary's GCD
    /// completion handler to async without inheriting MainActor isolation.
    /// The previous `try await performChanges { ... }` captured @MainActor
    /// context in the Photos completion block, which dispatch_assert_queue
    /// crashes when Photos calls back on a background queue (TF3 crash).
    private nonisolated static func saveImageToPhotos(_ image: UIImage) async throws {
        try await withCheckedThrowingContinuation { continuation in
            PHPhotoLibrary.shared().performChanges({
                PHAssetChangeRequest.creationRequestForAsset(from: image)
            }, completionHandler: { success, error in
                if success {
                    continuation.resume()
                } else {
                    continuation.resume(throwing: error ?? NSError(
                        domain: "PhotoSave", code: -1,
                        userInfo: [NSLocalizedDescriptionKey: "Failed to save photo"]
                    ))
                }
            })
        }
    }

    private func downloadToPhotos() {
        Task {
            do {
                // Check photo library authorization first
                let status = await PHPhotoLibrary.requestAuthorization(for: .addOnly)
                guard status == .authorized || status == .limited else {
                    withAnimation { saveError = "Photo library access denied" }
                    return
                }

                // Build 78.6: the image URL requires the relay bearer token
                // (same auth rules as AuthenticatedAsyncImage). A bare
                // URLSession fetch returns 401 and the save fails.
                var request = URLRequest(url: url)
                if url.path.hasPrefix("/v1/native/")
                    || url.host?.contains("192.168") == true
                    || url.host?.contains("10.") == true
                    || url.host?.contains("172.16.") == true
                    || url.host?.hasSuffix(".local") == true {
                    if let token = await attachmentService.accessToken() {
                        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
                    }
                }
                let (data, _) = try await URLSession.shared.data(for: request)
                guard let uiImage = UIImage(data: data) else {
                    withAnimation { saveError = "Invalid image data" }
                    return
                }

                // Build 78.7: use nonisolated helper to avoid MainActor capture
                // in the PHPhotoLibrary completion block (TF3 crash fix).
                try await Self.saveImageToPhotos(uiImage)
                await MainActor.run { withAnimation { savedToPhotos = true } }
            } catch {
                withAnimation { saveError = "Save failed" }
            }
        }
    }
}

// MARK: - Blinking Cursor

/// An animated text cursor that blinks at the end of streaming content.
struct BlinkingCursor: View {
    @State private var isVisible = true

    var body: some View {
        Text("|")
            .font(Design.Typography.body)
            .foregroundStyle(Design.Brand.accent)
            .opacity(isVisible ? 1 : 0)
            .onAppear {
                withAnimation(.easeInOut(duration: 0.5).repeatForever(autoreverses: true)) {
                    isVisible = false
                }
            }
    }
}

// MARK: - Streaming Placeholder Text

/// Tiered, deliberately-shaped status pill shown while a stream is open but no
/// content has arrived yet. Replaces the bare blinking cursor that used to
/// appear for thinking models whose reasoning/CoT was still streaming while
/// `message.content` was empty.
///
/// Tier thresholds:
/// - < 5s   "Waiting for the daemon..."
/// - < 30s  "Thinking... Xs"
/// - < 60s  "Model is working on your request..."
/// - >=60s  "This is taking longer than usual..."
struct StreamingPlaceholderText: View {
    let startedAt: Date

    var body: some View {
        TimelineView(.periodic(from: startedAt, by: 1)) { context in
            let elapsed = context.date.timeIntervalSince(startedAt)
            let text = Self.tierText(for: elapsed)
            HStack(spacing: Design.Spacing.xs) {
                PulsingStatusDot(tint: Design.Brand.accent)
                Text(text)
                    .font(Design.Typography.caption)
                    .foregroundStyle(Design.Colors.tertiaryForeground)
                    .italic()
                    .monospacedDigit()
            }
            .padding(.horizontal, Design.Spacing.sm)
            .padding(.vertical, Design.Spacing.xxs)
            .background(
                Capsule().fill(Design.Colors.surface)
            )
            .overlay(
                Capsule().stroke(Design.Colors.border.opacity(0.6), lineWidth: 0.5)
            )
        }
        .accessibilityElement(children: .combine)
        .accessibilityLabel("Kallisti is generating a response")
    }

    /// The four tiered status strings. Exposed at type scope so callers and
    /// tests can assert on the exact strings. The order is significant:
    /// "Waiting" -> "Thinking" -> "Model is working" -> "longer than usual".
    ///
    /// Build 109: tier 1 was "Connecting to the daemon...", which read as a
    /// connection failure while the model pill showed green (the socket is
    /// up - we are waiting for the first token, not connecting). Renamed to
    /// "Waiting for the daemon..." so the pill and the model pill agree.
    static func tierText(for elapsed: TimeInterval) -> String {
        if elapsed < 5 {
            return "Waiting for the daemon..."
        } else if elapsed < 30 {
            let seconds = max(1, Int(elapsed))
            return "Thinking... \(seconds)s"
        } else if elapsed < 60 {
            return "Model is working on your request..."
        } else {
            let seconds = Int(elapsed)
            let minutes = seconds / 60
            let rem = seconds % 60
            return rem == 0
                ? "This is taking longer than usual... \(minutes)m"
                : "This is taking longer than usual... \(minutes)m \(rem)s"
        }
    }
}

// MARK: - Pulsing Status Dot

/// Small breathing dot used as the live indicator in `StreamingPlaceholderText`.
/// Pulses in opacity (not size) so it reads as a status heartbeat rather than
/// a spinner. Used as a struct so SwiftUI can render it without a wrapping
/// AnyView (no `[weak self]` concerns).
private struct PulsingStatusDot: View {
    let tint: Color

    @State private var alive: Bool = true

    var body: some View {
        Circle()
            .fill(tint)
            .frame(width: 6, height: 6)
            .opacity(alive ? 1.0 : 0.35)
            .onAppear {
                withAnimation(.easeInOut(duration: 0.9).repeatForever(autoreverses: true)) {
                    alive = false
                }
            }
    }
}
