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
    func start(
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
    /// The microphone that was recording went away (headset pulled). Recording is paused.
    case inputLost
}

@MainActor
protocol QuorumTranscribing: AnyObject {
    func transcribe(wavData: Data) async throws -> String
}

@MainActor
protocol QuorumSummarising: AnyObject {
    /// Ask the daemon's model for the answer to `prompt` and return its text.
    func answer(prompt: String, title: String) async throws -> String
}

enum QuorumError: LocalizedError {
    case notPaired
    case summaryFailed(String)

    var errorDescription: String? {
        switch self {
        case .notPaired: "No daemon is paired, so there is nothing to transcribe or summarise with."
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

    func answer(prompt: String, title: String) async throws -> String {
        guard let client = clientProvider() else { throw QuorumError.notPaired }
        let turn = try await client.createTurn(text: prompt, title: title)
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

/// Records the microphone for as long as a meeting runs.
///
/// It takes the technique of the voice stack's capture class and not its lifetime: that one
/// stops at 60 seconds and 10 MB because it records one utterance, and a meeting is not one.
/// Two guards carry over exactly, because both end in a dead app if they are missed:
///
///  - the tap callback is built by a `nonisolated static` function, so Swift 6 does not give
///    it main-actor isolation and trap on the realtime audio thread;
///  - a zero-rate or zero-channel input format is refused before `installTap`, which raises
///    an Objective-C exception that `do`/`catch` cannot see.
@MainActor
final class QuorumAudioRecorder: QuorumRecording {
    enum RecorderError: LocalizedError {
        case noAudioInput
        var errorDescription: String? { "No microphone input is available." }
    }

    private let logger = Logger(subsystem: "net.fihonline.kallisti", category: "QuorumRecorder")
    private let chunkSeconds: TimeInterval

    private var engine: AVAudioEngine?
    private var accumulator: QuorumTapAccumulator?
    private var chunker: QuorumAudioChunker?
    private var drainTask: Task<Void, Never>?
    private var onChunk: (@MainActor (QuorumAudioChunk) -> Void)?
    private var onEvent: (@MainActor (QuorumRecorderEvent) -> Void)?
    private var routeObserver: NSObjectProtocol?
    private var interruptionObserver: NSObjectProtocol?
    private var isRunning = false
    private(set) var level: Float = -160

    init(chunkSeconds: TimeInterval = 20) {
        self.chunkSeconds = chunkSeconds
    }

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

    func start(
        onChunk: @escaping @MainActor (QuorumAudioChunk) -> Void,
        onEvent: @escaping @MainActor (QuorumRecorderEvent) -> Void
    ) throws {
        if isRunning { cancel() }

        try configureSession()
        let engine = AVAudioEngine()
        let format = engine.inputNode.outputFormat(forBus: 0)
        // installTap raises an Objective-C exception for a zero-rate or zero-channel format,
        // which terminates the app past any do/catch. That happens when permission is denied
        // or no input route is ready, so refuse it before touching the audio graph.
        guard format.sampleRate > 0, format.channelCount > 0 else {
            deactivateSession()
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
            deactivateSession()
            throw error
        }

        self.engine = engine
        self.accumulator = accumulator
        self.chunker = QuorumAudioChunker(inputSampleRate: format.sampleRate, chunkSeconds: chunkSeconds)
        self.onChunk = onChunk
        self.onEvent = onEvent
        self.isRunning = true
        registerObservers()

        drainTask = Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(100))
                guard let self else { return }
                self.drain(accumulator)
            }
        }
        logger.info("Quorum recording started at \(format.sampleRate) Hz")
    }

    private func drain(_ accumulator: QuorumTapAccumulator) {
        let (batch, power) = accumulator.drain()
        level = power
        guard !batch.isEmpty, var chunker else { return }
        let chunks = chunker.append(batch)
        self.chunker = chunker
        for chunk in chunks { onChunk?(chunk) }
    }

    func pause() {
        guard isRunning else { return }
        // Take what the tap already holds so nothing before the pause is lost, then stop the
        // hardware: pausing the engine ends the microphone indicator, which a paused meeting
        // should not keep lit.
        if let accumulator { drain(accumulator) }
        engine?.pause()
        level = -160
    }

    func resume() throws {
        guard isRunning, let engine else { return }
        try configureSession()
        try engine.start()
    }

    func stop() -> QuorumAudioChunk? {
        guard isRunning else { return nil }
        drainTask?.cancel()
        drainTask = nil
        if let accumulator { drain(accumulator) }
        let last = chunker?.flush()
        teardown()
        return last
    }

    func cancel() {
        drainTask?.cancel()
        drainTask = nil
        teardown()
    }

    private func teardown() {
        engine?.inputNode.removeTap(onBus: 0)
        engine?.stop()
        engine = nil
        accumulator = nil
        chunker = nil
        isRunning = false
        level = -160
        removeObservers()
        deactivateSession()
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

    // MARK: Interruptions and routes

    private func registerObservers() {
        removeObservers()
        interruptionObserver = NotificationCenter.default.addObserver(
            forName: AVAudioSession.interruptionNotification, object: nil, queue: .main
        ) { [weak self] notification in
            let raw = notification.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt
            Task { @MainActor [weak self] in
                guard let self, let raw,
                      AVAudioSession.InterruptionType(rawValue: raw) == .began else { return }
                self.pause()
                self.onEvent?(.interrupted)
            }
        }
        routeObserver = NotificationCenter.default.addObserver(
            forName: AVAudioSession.routeChangeNotification, object: nil, queue: .main
        ) { [weak self] notification in
            let raw = notification.userInfo?[AVAudioSessionRouteChangeReasonKey] as? UInt
            Task { @MainActor [weak self] in
                guard let self, let raw,
                      AVAudioSession.RouteChangeReason(rawValue: raw) == .oldDeviceUnavailable else { return }
                self.pause()
                self.onEvent?(.inputLost)
            }
        }
    }

    private func removeObservers() {
        if let interruptionObserver { NotificationCenter.default.removeObserver(interruptionObserver) }
        if let routeObserver { NotificationCenter.default.removeObserver(routeObserver) }
        interruptionObserver = nil
        routeObserver = nil
    }
}
