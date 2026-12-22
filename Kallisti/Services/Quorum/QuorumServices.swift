import AVFoundation
import Foundation
import os

// MARK: - Seams

/// Something that records the microphone and hands back finished audio chunks.
///
/// A protocol so the store can be driven by a fake in a test: a simulator has no
/// microphone, and the logic worth proving (state transitions, ordering, persistence) does
/// not need one.
@MainActor
protocol QuorumRecording: AnyObject {
    /// Input level in dBFS, for a meter. -160 is silence.
    var level: Float { get }
    /// Ask for microphone permission. True when recording is allowed.
    func requestPermission() async -> Bool
    /// Start recording. `onChunk` is called for each finished chunk, in order.
    /// `chunkSeconds` is how much audio goes into each one.
    func start(
        chunkSeconds: TimeInterval,
        onChunk: @escaping @MainActor (QuorumAudioChunk) -> Void,
        onEvent: @escaping @MainActor (QuorumRecorderEvent) -> Void
    ) throws
    func pause()
    func resume() throws
    /// Stop, and return the audio that had not yet been cut into a chunk.
    func stop() -> QuorumAudioChunk?
    func cancel()
}

/// Something that happened to the audio session that the operator should hear about.
enum QuorumRecorderEvent: Sendable, Equatable {
    /// A call, an alarm or another app took the microphone. Recording is paused.
    case interrupted
    /// Whatever interrupted has let go. `shouldResume` is the system's own hint that
    /// carrying on is expected (a finished call, a dismissed Siri), as opposed to another
    /// app having taken the microphone for good.
    case interruptionEnded(shouldResume: Bool)
    /// There is no microphone to record from and the engine could not be rebuilt.
    /// Recording is paused.
    case inputLost
}

@MainActor
protocol QuorumTranscribing: AnyObject {
    func transcribe(wavData: Data) async throws -> String
}

@MainActor
protocol QuorumSummarising: AnyObject {
    /// Ask the daemon's model for the answer to `prompt` and return its text. `model` is a
    /// provider-qualified id, or nil to follow the chat model.
    func answer(prompt: String, title: String, model: String?) async throws -> String
}

enum QuorumError: LocalizedError {
    case notPaired
    case chunkUnsent
    case summaryFailed(String)

    var errorDescription: String? {
        switch self {
        case .notPaired: "No daemon is paired, so there is nothing to transcribe or summarise with."
        case .chunkUnsent: "The daemon could not be reached for this stretch of audio."
        case let .summaryFailed(reason): "The summary turn failed: \(reason)"
        }
    }
}

// MARK: - Transcription

/// Sends meeting chunks to the daemon's existing clip endpoint (`POST /v1/transcribe`).
///
/// No new networking: this is the voice stack's own client, asked for one clip at a time.
@MainActor
final class QuorumTranscriptionService: QuorumTranscribing {
    private let daemon: DaemonASRService

    init(daemon: DaemonASRService) {
        self.daemon = daemon
    }

    func transcribe(wavData: Data) async throws -> String {
        try await daemon.transcribe(wavData: wavData)
    }
}

// MARK: - Summary turn

/// Asks the paired daemon for a summary as one turn.
///
/// The turn is sent with no conversation named and a title of its own, so it never lands in
/// the operator's open chat. It is read through the same `createTurn` and `events` the chat
/// uses; nothing here is a second protocol.
@MainActor
final class QuorumSummaryService: QuorumSummarising {
    private let clientProvider: @MainActor () -> ErisClient?

    init(clientProvider: @escaping @MainActor () -> ErisClient?) {
        self.clientProvider = clientProvider
    }

    func answer(prompt: String, title: String, model: String?) async throws -> String {
        guard let client = clientProvider() else { throw QuorumError.notPaired }
        let turn = try await client.createTurn(text: prompt, model: model, title: title)
        var text = ""
        let stream = await client.events(turnID: turn.jobID)
        for try await frame in stream {
            switch frame {
            case let .delta(chunk):
                text += chunk
            case let .done(final, _, _):
                return final.isEmpty ? text : final
            case let .error(error):
                throw QuorumError.summaryFailed(error.localizedDescription)
            case let .cancelled(reason):
                throw QuorumError.summaryFailed(reason ?? "the turn was cancelled")
            default:
                continue
            }
        }
        if !text.isEmpty { return text }
        throw QuorumError.summaryFailed("the turn ended with no answer")
    }
}

// MARK: - The recorder

/// Non-isolated sample accumulator the tap callback writes to from AVAudioEngine's realtime
/// thread. The owning recorder drains it on the main actor.
private final class QuorumTapAccumulator: @unchecked Sendable {
    private let lock = NSLock()
    private var samples: [Float] = []
    private var power: Float = -160

    func append(_ newSamples: [Float], power: Float) {
        lock.lock()
        samples.append(contentsOf: newSamples)
        self.power = power
        lock.unlock()
    }

    func drain() -> ([Float], Float) {
        lock.lock()
        let batch = samples
        let level = power
        samples.removeAll(keepingCapacity: true)
        lock.unlock()
        return (batch, level)
    }
}

/// Records the microphone for as long as a meeting runs, in the foreground, in the
/// background, behind another app, and across everything the audio system does to an engine.
///
/// It takes the technique of the voice stack's capture class and not its lifetime: that one
/// stops at 60 seconds and 10 MB because it records one utterance, and a meeting is not one.
/// Two guards carry over exactly, because both end in a dead app if they are missed:
///
///  - the tap callback is built by a `nonisolated static` function, so Swift 6 does not give
///    it main-actor isolation and trap on the realtime audio thread;
///  - a zero-rate or zero-channel input format is refused before `installTap`, which raises
///    an Objective-C exception that `do`/`catch` cannot see.
///
/// What keeps it alive while the operator does something else:
///
///  - the audio session is `.playAndRecord` with `.mixWithOthers`, and `audio` is in
///    UIBackgroundModes, so the recording continues when the screen locks or another app is
///    in front, and does not stop another app's music;
///  - the engine is torn down and rebuilt when the system changes its configuration - a
///    headset connecting, a different app taking the audio route, the chat screen's own
///    dictation or speech changing the session category - instead of silently stopping. The
///    chunker is re-created at the same point on the meeting's timeline, so the transcript
///    does not lose its place;
///  - a call or alarm pauses it and reports `interrupted`; when the system says the
///    interruption is over, `interruptionEnded` lets the store carry on without a tap.
@MainActor
final class QuorumAudioRecorder: QuorumRecording {
    enum RecorderError: LocalizedError {
        case noAudioInput
        var errorDescription: String? { "No microphone input is available." }
    }

    private let logger = Logger(subsystem: "net.fihonline.kallisti", category: "QuorumRecorder")

    private var chunkSeconds: TimeInterval = 20
    private var engine: AVAudioEngine?
    private var accumulator: QuorumTapAccumulator?
    private var chunker: QuorumAudioChunker?
    private var drainTask: Task<Void, Never>?
    private var onChunk: (@MainActor (QuorumAudioChunk) -> Void)?
    private var onEvent: (@MainActor (QuorumRecorderEvent) -> Void)?
    private var observers: [NSObjectProtocol] = []
    private var engineObserver: NSObjectProtocol?
    private var isRunning = false
    private var isPaused = false
    private var isRebuilding = false
    /// Seconds recorded so far across every engine this recording has used.
    private var timeline: TimeInterval = 0
    private(set) var level: Float = -160

    func requestPermission() async -> Bool {
        switch AVAudioApplication.shared.recordPermission {
        case .granted: return true
        case .denied: return false
        default:
            return await AVAudioApplication.requestRecordPermission()
        }
    }

    /// The tap callback. `nonisolated static` so it is not inferred `@MainActor` - see the
    /// type's comment. It copies the first channel out of the buffer and measures its level.
    private nonisolated static func makeTapHandler(
        accumulator: QuorumTapAccumulator
    ) -> @Sendable (AVAudioPCMBuffer, AVAudioTime) -> Void {
        return { buffer, _ in
            let frames = Int(buffer.frameLength)
            guard frames > 0, let channel = buffer.floatChannelData?[0] else {
                accumulator.append([], power: -160)
                return
            }
            let samples = Array(UnsafeBufferPointer(start: channel, count: frames))
            var sum: Float = 0
            for sample in samples { sum += sample * sample }
            let power = 10 * log10(sum / Float(frames) + 1e-10)
            accumulator.append(samples, power: power)
        }
    }

    // MARK: Lifecycle

    func start(
        chunkSeconds: TimeInterval,
        onChunk: @escaping @MainActor (QuorumAudioChunk) -> Void,
        onEvent: @escaping @MainActor (QuorumRecorderEvent) -> Void
    ) throws {
        if isRunning { cancel() }
        self.chunkSeconds = chunkSeconds
        self.onChunk = onChunk
        self.onEvent = onEvent
        timeline = 0
        isPaused = false

        try configureSession()
        do {
            try launchEngine(startOffset: 0)
        } catch {
            deactivateSession()
            throw error
        }
        isRunning = true
        registerObservers()
        drainTask = Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(100))
                guard let self else { return }
                self.drainOnce()
            }
        }
        logger.info("Quorum recording started")
    }

    func pause() {
        guard isRunning, !isPaused else { return }
        isPaused = true
        // Send what was captured before the pause so it is transcribed now, then let go of
        // the hardware: a paused meeting should not keep the microphone indicator lit, and an
        // interruption has already taken the microphone anyway.
        endEngine(emitTail: true)
        level = -160
    }

    func resume() throws {
        guard isRunning, isPaused else { return }
        try configureSession()
        try launchEngine(startOffset: timeline)
        isPaused = false
    }

    func stop() -> QuorumAudioChunk? {
        guard isRunning else { return nil }
        drainTask?.cancel()
        drainTask = nil
        let tail = endEngine(emitTail: false)
        finish()
        return tail
    }

    func cancel() {
        drainTask?.cancel()
        drainTask = nil
        _ = endEngine(emitTail: false)
        finish()
    }

    private func finish() {
        isRunning = false
        isPaused = false
        level = -160
        removeObservers()
        deactivateSession()
        onChunk = nil
        onEvent = nil
    }

    // MARK: Engine

    /// Build an engine on the current input, tap it, and start it. Throws before touching the
    /// audio graph when there is no usable input format.
    private func launchEngine(startOffset: TimeInterval) throws {
        let engine = AVAudioEngine()
        let format = engine.inputNode.outputFormat(forBus: 0)
        // installTap raises an Objective-C exception for a zero-rate or zero-channel format,
        // which terminates the app past any do/catch. That happens when permission is denied
        // or no input route is ready, so refuse it before touching the audio graph.
        guard format.sampleRate > 0, format.channelCount > 0 else {
            throw RecorderError.noAudioInput
        }
        let accumulator = QuorumTapAccumulator()
        engine.inputNode.installTap(
            onBus: 0, bufferSize: 1024, format: format,
            block: Self.makeTapHandler(accumulator: accumulator)
        )
        engine.prepare()
        do {
            try engine.start()
        } catch {
            engine.inputNode.removeTap(onBus: 0)
            throw error
        }
        self.engine = engine
        self.accumulator = accumulator
        self.chunker = QuorumAudioChunker(
            inputSampleRate: format.sampleRate, chunkSeconds: chunkSeconds, startOffset: startOffset
        )
        // The system stops an engine whose configuration changed under it. Without this the
        // recording would simply go quiet; with it the engine is rebuilt on the new route.
        engineObserver = NotificationCenter.default.addObserver(
            forName: .AVAudioEngineConfigurationChange, object: engine, queue: .main
        ) { [weak self] _ in
            Task { @MainActor [weak self] in self?.rebuild(reason: "engine configuration changed") }
        }
    }

    /// Take down the engine, optionally sending the audio not yet cut into a chunk.
    /// Returns that tail when `emitTail` is false so a stop can hand it back; with `emitTail`
    /// true it is delivered to `onChunk` and nil is returned.
    @discardableResult
    private func endEngine(emitTail: Bool) -> QuorumAudioChunk? {
        if let accumulator { drain(accumulator) }
        timeline = chunker?.totalSeconds ?? timeline
        let tail = chunker?.flush()
        if let engineObserver { NotificationCenter.default.removeObserver(engineObserver) }
        engineObserver = nil
        engine?.inputNode.removeTap(onBus: 0)
        engine?.stop()
        engine = nil
        accumulator = nil
        chunker = nil
        if emitTail {
            if let tail { onChunk?(tail) }
            return nil
        }
        return tail
    }

    /// Replace the engine while the meeting carries on.
    private func rebuild(reason: String) {
        guard isRunning, !isPaused, !isRebuilding else { return }
        isRebuilding = true
        defer { isRebuilding = false }
        logger.info("Rebuilding the audio engine: \(reason, privacy: .public)")
        endEngine(emitTail: true)
        do {
            try configureSession()
            try launchEngine(startOffset: timeline)
        } catch {
            logger.error("Could not rebuild the audio engine: \(error.localizedDescription, privacy: .public)")
            isPaused = true
            onEvent?(.inputLost)
        }
    }

    private func drainOnce() {
        guard let accumulator else { return }
        drain(accumulator)
    }

    private func drain(_ accumulator: QuorumTapAccumulator) {
        let (batch, power) = accumulator.drain()
        level = power
        guard !batch.isEmpty, var chunker else { return }
        let chunks = chunker.append(batch)
        self.chunker = chunker
        for chunk in chunks { onChunk?(chunk) }
    }

    // MARK: Audio session

    /// `.playAndRecord` with `.mixWithOthers`, so a meeting that runs beside a call or a
    /// music app does not kill the capture, and the session is held for the whole recording:
    /// `audio` is already in UIBackgroundModes, so the recording survives the screen locking.
    private func configureSession() throws {
        let session = AVAudioSession.sharedInstance()
        try session.setCategory(
            .playAndRecord,
            mode: .spokenAudio,
            options: [.allowBluetoothA2DP, .defaultToSpeaker, .mixWithOthers]
        )
        try session.setActive(true)
    }

    private func deactivateSession() {
        try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
    }

    // MARK: Interruptions and resets

    private func registerObservers() {
        removeObservers()
        let center = NotificationCenter.default
        observers.append(center.addObserver(
            forName: AVAudioSession.interruptionNotification, object: nil, queue: .main
        ) { [weak self] notification in
            let typeRaw = notification.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt
            let optionsRaw = notification.userInfo?[AVAudioSessionInterruptionOptionKey] as? UInt
            Task { @MainActor [weak self] in
                guard let self, let typeRaw,
                      let type = AVAudioSession.InterruptionType(rawValue: typeRaw) else { return }
                switch type {
                case .began:
                    guard self.isRunning, !self.isPaused else { return }
                    self.pause()
                    self.onEvent?(.interrupted)
                case .ended:
                    let shouldResume = optionsRaw
                        .map { AVAudioSession.InterruptionOptions(rawValue: $0).contains(.shouldResume) } ?? false
                    self.onEvent?(.interruptionEnded(shouldResume: shouldResume))
                @unknown default:
                    break
                }
            }
        })
        observers.append(center.addObserver(
            forName: AVAudioSession.mediaServicesWereResetNotification, object: nil, queue: .main
        ) { [weak self] _ in
            Task { @MainActor [weak self] in self?.rebuild(reason: "media services were reset") }
        })
    }

    private func removeObservers() {
        for observer in observers { NotificationCenter.default.removeObserver(observer) }
        observers.removeAll()
        if let engineObserver { NotificationCenter.default.removeObserver(engineObserver) }
        engineObserver = nil
    }
}
