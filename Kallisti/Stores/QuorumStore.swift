import Foundation
import Observation
import UIKit
import os

/// The lifecycle of the meeting being recorded.
enum QuorumState: Equatable, Sendable {
    case idle
    case recording
    case paused
    /// The recording has ended and the summary is being made.
    case summarising
}

/// Owns the meeting in progress and the saved ones.
///
/// Audio comes in as chunks from a recorder, each chunk is transcribed by the daemon in the
/// order it was recorded, and when the meeting ends the transcript is saved first and
/// summarised second - so a summary that fails, or a daemon that is away, never costs the
/// transcript. Nothing here sends anything to anyone: the daemon is the phone's own paired
/// host, and the result is written to the phone.
@MainActor
@Observable
final class QuorumStore {
    private(set) var state: QuorumState = .idle
    private(set) var meetings: [QuorumMeeting] = []
    private(set) var activeMeeting: QuorumMeeting?
    private(set) var elapsed: TimeInterval = 0
    private(set) var level: Float = -160
    /// A refusal the operator can fix (no daemon paired, no speech engine configured,
    /// microphone denied). Same convention as the voice conversation store.
    var blockedReason: String?
    var statusMessage: String?
    var errorMessage: String?
    /// Meeting ids whose summary is being made right now, for a spinner.
    private(set) var summarisingIDs: Set<UUID> = []

    private let repository: QuorumRepository
    private let recorder: any QuorumRecording
    private let transcriber: any QuorumTranscribing
    private let summariser: any QuorumSummarising
    /// A reason the meeting cannot start, or nil. The container supplies "no daemon is paired".
    private let readiness: @MainActor () -> String?
    private let logger = Logger(subsystem: "net.fihonline.kallisti", category: "QuorumStore")

    private var chunkContinuation: AsyncStream<QuorumAudioChunk>.Continuation?
    private var consumerTask: Task<Void, Never>?
    private var tickTask: Task<Void, Never>?
    private var runStartedAt: Date?
    private var elapsedBeforeRun: TimeInterval = 0

    init(
        repository: QuorumRepository = QuorumRepository(),
        recorder: any QuorumRecording,
        transcriber: any QuorumTranscribing,
        summariser: any QuorumSummarising,
        readiness: @escaping @MainActor () -> String? = { nil }
    ) {
        self.repository = repository
        self.recorder = recorder
        self.transcriber = transcriber
        self.summariser = summariser
        self.readiness = readiness
    }

    // MARK: Derived

    var isMeetingActive: Bool { state != .idle }
    var canStartMeeting: Bool { state == .idle }
    var segments: [QuorumSegment] { activeMeeting?.transcript ?? [] }

    // MARK: Loading

    func load() async {
        do {
            try await repository.ensureDirectories()
            meetings = try await repository.loadMeetings()
        } catch {
            errorMessage = "Meetings could not be read: \(error.localizedDescription)"
        }
    }

    func meeting(id: UUID) -> QuorumMeeting? {
        meetings.first { $0.id == id }
    }

    // MARK: Recording

    func startMeeting() async {
        guard canStartMeeting else { return }
        errorMessage = nil
        statusMessage = nil
        if let reason = readiness() {
            blockedReason = reason
            return
        }
        blockedReason = nil

        guard await recorder.requestPermission() else {
            blockedReason = "Microphone access is off. Turn it on for Kallisti in Settings to record a meeting."
            return
        }

        let (stream, continuation) = AsyncStream<QuorumAudioChunk>.makeStream()
        chunkContinuation = continuation

        do {
            try recorder.start(
                onChunk: { [weak self] chunk in self?.chunkContinuation?.yield(chunk) },
                onEvent: { [weak self] event in self?.handle(event) }
            )
        } catch {
            chunkContinuation?.finish()
            chunkContinuation = nil
            errorMessage = error.localizedDescription
            return
        }

        let now = Date()
        activeMeeting = QuorumMeeting(title: Self.defaultTitle(for: now), startedAt: now)
        elapsed = 0
        elapsedBeforeRun = 0
        runStartedAt = now
        state = .recording
        startTicking()
        consumerTask = Task { [weak self] in
            for await chunk in stream {
                guard let self else { return }
                await self.transcribe(chunk)
            }
        }
    }

    func pause() {
        guard state == .recording else { return }
        recorder.pause()
        freezeClock()
        state = .paused
    }

    func resume() {
        guard state == .paused else { return }
        do {
            try recorder.resume()
        } catch {
            errorMessage = "Recording could not resume: \(error.localizedDescription)"
            return
        }
        statusMessage = nil
        runStartedAt = Date()
        state = .recording
    }

    /// Stop recording, save the transcript, then summarise it.
    func endMeeting() async {
        guard state == .recording || state == .paused else { return }
        let background = QuorumBackgroundTask.begin("quorum-end")
        defer { QuorumBackgroundTask.end(background) }

        freezeClock()
        tickTask?.cancel()
        tickTask = nil
        if let last = recorder.stop() {
            chunkContinuation?.yield(last)
        }
        chunkContinuation?.finish()
        chunkContinuation = nil
        // Wait for every chunk, in order, to come back from the daemon.
        await consumerTask?.value
        consumerTask = nil
        level = -160

        guard var meeting = activeMeeting else {
            state = .idle
            return
        }
        meeting.duration = elapsed
        activeMeeting = meeting
        await persist(meeting)
        guard !meeting.transcript.isEmpty else {
            statusMessage = "Nothing was transcribed, so there is nothing to summarise."
            finishActive(meeting)
            return
        }

        state = .summarising
        await runSummary(for: meeting.id, source: meeting)
        finishActive(activeMeeting ?? meeting)
    }

    private func finishActive(_ meeting: QuorumMeeting) {
        if let index = meetings.firstIndex(where: { $0.id == meeting.id }) {
            meetings[index] = meeting
        }
        activeMeeting = nil
        elapsed = 0
        state = .idle
    }

    // MARK: Chunks

    private func transcribe(_ chunk: QuorumAudioChunk) async {
        var attempts = 0
        while true {
            attempts += 1
            do {
                let text = try await transcriber.transcribe(wavData: chunk.wavData)
                if !text.isEmpty { append(text: text, at: chunk.startOffset) }
                return
            } catch let error as DaemonASRService.DaemonASRError {
                if case let .refused(status, _) = error {
                    switch status {
                    case 413:
                        // The chunker should never produce one this large. Record it, drop it,
                        // and keep the meeting going.
                        logger.error("chunk \(chunk.index) refused 413 stt_too_large at \(chunk.wavData.count) bytes")
                        return
                    case 503:
                        blockedReason = "The daemon has no speech engine configured, so a meeting cannot be transcribed. Set one up on the host, then start again."
                        stopForBlock()
                        return
                    case 400:
                        return                       // stt_empty: nothing in the clip, nothing to retry
                    default:
                        break
                    }
                }
                if error.isTransient, attempts < 3 {
                    try? await Task.sleep(for: .seconds(Double(attempts) * 2))
                    continue
                }
                reportChunkFailure(chunk, error)
                return
            } catch {
                if attempts < 3 {
                    try? await Task.sleep(for: .seconds(Double(attempts) * 2))
                    continue
                }
                reportChunkFailure(chunk, error)
                return
            }
        }
    }

    private func reportChunkFailure(_ chunk: QuorumAudioChunk, _ error: Error) {
        logger.error("chunk \(chunk.index) could not be transcribed: \(error.localizedDescription, privacy: .public)")
        statusMessage = "A stretch at \(QuorumClock.format(chunk.startOffset)) could not be transcribed."
    }

    private func append(text: String, at offset: TimeInterval) {
        guard var meeting = activeMeeting else { return }
        meeting.transcript.append(QuorumSegment(startOffset: offset, text: text))
        meeting.transcript.sort { $0.startOffset < $1.startOffset }
        activeMeeting = meeting
    }

    /// The daemon cannot transcribe at all: stop the recording and keep what there is.
    private func stopForBlock() {
        guard state == .recording || state == .paused else { return }
        _ = recorder.stop()
        chunkContinuation?.finish()
        chunkContinuation = nil
        freezeClock()
        tickTask?.cancel()
        tickTask = nil
        Task { [weak self] in
            guard let self, var meeting = self.activeMeeting else { return }
            meeting.duration = self.elapsed
            await self.persist(meeting)
            self.finishActive(meeting)
        }
    }

    private func handle(_ event: QuorumRecorderEvent) {
        guard state == .recording else { return }
        freezeClock()
        state = .paused
        switch event {
        case .interrupted:
            statusMessage = "Recording paused: something else took the microphone. Tap Resume when it is free."
        case .inputLost:
            statusMessage = "Recording paused: the microphone that was recording went away. Tap Resume to continue on the current one."
        }
    }

    // MARK: Summary

    /// Make, or re-make, the summary of a saved meeting.
    func summarise(meetingID: UUID) async {
        guard let found = latest(meetingID) else { return }
        await runSummary(for: meetingID, source: found)
    }

    private func runSummary(for id: UUID, source: QuorumMeeting) async {
        guard !source.transcript.isEmpty else { return }
        summarisingIDs.insert(id)
        defer { summarisingIDs.remove(id) }
        let prompt = QuorumSummaryPrompt.build(for: source)
        do {
            let answer = try await summariser.answer(prompt: prompt, title: "Quorum: \(source.title)")
            guard let parsed = QuorumSummaryParser.parse(answer) else {
                // Not the agreed shape. Keep the transcript, leave the summary empty, and let
                // the operator ask again. Guessing a shape would invent a record.
                statusMessage = "The summary came back in a shape that could not be read. The transcript is kept; tap Summarise to try again."
                return
            }
            var updated = latest(id) ?? source
            updated.summary = parsed.summary.isEmpty ? nil : parsed.summary
            updated.decisions = parsed.decisions
            updated.actionItems = parsed.actionItems
            updated.followUps = parsed.followUps
            if let title = parsed.title, updated.title == Self.defaultTitle(for: updated.startedAt) {
                updated.title = title
            }
            store(updated)
            await persist(updated)
            statusMessage = nil
        } catch {
            logger.error("summary failed: \(error.localizedDescription, privacy: .public)")
            statusMessage = "The summary could not be made: \(error.localizedDescription). The transcript is kept; tap Summarise to try again."
        }
    }

    private func latest(_ id: UUID) -> QuorumMeeting? {
        if activeMeeting?.id == id { return activeMeeting }
        return meeting(id: id)
    }

    private func store(_ meeting: QuorumMeeting) {
        if activeMeeting?.id == meeting.id { activeMeeting = meeting }
        if let index = meetings.firstIndex(where: { $0.id == meeting.id }) {
            meetings[index] = meeting
        }
    }

    // MARK: Editing

    func rename(id: UUID, to title: String) async {
        guard var found = latest(id) else { return }
        let trimmed = title.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, trimmed != found.title else { return }
        found.title = trimmed
        store(found)
        await persist(found)
    }

    func delete(id: UUID) async {
        do {
            try await repository.delete(id: id)
            meetings.removeAll { $0.id == id }
        } catch {
            errorMessage = "The meeting could not be deleted: \(error.localizedDescription)"
        }
    }

    // MARK: Persistence

    private func persist(_ meeting: QuorumMeeting) async {
        do {
            try await repository.upsert(meeting)
            if let index = meetings.firstIndex(where: { $0.id == meeting.id }) {
                meetings[index] = meeting
            } else {
                meetings.insert(meeting, at: 0)
            }
            meetings.sort { $0.startedAt > $1.startedAt }
        } catch {
            errorMessage = "The meeting could not be saved: \(error.localizedDescription)"
        }
    }

    // MARK: Clock

    private func startTicking() {
        tickTask?.cancel()
        tickTask = Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(500))
                guard let self else { return }
                self.tick()
            }
        }
    }

    private func tick() {
        level = recorder.level
        if let runStartedAt, state == .recording {
            elapsed = elapsedBeforeRun + Date().timeIntervalSince(runStartedAt)
        }
    }

    private func freezeClock() {
        if let runStartedAt {
            elapsedBeforeRun += Date().timeIntervalSince(runStartedAt)
            elapsed = elapsedBeforeRun
        }
        runStartedAt = nil
    }

    static func defaultTitle(for date: Date) -> String {
        "Meeting " + date.formatted(date: .abbreviated, time: .shortened)
    }
}

// MARK: - Background time

/// Keeps the app alive long enough to finish sending the last chunk and saving, when the
/// operator ends a meeting and locks the phone.
@MainActor
enum QuorumBackgroundTask {
    static func begin(_ name: String) -> UIBackgroundTaskIdentifier {
        UIApplication.shared.beginBackgroundTask(withName: name, expirationHandler: nil)
    }

    static func end(_ identifier: UIBackgroundTaskIdentifier) {
        guard identifier != .invalid else { return }
        UIApplication.shared.endBackgroundTask(identifier)
    }
}

private extension DaemonASRService.DaemonASRError {
    /// A failure worth trying again: the network, or a 5xx from the speech engine.
    var isTransient: Bool {
        switch self {
        case .unreachable: true
        case let .refused(status, _): status >= 500
        default: false
        }
    }
}
