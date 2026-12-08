import Speech
import SwiftUI
import UIKit

/// Protocol for speech dictation service, allowing use without iOS 26 availability constraint.
@MainActor
protocol SpeechDictationService: AnyObject, Sendable {
    var isListening: Bool { get }
    var transcript: String { get }
    var onAutoStop: ((String) -> Void)? { get set }
    var onTranscriptChange: ((String) -> Void)? { get set }
    func startListening() async throws
    func stopListening()
}

@available(iOS 26.0, *)
extension LiveSpeechService: SpeechDictationService {}

/// Creates a speech dictation service for the current iOS version.
/// - iOS 26+: Modern DictationTranscriber / SpeechAnalyzer stack
/// - iOS 18-25: Classic SFSpeechRecognizer fallback
@MainActor
func createSpeechDictationService() -> (any SpeechDictationService)? {
    if #available(iOS 26.0, *) {
        return LiveSpeechService()
    }
    return LegacySpeechService()
}

struct ChatInputBar: View {
    /// The attachment chip's side, in points.
    ///
    /// One number for the chip and for the progress bar inside it: the bar filled the
    /// whole overlay when it was measured separately, which is how it ended up drawn wider
    /// than the chip it belongs to.
    private static let chipWidth: CGFloat = 64

    @Binding var text: String
    @Binding var pendingAttachments: [PendingAttachment]
    /// Per-file upload state, keyed by the attachment's id.
    var uploadPhases: [UUID: ChatStore.UploadPhase] = [:]
    /// Re-run one attachment's upload, offered on the chip when it failed.
    var onRetryUpload: ((PendingAttachment) -> Void)?
    /// Called whenever the pending set changes, so an upload can start on pick.
    var onAttachmentsChanged: ([PendingAttachment]) -> Void = { _ in }
    let isStreaming: Bool
    var isFocused: Binding<Bool>
    let onSend: () -> Void
    let onStop: () -> Void
    let onQueueNext: () -> Void   // Build 31: queue a message after the active turn
    let onAttach: () -> Void
    let onSlashCommand: (SlashCommand, String?) -> Void
    /// Build 107: image pasted into the composer. Routes through the same
    /// attachment pipeline as the picker (PendingAttachment.image) so a paste
    /// produces a staged attachment instead of a file:// URL string in the
    /// text field.
    var onPasteImage: ((UIImage) -> Void)? = nil
    /// Build 127: when the host is not online (connecting / reconnecting /
    /// unreachable), the composer is read-only — no focus, no editing, no
    /// keyboard. Fixes the "connecting screen with the keyboard still up and
    /// typing" bug.
    var isEnabled: Bool = true

    @Environment(TalkStore.self) private var talkStore
    @Environment(ChatStore.self) private var chatStore
    @Environment(ProfileStore.self) private var profileStore
    @Environment(SettingsStore.self) private var settingsStore
    @Environment(TabRouter.self) private var router

    @State private var speechService: (any SpeechDictationService)? = createSpeechDictationService()
    @State private var dictationBaseText = ""
    /// Build 116: set by a completed long-press so the release-tap that
    /// follows the gesture does not send/queue a second copy of the draft.
    @State private var suppressNextTap = false
    /// Build 128.52: slide-up-to-queue affordance. While the action button
    /// (steer wheel / send) is HELD, a "Queue" pill appears above it; the
    /// message is queued only when the finger then slides UP into the pill
    /// and releases there. Hold alone reveals the pill (no accidental queue).
    @State private var queuePillVisible = false
    /// True while the finger is over the pill: highlighted + armed to queue.
    @State private var queuePillArmed = false
    /// Live drag translation.height while the sequenced drag runs.
    @State private var queueDragHeight: CGFloat = 0

    private var canSend: Bool {
        let hasText = !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        let hasAttachments = !pendingAttachments.isEmpty
        let hasRunnableSlashCommand = isSlashMode && hasText && text.trimmingCharacters(in: .whitespacesAndNewlines) != "/" && !hasAttachments
        return hasRunnableSlashCommand || ((hasText || hasAttachments) && !isSlashMode)
    }

    private var isSlashMode: Bool {
        text.hasPrefix("/")
    }

    private var placeholderText: String {
        return "Send message"
    }

    /// Parses the command and any trailing argument from the text field.
    private var parsedSlashInput: (command: String, argument: String?) {
        let raw = String(text.dropFirst()).lowercased()
        let parts = raw.split(separator: " ", maxSplits: 1)
        let cmd = parts.first.map(String.init) ?? raw
        let arg = parts.count > 1 ? String(parts[1]) : nil
        return (cmd, arg)
    }

    /// Uses the dynamic catalog from ChatStore (fetched from the daemon host).
    /// Falls back to the built-in list if the catalog hasn't loaded yet.
    private var filteredCommands: [SlashCommand] {
        let query = parsedSlashInput.command.lowercased()
        let argument = parsedSlashInput.argument?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let all = chatStore.commandCatalog.filter(\.showInAutocomplete)

        if query.isEmpty {
            return all.filter { $0.suggestedArgument == nil }
        }

        if let exact = all.first(where: { $0.name == query && $0.suggestedArgument == nil }), exact.acceptsArgument {
            let argumentSuggestions = all.filter { command in
                command.name == query
                    && command.suggestedArgument != nil
                    && (argument == nil
                        || argument!.isEmpty
                        || command.suggestedArgument!.lowercased().hasPrefix(argument!))
            }
            if !argumentSuggestions.isEmpty {
                return argumentSuggestions
            }
            return [exact]
        }

        return all.filter {
            $0.suggestedArgument == nil && $0.name.hasPrefix(query)
        }
    }

    var body: some View {
        VStack(spacing: Design.Spacing.xs) {
            if isSlashMode && !filteredCommands.isEmpty {
                SlashCommandMenu(commands: filteredCommands) { command in
                    let arg = command.suggestedArgument ?? (command.acceptsArgument ? parsedSlashInput.argument : nil)
                    // The handler clears the composer only after the command is
                    // actually accepted (e.g. not refused for unreachability), so
                    // drafts survive refusals and can be retried.
                    onSlashCommand(command, arg)
                }
                .transition(.opacity.combined(with: .move(edge: .bottom)))
            }

            // Composer container. Build 120: iMessage-style. The text field is
            // its own capsule that stretches to fill the row; the + button
            // lives OUTSIDE the capsule on the left, the mic sits INSIDE the
            // capsule at the trailing edge, and the action button (send / stop
            // / steer / voice) sits outside on the right. This kills the old
            // one-bubble layout where the field was squeezed between the + and
            // mic icons with wide dead space on both sides.
            VStack(spacing: 0) {
                if !pendingAttachments.isEmpty {
                    attachmentPreviewStrip
                }

                HStack(alignment: .bottom, spacing: Design.Spacing.xs) {
                    // + button - outside the capsule, iMessage style.
                    // Build 128: now a plain 40pt vector (no filled
                    // background circle), matching the send arrow and
                    // waveform buttons on the right side of the row.
                    // Build 123: 40pt visual, keeps the row slim when empty.
                    Button(action: onAttach) {
                        Image(systemName: "plus")
                            .font(.system(size: 20, weight: .medium))
                            .foregroundStyle(Design.Colors.secondaryForeground)
                            .frame(width: 40, height: 40)
                    }
                    .accessibilityLabel("Add attachment")

                    // Text capsule - own background, stretches to fill
                    HStack(spacing: 0) {
                        PasteAwareComposerTextView(
                            text: $text,
                            placeholder: speechService?.isListening == true ? "Listening..." : placeholderText,
                            isFocused: isFocused,
                            enterToSend: settingsStore.settings.enterToSend,
                            canSend: { canSend },
                            onSend: handlePrimaryAction,
                            onPasteImage: { image in onPasteImage?(image) },
                            isEnabled: isEnabled
                        )
                        .accessibilityLabel(placeholderText)
                        .font(Design.Typography.body)
                        .foregroundStyle(Design.Colors.foreground)
                        // Build 127.1: hug the text content line-by-line (1-5
                        // rows). The old minHeight/idealHeight/maxHeight frame
                        // was flexible and expanded to fill the parent's proposed
                        // height, so a one-line draft jumped straight to the 5-row
                        // slab. fixedSize(vertical:) + the sizeThatFits override
                        // make the capsule track the actual text height.
                        .fixedSize(horizontal: false, vertical: true)
                        .overlay(alignment: .topLeading) {
                            if text.isEmpty {
                                Text(speechService?.isListening == true ? "Listening..." : placeholderText)
                                    .font(Design.Typography.body)
                                    .foregroundStyle(Design.Colors.tertiaryForeground)
                                    .padding(.top, 11)
                                    .allowsHitTesting(false)
                            }
                        }

                        // Mic lives INSIDE the capsule at the trailing edge.
                        // Build 123: 40pt visual keeps the empty capsule slim.
                        if !isStreaming {
                            Button { toggleDictation() } label: {
                                Image(systemName: speechService?.isListening == true ? "stop.fill" : "mic")
                                    .font(.system(size: 20, weight: .medium))
                                    .foregroundStyle(speechService?.isListening == true ? .red : Design.Colors.secondaryForeground)
                                    .frame(width: 40, height: 40)
                            }
                            .accessibilityLabel(speechService?.isListening == true ? "Stop dictation" : "Start dictation")
                        }
                    }
                    .padding(.leading, Design.Spacing.sm)
                    .background(
                        RoundedRectangle(cornerRadius: Design.CornerRadius.xl, style: .continuous)
                            .fill(Design.Colors.surface2)
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: Design.CornerRadius.xl, style: .continuous)
                            .stroke(Design.Colors.border, lineWidth: 1)
                    )
                    .contentShape(RoundedRectangle(cornerRadius: Design.CornerRadius.xl, style: .continuous))
                    .onTapGesture {
                        // Build 127: do not allow focus while the host is offline.
                        guard isEnabled else { return }
                        isFocused.wrappedValue = true
                    }

                    // Build 125: the action button SWAPS.
                    // Empty composer -> talk button (waveform accent circle)
                    // opens voice mode. Text present -> send button, a plain
                    // arrow.up vector matching the mic style - NO white/accent
                    // circle fill. While streaming, actionButton takes over
                    // (Stop / Steer).
                    if isStreaming {
                        actionButton
                    } else if speechService?.isListening != true {
                        if canSend {
                            Button(action: sendAction) {
                                Image(systemName: "arrow.up")
                                    .font(.system(size: 20, weight: .semibold))
                                    .foregroundStyle(Design.Colors.secondaryForeground)
                                    .frame(width: 40, height: 40)
                            }
                            .accessibilityLabel("Send message")
                            .accessibilityHint("Send the drafted message")
                            .simultaneousGesture(longPressToQueueGesture)
                            .transition(.scale.combined(with: .opacity))
                        } else {
                            Button {
                                router.isVoiceOverlayPresented = true
                            } label: {
                                Image(systemName: "waveform")
                                    .font(.system(size: 20, weight: .medium))
                                    .foregroundStyle(Design.Colors.secondaryForeground)
                                    .frame(width: 40, height: 40)
                                    .background(.clear)
                                    .clipShape(Circle())
                            }
                            .accessibilityLabel("Start voice mode")
                            .accessibilityHint("Open voice mode")
                            .transition(.scale.combined(with: .opacity))
                        }
                    }
                }
                .padding(.horizontal, Design.Spacing.xxs)
                .padding(.vertical, Design.Spacing.xxxs)
            }
            .padding(.bottom, Design.Spacing.xxs)
        }
        .animation(Design.Motion.quickResponse, value: isSlashMode)
        .animation(Design.Motion.quickResponse, value: isStreaming)
        .animation(Design.Motion.quickResponse, value: canSend)
        // Build 265: report the composer's pane to the text view's first-pass
        // wrap estimate. On a Duo this is the folded half or the narrow outer
        // display, which the old screen-width guess did not know about.
        .onGeometryChange(for: CGFloat.self) { geometry in
            geometry.size.width
        } action: { width in
            PasteAwareComposerTextView.reportedPaneWidth = width > 0 ? width : nil
        }
        .onDisappear {
            PasteAwareComposerTextView.reportedPaneWidth = nil
        }
        .onAppear {
            speechService?.onTranscriptChange = { partialTranscript in
                text = mergedDictationText(partialTranscript)
            }
            speechService?.onAutoStop = { finalTranscript in
                text = mergedDictationText(finalTranscript)
                dictationBaseText = ""
            }
        }
    }

    // MARK: - Attachment Preview Strip

    private var attachmentPreviewStrip: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: Design.Spacing.sm) {
                ForEach(pendingAttachments) { attachment in
                    attachmentThumbnail(attachment)
                }
            }
            .padding(.horizontal, Design.Spacing.md)
            .padding(.top, Design.Spacing.sm)
            .padding(.bottom, Design.Spacing.xxs)
        }
    }

    private func attachmentThumbnail(_ attachment: PendingAttachment) -> some View {
        ZStack(alignment: .topTrailing) {
            Group {
                if let thumbData = attachment.thumbnailData,
                   let uiImage = UIImage(data: thumbData) {
                    Image(uiImage: uiImage)
                        .resizable()
                        .aspectRatio(contentMode: .fill)
                } else {
                    // File icon fallback
                    VStack(spacing: 4) {
                        Image(systemName: fileIcon(for: attachment.mimeType))
                            .font(.system(size: 20))
                            .foregroundStyle(Design.Colors.secondaryForeground)
                        Text(attachment.fileName)
                            .font(Design.Typography.caption)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                            .lineLimit(1)
                            .truncationMode(.middle)
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .background(Design.Colors.surface)
                }
            }
            .frame(width: Self.chipWidth, height: Self.chipWidth)
            .clipShape(RoundedRectangle(cornerRadius: Design.CornerRadius.sm))
            .overlay(
                RoundedRectangle(cornerRadius: Design.CornerRadius.sm)
                    .stroke(Design.Colors.divider, lineWidth: 1)
            )
            // The chip says what is happening to this file: a spinner while it
            // goes up, a check when it landed, a cross and the reason when it did
            // not. A count in the bubble could not say which picture was slow.
            .overlay {
                switch uploadPhases[attachment.id] {
                case let .uploading(completed, total):
                    // A determinate bar, not a spinner.
                    //
                    // The phase has carried byte counts since the transport learned to
                    // report them, and this discarded them: a spinner says "something is
                    // happening" and nothing about how long, so a 40 MB file and a stuck
                    // request look identical. The percentage is the whole point of the
                    // counts.
                    let fraction = total > 0
                        ? min(Double(completed) / Double(total), 1)
                        : 0
                    ZStack {
                        Color.black.opacity(0.55)
                        VStack(spacing: 6) {
                            Text("\(Int(fraction * 100))%")
                                .font(.system(size: 13, weight: .semibold, design: .rounded))
                                .foregroundStyle(.white)
                                .monospacedDigit()
                            // The track is drawn even at zero, so the chip reads as
                            // "starting" rather than as nothing happening.
                            ZStack(alignment: .leading) {
                                Capsule()
                                    .fill(Color.white.opacity(0.28))
                                Capsule()
                                    .fill(.white)
                                    .frame(
                                        width: max(Self.chipWidth * fraction, fraction > 0 ? 3 : 0)
                                    )
                            }
                            .frame(width: Self.chipWidth, height: 4)
                        }
                    }
                    .clipShape(RoundedRectangle(cornerRadius: Design.CornerRadius.sm))
                case .uploaded:
                    ZStack(alignment: .bottomTrailing) {
                        Color.clear
                        Image(systemName: "checkmark.circle.fill")
                            .font(.system(size: 16))
                            .foregroundStyle(.white, .green)
                            .padding(3)
                    }
                case let .failed(reason):
                    // A tap target, not a decoration.
                    //
                    // The triangle alone said the file had not landed and offered nothing:
                    // the file was still in the composer, so the only honest thing to do
                    // with it is try again. The reason is carried in the label rather than
                    // drawn on a 64pt chip, where it would be unreadable.
                    Button {
                        onRetryUpload?(attachment)
                    } label: {
                        ZStack {
                            Color.black.opacity(0.55)
                            VStack(spacing: 3) {
                                Image(systemName: "arrow.clockwise")
                                    .font(.system(size: 16, weight: .semibold))
                                    .foregroundStyle(.yellow)
                                Text("Retry")
                                    .font(.system(size: 9, weight: .semibold))
                                    .foregroundStyle(.white)
                            }
                        }
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Upload failed: \(reason). Tap to retry.")
                    .clipShape(RoundedRectangle(cornerRadius: Design.CornerRadius.sm))
                case nil:
                    EmptyView()
                }
            }

            // Remove button
            Button {
                withAnimation(Design.Motion.quickResponse) {
                    pendingAttachments.removeAll { $0.id == attachment.id }
                }
            } label: {
                Image(systemName: "xmark.circle.fill")
                    .font(.system(size: 18))
                    .foregroundStyle(Design.Colors.foreground)
                    .background(Circle().fill(Design.Colors.background).padding(2))
            }
            .offset(x: 6, y: -6)
        }
    }

    private func fileIcon(for mimeType: String) -> String {
        if mimeType.hasPrefix("image/") { return "photo" }
        if mimeType == "application/pdf" { return "doc.richtext" }
        if mimeType.hasPrefix("text/") { return "doc.text" }
        return "doc"
    }

    @ViewBuilder
    private var actionButton: some View {
        if isStreaming {
            // Build 31: show both Stop and Send during active streaming.
            // Stop interrupts the current turn.  Send appears only when the
            // composer has a draft or attachment — tapping it queues the new
            // message behind the active job (Send Next) instead of silently
            // cancelling the current work.
            // Build 116: the mid-turn send button is a steering wheel, so the
            // affordance reads as "steer the conversation" rather than a plain
            // send arrow. Long press also queues (settings-gated).
            HStack(spacing: 8) {
                // Stop / Interrupt
                Button(action: onStop) {
                    Image(systemName: "stop.fill")
                        .font(.system(size: 20, weight: .medium))
                        .foregroundStyle(Design.Colors.secondaryForeground)
                        .frame(width: 40, height: 40)
                }
                .accessibilityLabel("Stop generating")

                // Steer / Send Next — only when there's a draft
                if canSend {
                    Button(action: steerAction) {
                        Image(systemName: "steeringwheel")
                            .font(.system(size: 20, weight: .medium))
                            .foregroundStyle(Design.Colors.secondaryForeground)
                            .frame(width: 40, height: 40)
                    }
                    .accessibilityLabel("Queue message after current reply")
                    .accessibilityHint("Hold, then slide up onto the queue pill")
                    .simultaneousGesture(longPressToQueueGesture)
                    .transition(.scale.combined(with: .opacity))
                }
            }
            .overlay(alignment: .top) {
                if queuePillVisible {
                    queuePill
                        .offset(y: -44)
                        .transition(.scale.combined(with: .opacity))
                }
            }
            .animation(.snappy(duration: 0.18), value: queuePillVisible)
        } else if canSend {
            // Build 121: send matches the mic style - plain vector icon,
            // no white circle. Same tap target, same secondary foreground.
            Button(action: sendAction) {
                Image(systemName: "arrow.up")
                    .font(.system(size: Design.Size.iconMedium, weight: .semibold))
                    .foregroundStyle(Design.Colors.secondaryForeground)
                    .frame(width: Design.Size.minTapTarget, height: Design.Size.minTapTarget)
            }
            .accessibilityLabel("Send message")
            .simultaneousGesture(longPressToQueueGesture)
            .transition(.scale.combined(with: .opacity))
            .overlay(alignment: .top) {
                if queuePillVisible {
                    queuePill
                        .offset(y: -44)
                        .transition(.scale.combined(with: .opacity))
                }
            }
            .animation(.snappy(duration: 0.18), value: queuePillVisible)
        }
    }

    /// Build 128.52: the "queue" pill revealed by holding the action button.
    /// Arms (accent fill) once the finger slides up onto it; releasing over
    /// the armed pill queues the draft.
    private var queuePill: some View {
        HStack(spacing: 5) {
            Image(systemName: "list.bullet.below.rectangle")
                .font(.system(size: 11, weight: .semibold))
            Text(queuePillArmed ? "Release to queue" : "Queue")
                .font(Design.Typography.caption.weight(.semibold))
        }
        .foregroundStyle(queuePillArmed ? Color.black : Design.Brand.accent)
        .padding(.horizontal, Design.Spacing.sm)
        .padding(.vertical, 7)
        .background(
            Capsule()
                .fill(queuePillArmed ? Design.Brand.accent : Design.Colors.surface)
                .overlay(
                    Capsule()
                        .stroke(queuePillArmed ? Design.Brand.accent : Design.Brand.accent.opacity(0.6), lineWidth: 1)
                )
        )
        .shadow(color: .black.opacity(0.25), radius: 8, y: 3)
        .allowsHitTesting(false)
    }

    /// Build 128.52: hold the action button to reveal a "Queue" pill above
    /// it, then slide the finger UP onto the pill to queue the draft behind
    /// the active turn. Hold alone reveals the affordance; only release
    /// over the pill queues. Same settings gate as the old Build 116
    /// long-press queue.
    private var longPressToQueueGesture: some Gesture {
        LongPressGesture(minimumDuration: 0.4)
            // Build 128.55: minimumDistance 8 (was 0). A zero-distance drag
            // activates on the tiniest finger jitter during a hold, claims the
            // touch, and CANCELS the Button tap - send never fired. The pill
            // arms at -46pt of travel, so an 8pt threshold is invisible to the
            // real gesture while letting plain taps through untouched.
            .sequenced(before: DragGesture(minimumDistance: 8))
            .onChanged { value in
                switch value {
                case .first(true):
                    guard settingsStore.settings.longPressToQueue else { return }
                    // Build 128.55: do NOT set suppressNextTap here. The user
                    // has only held so far - they may still release to SEND.
                    // Suppression is armed ONLY when the queue actually fires
                    // in onEnded, so a plain hold+release can never eat the
                    // next tap.
                    withAnimation(.snappy(duration: 0.18)) {
                        queuePillVisible = true
                    }
                case .second(true, let drag?):
                    guard settingsStore.settings.longPressToQueue else { return }
                    queueDragHeight = drag.translation.height
                    // Pill sits ~46pt above the button's center: arm once the
                    // finger has moved up past that line.
                    let armed = drag.translation.height <= -46
                    if armed != queuePillArmed {
                        withAnimation(.snappy(duration: 0.12)) {
                            queuePillArmed = armed
                        }
                    }
                default:
                    break
                }
            }
            .onEnded { _ in
                let shouldQueue = queuePillArmed
                let holdCompleted = queuePillVisible
                withAnimation(.snappy(duration: 0.18)) {
                    queuePillVisible = false
                    queuePillArmed = false
                    queueDragHeight = 0
                }
                // Build 128.55: ALWAYS clear the suppression flag at the end of
                // the gesture unless a message was actually queued. Previously
                // an interrupted/cancelled sequence (view identity swap, app
                // backgrounding, scroll steal) could leave suppressNextTap
                // stuck true, silently swallowing every later tap on send.
                guard settingsStore.settings.longPressToQueue else {
                    suppressNextTap = false
                    return
                }
                if shouldQueue {
                    suppressNextTap = true
                    onQueueNext()
                } else if holdCompleted {
                    // The user held long enough to reveal the pill but
                    // released without sliding up onto it. Nothing was
                    // queued, so don't leave the tap-suppression flag set -
                    // otherwise the NEXT tap on this button would be
                    // silently consumed.
                    suppressNextTap = false
                }
            }
    }

    /// Send button tap. A just-completed long press leaves `suppressNextTap`
    /// set, so the release-tap that follows must not send a second copy.
    private func sendAction() {
        guard !consumeSuppressedTap() else { return }
        handlePrimaryAction()
    }

    /// Steer button tap. Same suppression: a long press already queued the
    /// draft, so the release-tap must not queue it again.
    private func steerAction() {
        guard !consumeSuppressedTap() else { return }
        onQueueNext()
    }

    private func consumeSuppressedTap() -> Bool {
        if suppressNextTap {
            suppressNextTap = false
            return true
        }
        return false
    }

    // MARK: - Dictation

    private func toggleDictation() {
        if speechService?.isListening == true {
            speechService?.stopListening()
            text = mergedDictationText(speechService?.transcript ?? "")
            dictationBaseText = ""
        } else {
            Task {
                do {
                    dictationBaseText = text.trimmingCharacters(in: .whitespacesAndNewlines)
                    try await speechService?.startListening()
                } catch {
                    dictationBaseText = ""
                }
            }
        }
    }

    private func handlePrimaryAction() {
        if speechService?.isListening == true {
            speechService?.stopListening()
            text = mergedDictationText(speechService?.transcript ?? "")
            dictationBaseText = ""
        }
        onSend()
    }

    private func mergedDictationText(_ transcript: String) -> String {
        let trimmedTranscript = transcript.trimmingCharacters(in: .whitespacesAndNewlines)
        let base = dictationBaseText.trimmingCharacters(in: .whitespacesAndNewlines)

        if base.isEmpty { return trimmedTranscript }
        if trimmedTranscript.isEmpty { return base }
        return "\(base) \(trimmedTranscript)"
    }
}

// MARK: - Paste-Intercepting Composer Text View

/// UITextView subclass that intercepts paste.
///
/// Build 107: mirrors the Electron app's `onPasteClipboardImage` handler —
/// when the pasteboard holds an image (or a file URL that decodes to an
/// image), the paste is routed to `onPasteImage` instead of inserting the
/// `file:///...` path as plain text (the default SwiftUI TextField behavior
/// that made image paste look broken).
final class PasteInterceptingTextView: UITextView {
    var onPasteImage: ((UIImage) -> Void)?

    override func paste(_ sender: Any?) {
        let pasteboard = UIPasteboard.general

        // 1) Native image items (public.image, copied from Photos etc.)
        if pasteboard.hasImages, let image = pasteboard.image {
            onPasteImage?(image)
            return
        }

        // 2) File URL items that resolve to an image (e.g. Messages
        //    attachments copied as file:// URLs). Resolve synchronously —
        //    same cost profile as the picker's thumbnail generation.
        if let url = pasteboard.url ?? pasteboard.string.flatMap({ URL(string: $0) }),
           url.isFileURL,
           let data = try? Data(contentsOf: url),
           let image = UIImage(data: data) {
            onPasteImage?(image)
            return
        }

        super.paste(sender)
    }

    /// Auto-grow between 1 and 5 lines (matches the old
    /// `TextField(axis: .vertical).lineLimit(1...5)`).
    /// Build 118: when the text is empty, return EXACTLY the one-line
    /// minimum. The old code measured `sizeThatFits` on an empty view and
    /// clamped to the range, which let the frame settle at the maximumHeight
    /// when SwiftUI proposed a tall height on a fresh chat - the composer
    /// opened as a 5-row slab. Empty => one line, period.
    override var intrinsicContentSize: CGSize {
        let lineHeight = font?.lineHeight ?? 18
        let insets = textContainerInset.top + textContainerInset.bottom
        let minHeight = lineHeight + insets   // Build 121: 1-row default, period
        let maxHeight = lineHeight * 5 + insets
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            return CGSize(width: UIView.noIntrinsicMetric, height: minHeight)
        }
        let measured = sizeThatFits(CGSize(width: PasteAwareComposerTextView.measurementWidth(self), height: .greatestFiniteMagnitude)).height
        return CGSize(width: UIView.noIntrinsicMetric, height: min(max(measured, minHeight), maxHeight))
    }

    /// Build 112: re-decide the scroll flag once UIKit has laid the view out
    /// with REAL bounds. The first `updateUIView` pass runs before layout
    /// (`bounds.width == 0`), and the old 200pt measurement fallback made a
    /// short message look like 5+ lines, flipping `isScrollEnabled` on. A
    /// scroll-enabled UITextView then reports `contentSize >= frame` in
    /// `sizeThatFits`, which keeps `needsScroll` true forever — the composer
    /// pinned at max height with dead space under the text. With the real
    /// width, the flag settles correctly and the box collapses to the text.
    override func layoutSubviews() {
        super.layoutSubviews()
        // Build 307: only re-measure when the WIDTH actually changed.
        //
        // `needsScroll` performs a full `sizeThatFits` text measurement at infinite
        // height - a real text layout. It ran on every `layoutSubviews`, and a
        // window rotation calls that for every frame change, so the composer
        // re-measured its whole text repeatedly while the Duo switched displays.
        // The crash stack is UIKit resizing subviews with no app code above it:
        //
        //   _UIView(Geometry) _applyISEngineLayoutValuesToBounds
        //   _resizeWithOldSuperviewSize -> _updateConstraintsAsNecessaryAndApplyLayout
        //     <- willAnimateRotationToInterfaceOrientation
        //
        // Wrapping only changes when the width changes, and every height-only
        // relayout can skip the measurement entirely.
        let width = bounds.width
        guard width != lastMeasuredWidth else { return }
        lastMeasuredWidth = width
        let shouldScroll = PasteAwareComposerTextView.needsScroll(self)
        if isScrollEnabled != shouldScroll {
            isScrollEnabled = shouldScroll
            invalidateIntrinsicContentSize()
        }
    }

    /// Width the last `needsScroll` measurement was taken at.
    private var lastMeasuredWidth: CGFloat = -1

    /// Hardware keyboard shift+Return inserts a newline instead of sending
    /// (the old TextField onKeyPress `.ignored` path for shifted returns).
    override var keyCommands: [UIKeyCommand]? {
        let shiftReturn = UIKeyCommand(input: "\r", modifierFlags: .shift, action: #selector(insertNewlineFromKeyCommand))
        shiftReturn.wantsPriorityOverSystemBehavior = true
        return [shiftReturn]
    }

    @objc private func insertNewlineFromKeyCommand() {
        insertText("\n")
    }
}

/// Auto-growing, paste-aware composer field. Replaces the SwiftUI TextField in
/// ChatInputBar so image paste stages a PendingAttachment instead of dumping a
/// file URL string into the message text.
struct PasteAwareComposerTextView: UIViewRepresentable {
    // Build 121: default to ONE row. The b110+ measurement fix (real bounds,
    // not the 200pt fallback) means a 1-row empty composer no longer trips the
    // 5-row slab. Grows 1→5 as text is typed, then scrolls internally.
    static let minimumHeight: CGFloat = UIFont.systemFont(ofSize: 15).lineHeight + 8
    static let maximumHeight: CGFloat = UIFont.systemFont(ofSize: 15).lineHeight * 5 + 8

    @Binding var text: String
    let placeholder: String
    let isFocused: Binding<Bool>
    let enterToSend: Bool
    let canSend: () -> Bool
    let onSend: () -> Void
    let onPasteImage: ((UIImage) -> Void)?
    /// Build 127: read-only composer while the host is not online.
    var isEnabled: Bool = true

    func makeCoordinator() -> Coordinator {
        Coordinator(self)
    }

    func makeUIView(context: Context) -> PasteInterceptingTextView {
        let textView = PasteInterceptingTextView()
        textView.delegate = context.coordinator
        textView.font = UIFont.systemFont(ofSize: 15)   // Design.Typography.body
        textView.textColor = UIColor(Design.Colors.foreground)
        textView.backgroundColor = .clear
        textView.textContainerInset = UIEdgeInsets(top: 11, left: 0, bottom: 11, right: 0)
        textView.textContainer.lineFragmentPadding = 0
        // Build 109: start NON-scrollable. A scroll-enabled UITextView is a
        // UIScrollView, so SwiftUI lets it expand to fill all proposed height
        // and the composer rendered as a huge empty slab (b107 regression).
        // needsScroll flips this to true only when content exceeds 5 lines.
        textView.isScrollEnabled = false
        textView.showsVerticalScrollIndicator = true
        textView.verticalScrollIndicatorInsets = UIEdgeInsets(top: 11, left: 0, bottom: 11, right: -4)
        textView.accessibilityIdentifier = "chat.composer"
        // Build 127: read-only while the host is offline.
        textView.isEditable = isEnabled
        textView.onPasteImage = { image in
            context.coordinator.parent.onPasteImage?(image)
        }
        context.coordinator.updatePlaceholder(textView)
        return textView
    }

    func updateUIView(_ uiView: PasteInterceptingTextView, context: Context) {
        if uiView.text != text {
            uiView.text = text
        }
        // Build 127: sync editable state. When the host drops offline, kill
        // first responder so the keyboard cannot stay up over the connecting
        // / reconnect UI, and stop accepting edits.
        if uiView.isEditable != isEnabled {
            uiView.isEditable = isEnabled
        }
        if !isEnabled && uiView.isFirstResponder {
            uiView.resignFirstResponder()
        }
        // Build 109: recompute scroll state EVERY update, not only when text
        // changes. The old guard meant an empty composer ("" == "") never
        // re-ran needsScroll, leaving isScrollEnabled = true from makeUIView
        // and the composer stretched to fill the whole chat area.
        uiView.isScrollEnabled = Self.needsScroll(uiView)
        uiView.invalidateIntrinsicContentSize()
        context.coordinator.updatePlaceholder(uiView)
        // Sync focus from the SwiftUI binding. Build 111: plain Binding, not
        // FocusState — FocusState has no .focused() anchor on a UIKit-backed
        // UITextView, so the focus engine zeroes it on every body re-render
        // (each keystroke), and the resign branch below dropped the keyboard
        // after every character. UIKit owns first responder; the binding only
        // mirrors the delegate callbacks and the tap-to-focus gesture.
        if isFocused.wrappedValue && !uiView.isFirstResponder {
            uiView.becomeFirstResponder()
        } else if !isFocused.wrappedValue && uiView.isFirstResponder {
            uiView.resignFirstResponder()
        }
    }

    /// Build 127.1: report the content-hugging height (1-5 rows) back to
    /// SwiftUI. The default UIViewRepresentable sizeThatFits returns nil, which
    /// lets the parent's proposed height drive the capsule - a one-line draft
    /// rendered as the full 5-row max. Returning the clamped intrinsic height
    /// here (paired with fixedSize(vertical:) at the call site) makes the
    /// composer grow line-by-line and cap at 5.
    func sizeThatFits(_ proposal: ProposedViewSize, uiView: PasteInterceptingTextView, context: Context) -> CGSize? {
        let height = uiView.intrinsicContentSize.height
        let width = proposal.width ?? UIView.noIntrinsicMetric
        return CGSize(width: width, height: height)
    }

    // fileprivate: called from PasteInterceptingTextView.layoutSubviews (same file).
    fileprivate static func needsScroll(_ textView: UITextView) -> Bool {
        // Build 110: measure the TEXT, not contentSize. contentSize tracks the
        // frame SwiftUI already proposed - when the VStack proposes the full
        // chat height, contentSize balloons with it, needsScroll returns true,
        // isScrollEnabled flips back on, and the composer expands to fill the
        // screen again (the b107/b109 slab). sizeThatFits with infinite height
        // returns the height the text actually needs, independent of frame.
        let width = measurementWidth(textView)
        let measured = textView.sizeThatFits(CGSize(width: width, height: .greatestFiniteMagnitude)).height
        return measured >= maxHeight(textView) - 1
    }

    /// The width the text actually wraps at. During the first layout pass the
    /// representable's bounds are still zero, so the old hardcoded 200pt
    /// fallback measured a short message as 5+ lines and trapped the composer
    /// at max height. Use the real bounds once layout settles; before that,
    /// estimate the composer's text width (pane minus outer horizontal md
    /// padding minus the text field's own horizontal md padding).
    ///
    /// Build 265: the estimate used the screen width. On iPhone Duo the composer
    /// can be one pane of a split or the narrower outer display, so a
    /// screen-width estimate over-measures the line and under-counts the lines a
    /// message needs - the same trap the 200pt fallback set. The enclosing
    /// composer reports its pane width to the session, so the first pass uses it
    /// when it is smaller than the screen. Falling back to the screen is still
    /// correct everywhere that is not a Duo, which is every device today.
    fileprivate static func measurementWidth(_ textView: UITextView) -> CGFloat {
        if textView.bounds.width > 0 { return textView.bounds.width }
        let pane = PasteAwareComposerTextView.reportedPaneWidth
        let reference = pane.map { min($0, UIScreen.main.bounds.width) }
            ?? UIScreen.main.bounds.width
        return DuoMetrics.fallbackTextWidth(
            paneWidth: reference,
            horizontalPadding: Design.Spacing.md
        )
    }

    /// The pane width the enclosing SwiftUI composer most recently measured.
    ///
    /// This is the one piece of cross-instance state in this file, and it is
    /// deliberately conservative: it is only read before the text view has
    /// bounds, and only ever used when it is narrower than the screen, so a
    /// stale value cannot make the composer taller than the screen would have.
    fileprivate static var reportedPaneWidth: CGFloat?

    private static func maxHeight(_ textView: UITextView) -> CGFloat {
        let lineHeight = textView.font?.lineHeight ?? 18
        let insets = textView.textContainerInset.top + textView.textContainerInset.bottom
        return lineHeight * 5 + insets   // lineLimit(1...5)
    }

    final class Coordinator: NSObject, UITextViewDelegate {
        var parent: PasteAwareComposerTextView

        init(_ parent: PasteAwareComposerTextView) {
            self.parent = parent
        }

        func updatePlaceholder(_ textView: UITextView) {
            // UITextView has no native placeholder; ChatInputBar overlays a
            // SwiftUI Text when empty, so nothing to render here.
        }

        func textViewDidChange(_ textView: UITextView) {
            if parent.text != textView.text {
                parent.text = textView.text
            }
            textView.invalidateIntrinsicContentSize()
            textView.isScrollEnabled = PasteAwareComposerTextView.needsScroll(textView)
        }

        func textView(_ textView: UITextView, shouldChangeTextIn range: NSRange, replacementText text: String) -> Bool {
            // Return key (hardware or virtual): send when enterToSend is on,
            // otherwise let the newline through. Handles both keyboards in one
            // place — replaces the old onKeyPress + onChange newline hack.
            if text == "\n" {
                if parent.enterToSend {
                    if parent.canSend() {
                        parent.onSend()
                    }
                    return false
                }
                return true
            }
            return true
        }

        func textViewDidBeginEditing(_ textView: UITextView) {
            parent.isFocused.wrappedValue = true
        }

        func textViewDidEndEditing(_ textView: UITextView) {
            parent.isFocused.wrappedValue = false
        }
    }
}
