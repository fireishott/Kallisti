import Foundation
import os

/// Coordinates a single job's SSE event stream with cursor-based resume.
/// Replaces the one-shot `streamJobEvents` that could not reconnect.
actor JobStreamCoordinator {
    /// Terminal payload extracted from the done event.
    ///
    /// @unchecked because messageJSON is [String: Any] which is not
    /// compiler-Sendable, but this type is only ever consumed on @MainActor
    /// via LiveHeraldClient.
    struct TerminalResult: @unchecked Sendable {
        let text: String?
        let reasoning: String?
        let promptTokens: Int?
        let completionTokens: Int?
        let totalTokens: Int?
        let contextWindow: Int?
        let contextUsed: Int?
        let error: String?
        let errorCategory: String?
        let errorAction: String?
        /// The serialized terminal message object from the `done` event's
        /// `message` field (a RelayMessage dict).  Carries the canonical
        /// server-assigned message ID and attachment metadata so
        /// LiveHeraldClient can reconstruct a complete Message instead of a
        /// text-only placeholder.
        let messageJSON: [String: Any]?
    }

    enum RunResult: Sendable {
        case completed(TerminalResult?)
        case failed(TerminalResult?)
        case cancelled
        case error(String)
    }
    private let logger = Logger(subsystem: "net.fihonline.kallisti", category: "JobStreamCoordinator")

    let jobId: UUID
    let conversationId: UUID
    let clientMessageId: UUID
    let placeholderId: UUID?

    private let apiClient: RelayAPIClient
    private let accessTokenProvider: @Sendable () async -> String?
    private let accessTokenRefresher: @Sendable () async -> String?
    private let jobStatusProvider: @Sendable (UUID) async -> JobStatusSnapshot?

    private(set) var lastAppliedSeq: Int = 0
    private var lastAttempt: Int = 0
    private var isCancelled = false
    private var backoffSeconds: TimeInterval = 1.0
    private static let maxBackoff: TimeInterval = 15.0
    private var pendingContextWindow: Int?
    private var pendingContextUsed: Int?
    private var pendingReasoning: String?
    /// Raw JSON dict of the terminal `message` field from the `done` event.
    /// Carries the canonical server-assigned message ID and attachment metadata.
    private var pendingTerminalMessageJSON: [String: Any]?

    /// Watchdog timeout in seconds. If no SSE data (including heartbeats)
    /// arrives within this window, the stream is considered dead.
    /// Set to 60s — large models can take 30-45s to load/prefill before the
    /// first token. The relay sends heartbeats during model loading; if those
    /// stop for 60s, the stream is genuinely dead.
    /// How long the stream may be silent before the coordinator reconnects.
    ///
    /// It has to be longer than the longest silent gap the daemon can produce. A
    /// command runs for as long as the daemon's command cap allows - two minutes -
    /// and emits nothing while it runs, so a sixty second watchdog read every long
    /// command as a dead stream and reconnected under it.
    ///
    /// A command has no way to report progress mid-flight, so this is a ceiling on
    /// how long the silence can last rather than a sign of trouble.
    private static let watchdogTimeoutSeconds: TimeInterval = 150.0
    private var lastSSEDataTime: Date = .distantPast

    struct JobStatusSnapshot: Sendable {
        let status: String
        let attempt: Int
        let lastSeq: Int
        let message: Message?
        let usage: TokenUsage?
        let context: ContextInfo?
    }

    init(
        jobId: UUID,
        conversationId: UUID,
        clientMessageId: UUID,
        placeholderId: UUID? = nil,
        apiClient: RelayAPIClient,
        accessTokenProvider: @escaping @Sendable () async -> String?,
        accessTokenRefresher: @escaping @Sendable () async -> String?,
        jobStatusProvider: @escaping @Sendable (UUID) async -> JobStatusSnapshot?
    ) {
        self.jobId = jobId
        self.conversationId = conversationId
        self.clientMessageId = clientMessageId
        self.placeholderId = placeholderId
        self.apiClient = apiClient
        self.accessTokenProvider = accessTokenProvider
        self.accessTokenRefresher = accessTokenRefresher
        self.jobStatusProvider = jobStatusProvider
    }

    func cancel() {
        isCancelled = true
    }

    /// Run the SSE stream with automatic reconnect on transport failure.
    /// Yields `StreamingUpdate` values to the caller's continuation.
    /// Returns a `RunResult` indicating how the stream ended.
    func run(
        continuation: AsyncStream<StreamingUpdate>.Continuation
    ) async -> RunResult {
        var didRetryUnauthorized = false

        while !isCancelled {
            let accessToken = await accessTokenProvider()
            let cursorString = lastAppliedSeq > 0 ? String(lastAppliedSeq) : nil

            do {
                let stream = apiClient.streamEvents(
                    path: "jobs/\(jobId.uuidString.lowercased())/events",
                    accessToken: accessToken,
                    lastEventID: cursorString
                )

                var gotAnyEvent = false
                var streamTimedOut = false
                lastSSEDataTime = Date()

                for try await sseEvent in stream {
                    if self.isCancelled || Task.isCancelled { return .cancelled }
                    gotAnyEvent = true

                    // Reset watchdog on ANY SSE data, including comments/heartbeats
                    lastSSEDataTime = Date()

                    // Snapshot lastAppliedSeq BEFORE parseEnvelope mutates it
                    let seqBefore = self.lastAppliedSeq

                    guard let envelope = self.parseEnvelope(from: sseEvent) else {
                        self.logger.debug("job=\(self.jobId.uuidString.prefix(8)) skipped event=\(sseEvent.event) id=\(sseEvent.id ?? "nil")")
                        continue
                    }

                    self.logger.debug("job=\(self.jobId.uuidString.prefix(8)) decoded seq=\(envelope.seq) type=\(envelope.type.rawValue) bytes=\(sseEvent.data.utf8.count)")

                    // Reject wrong-job events
                    guard envelope.jobId == self.jobId.uuidString.lowercased() else {
                        self.logger.warning("Rejecting event for wrong job: \(envelope.jobId)")
                        continue
                    }

                    // Detect seq gaps (only after first event — we don't know
                    // the relay's starting sequence number until we've seen one).
                    // Allow a gap of 1 extra seq to absorb jitter from rapid
                    // reasoning_delta bursts; a gap > 2 is a genuine loss.
                    // Never reconnect mid-reasoning: the facade's backlog replay
                    // would double-insert reasoning chunks and scramble bubble order.
                    let isReasoningActive = envelope.type == .reasoningDelta || self.lastAppliedSeq > 0
                    if seqBefore > 0 && envelope.seq > seqBefore + 2 && !isReasoningActive {
                        self.logger.warning("Seq gap detected: expected \(seqBefore + 1), got \(envelope.seq). Reconnecting.")
                        break  // Reconnect from lastAppliedSeq
                    }

                    // Skip duplicates (compare against snapshot, not mutated value).
                    guard Self.shouldApply(
                        seq: envelope.seq,
                        lastAppliedSeq: seqBefore,
                        isTerminal: envelope.type.isTerminal
                    ) else { continue }

                    self.lastAppliedSeq = envelope.seq
                    self.lastAttempt = envelope.attempt
                    self.backoffSeconds = 1.0  // Reset backoff on successful event

                    // Map envelope type to StreamingUpdate
                    if let update = self.mapToStreamingUpdate(envelope) {
                        self.logger.info("job=\(self.jobId.uuidString.prefix(8)) yield seq=\(envelope.seq) update=\(String(describing: update).prefix(40))")
                        continuation.yield(update)
                    }

                    // Terminal events end the stream
                    if envelope.type.isTerminal {
                        let terminalResult = self.extractTerminalResult(from: envelope)
                        switch envelope.type {
                        case .runCompleted: return .completed(terminalResult)
                        case .runFailed: return .failed(terminalResult)
                        case .runCancelled: return .cancelled
                        default: return .completed(terminalResult)
                        }
                    }
                }

                // Check if the stream was idle too long (heartbeat-aware watchdog).
                // If no SSE data arrived within the timeout, log and reconnect.
                let elapsed = Date().timeIntervalSince(lastSSEDataTime)
                if elapsed >= Self.watchdogTimeoutSeconds {
                    logger.warning("job=\(self.jobId.uuidString.prefix(8)) watchdog: no SSE data for \(elapsed)s, reconnecting")
                    streamTimedOut = true
                }

                // EOF without terminal event — check job status
                if gotAnyEvent {
                    continuation.yield(.reconnecting)
                }

                // Check authoritative job status
                if let status = await jobStatusProvider(jobId) {
                    switch status.status {
                    // Match the same terminal strings as settleAcceptedOutboxJob
                    // (ChatStore.swift:938) and pollJobUntilTerminal — the
                    // connector may return any of these depending on which
                    // fallback path answered the poll.
                    case "completed", "delivered", "succeeded", "success", "terminal":
                        // Build N+: pass the message from the job status
                        // response through so LiveHeraldClient doesn't have to
                        // reload the conversation (which may not have the
                        // message correlated by jobId yet).
                        let terminalResult = status.message.map { msg in
                            TerminalResult(
                                text: msg.content,
                                reasoning: msg.reasoning,
                                promptTokens: status.usage?.promptTokens,
                                completionTokens: status.usage?.completionTokens,
                                totalTokens: status.usage?.totalTokens,
                                contextWindow: status.context?.window,
                                contextUsed: status.context?.used,
                                error: nil,
                                errorCategory: nil,
                                errorAction: nil,
                                messageJSON: nil
                            )
                        }
                        return .completed(terminalResult)
                    case "failed":
                        return .failed(nil)
                    case "cancelled":
                        return .cancelled
                    case "queued", "running":
                        // Job is still live — reconnect with backoff
                        logger.info("Job \(self.jobId) still \(status.status), reconnecting after \(self.backoffSeconds)s")
                        try await Task.sleep(for: .seconds(backoffSeconds))
                        backoffSeconds = min(backoffSeconds * 2, Self.maxBackoff)
                        continue
                    default:
                        continuation.yield(.failed("Unexpected job status: \(status.status)"))
                        return .error("Unexpected job status: \(status.status)")
                    }
                } else if streamTimedOut {
                    // Watchdog fired and no job status available — reconnect
                    try await Task.sleep(for: .seconds(backoffSeconds))
                    backoffSeconds = min(backoffSeconds * 2, Self.maxBackoff)
                    continue
                } else {
                    continuation.yield(.failed("Could not fetch job status"))
                    return .error("Could not fetch job status")
                }

            } catch is CancellationError {
                return .cancelled
            } catch {
                // Transport or auth error
                if let clientError = error as? RelayAPIClient.ClientError {
                    if case .unauthorized = clientError {
                        if !didRetryUnauthorized {
                            didRetryUnauthorized = true
                            _ = await accessTokenRefresher()
                            continue
                        }
                    }
                }

                logger.error("SSE error for job \(self.jobId): \(error.localizedDescription)")
                continuation.yield(.reconnecting)
                try? await Task.sleep(for: .seconds(backoffSeconds))
                backoffSeconds = min(backoffSeconds * 2, Self.maxBackoff)
                continue
            }
        }
        return .cancelled
    }

    // MARK: - Parsing

    /// Extract terminal text from the `message` field, which may be either
    /// a plain string or a serialized message object with `text`/`content`/`role`.
    ///
    /// Build 23: canonical field is `message.text` (the connector/facade
    /// serializes RelayMessage where the text key is "text").  `message.content`
    /// and top-level `text` are compatibility fallbacks.
    static func parseTerminalText(from json: [String: Any]) -> String? {
        guard let messageField = json["message"] else {
            return json["text"] as? String
        }

        // Handle serialized message object
        if let messageDict = messageField as? [String: Any] {
            // Canonical: RelayMessage.text is serialized as "text"
            if let text = messageDict["text"] as? String {
                return text
            }
            // Compatibility: older relay versions used "content"
            if let content = messageDict["content"] as? String {
                return content
            }
        }

        // Handle legacy string form
        if let messageString = messageField as? String {
            return messageString
        }

        return json["text"] as? String
    }

    /// Extract terminal reasoning from the envelope, which may be a string
    /// or nested inside a reasoning object.
    static func parseTerminalReasoning(from json: [String: Any]) -> String? {
        guard let reasoningField = json["reasoning"] else { return nil }
        if let reasoningString = reasoningField as? String {
            return reasoningString
        }
        if let reasoningDict = reasoningField as? [String: Any],
           let content = reasoningDict["content"] as? String {
            return content
        }
        return nil
    }

    /// Parse an SSE event into a JobEventEnvelope.
    ///
    /// The relay's SSE wire format is:
    /// - `id:` = seq (integer)
    /// - `event:` = event type (text_delta, reasoning_delta, tool_activity, started, heartbeat, done, commentary)
    /// - `data:` = JSON payload (delta, label, status, message, usage, etc.)
    ///
    /// This is the canonical decoder for the relay→iOS contract. The relay strips
    /// the v2 envelope fields (contractVersion, jobId, conversationId, etc.) and
    /// sends only the payload in `data:`, with the type in `event:`.
    ///
    /// Whether an inbound event should be applied.
    ///
    /// The facade replays a job's backlog renumbered from 0 on every reconnect and
    /// ignores `Last-Event-ID`, so after a reconnect the terminal `done` arrives at
    /// a seq we have already applied. Dropping it as a duplicate leaves the stream
    /// hanging forever — the request never completes and no reply is ever shown —
    /// so terminal events are always applied.
    ///
    /// `lastAppliedSeq == 0` is the initial state: relays that number events from 0
    /// must not have their first event silently dropped.
    ///
    /// Added in B35 (`d7b6fe8`), reverted by the Build 41 refactor (`71884b9`),
    /// restored for 2.4.0. Covered by `JobStreamCoordinatorTests`.
    nonisolated static func shouldApply(seq: Int, lastAppliedSeq: Int, isTerminal: Bool) -> Bool {
        if isTerminal { return true }
        if lastAppliedSeq == 0 { return true }
        return seq > lastAppliedSeq
    }

    /// Returns `nil` for SSE comment keepalives (event == "comment" or empty data)
    /// without advancing the sequence counter.
    func parseEnvelope(from sseEvent: SSEEvent) -> JobEventEnvelope? {
        guard let data = sseEvent.data.data(using: .utf8) else { return nil }
        guard let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { return nil }

        let envelopeJobId = (json["jobId"] as? String).flatMap { $0.isEmpty ? nil : $0 }
            ?? self.jobId.uuidString.lowercased()

        let seq: Int
        if let idString = sseEvent.id, let parsedSeq = Int(idString) {
            seq = parsedSeq
        } else {
            seq = self.lastAppliedSeq + 1
        }

        // 2026-08-07: the connector's v3 envelope (_build_envelope,
        // connector commit 574c97b, 2026-08-04) nests every event's actual
        // content one level down under "payload" — {"type":..., "payload":
        // {"delta": "..."}} — but every case below used to read fields
        // (delta/label/status/text/message/...) directly off the top-level
        // envelope dict. That was never updated when the envelope format
        // changed, so every field read silently returned nil/default. Fall
        // back to json itself so any caller still sending a flat shape
        // (there are none today, but this keeps the change purely additive)
        // doesn't regress.
        let payloadJSON = (json["payload"] as? [String: Any]) ?? json

        let eventType: JobEventType
        let payload: JobEventPayload

        switch sseEvent.event {
        case "text.delta":
            eventType = .textDelta
            let delta = payloadJSON["delta"] as? String ?? ""
            payload = .textDelta(TextDeltaPayload(delta: delta, segmentId: ""))

        case "reasoning.delta":
            eventType = .reasoningDelta
            let delta = payloadJSON["delta"] as? String ?? ""
            payload = .reasoningDelta(ReasoningDeltaPayload(delta: delta, segmentId: ""))

        case "tool.progress":
            eventType = .toolProgress
            let label = payloadJSON["label"] as? String ?? "Working..."
            payload = .toolProgress(ToolProgressPayload(toolCallId: "", label: label))

        case "tool.started":
            eventType = .toolStarted
            let toolCallId = payloadJSON["tool_call_id"] as? String ?? ""
            let name = payloadJSON["name"] as? String ?? "tool"
            let args = payloadJSON["args"] as? String ?? ""
            payload = .toolStarted(ToolStartedPayload(toolCallId: toolCallId, name: name, args: args, emoji: payloadJSON["emoji"] as? String))

        case "tool.completed":
            eventType = .toolCompleted
            let toolCallId = payloadJSON["tool_call_id"] as? String ?? ""
            let output = payloadJSON["output"] as? String ?? ""
            payload = .toolCompleted(ToolCompletedPayload(toolCallId: toolCallId, output: output, isError: payloadJSON["is_error"] as? Bool ?? false, durationMs: payloadJSON["duration_ms"] as? Int))

        case "tool.output":
            eventType = .toolOutput
            let toolCallId = payloadJSON["tool_call_id"] as? String ?? payloadJSON["tool_id"] as? String ?? ""
            let chunk = payloadJSON["chunk"] as? String ?? payloadJSON["output"] as? String ?? ""
            payload = .toolOutput(ToolOutputPayload(toolCallId: toolCallId, chunk: chunk))

        case "approval.required":
            eventType = .approvalRequired
            let toolCallId = payloadJSON["tool_call_id"] as? String ?? ""
            let prompt = payloadJSON["prompt"] as? String ?? "Approval required"
            payload = .approvalRequired(ApprovalRequiredPayload(toolCallId: toolCallId, prompt: prompt))

        case "run.requeued":
            eventType = .runRequeued
            let fromAttempt = payloadJSON["from_attempt"] as? Int ?? 0
            let toAttempt = payloadJSON["to_attempt"] as? Int ?? 0
            payload = .runRequeued(RunRequeuedPayload(fromAttempt: fromAttempt, toAttempt: toAttempt))

        case "run.completed":
            // v3 terminal event — same payload shape as legacy "done" with status=completed
            if let msgDict = payloadJSON["message"] as? [String: Any] {
                self.pendingTerminalMessageJSON = msgDict
            }
            let status = payloadJSON["status"] as? String ?? "completed"
            eventType = .runCompleted
            let text = Self.parseTerminalText(from: payloadJSON) ?? ""
            let terminalReasoning = Self.parseTerminalReasoning(from: payloadJSON)
            let usageDict = payloadJSON["usage"] as? [String: Any]
            let usage = usageDict.map { Usage(
                promptTokens: $0["prompt_tokens"] as? Int,
                completionTokens: $0["completion_tokens"] as? Int,
                totalTokens: $0["total_tokens"] as? Int
            )}
            if let contextDict = payloadJSON["context"] as? [String: Any] {
                self.pendingContextWindow = contextDict["window"] as? Int
                self.pendingContextUsed = contextDict["used"] as? Int
            }
            if let reasoning = terminalReasoning {
                self.pendingReasoning = reasoning
            }
            payload = .runCompleted(RunCompletedPayload(messageId: "", text: text, usage: usage, diff: nil))

        case "run.failed":
            eventType = .runFailed
            let error = payloadJSON["error"] as? String ?? "Unknown error"
            let errorCategory = payloadJSON["errorCategory"] as? String
            let errorAction = payloadJSON["errorAction"] as? String
            payload = .runFailed(RunFailedPayload(
                error: error, retryable: false,
                errorCategory: errorCategory, errorAction: errorAction
            ))

        case "run.cancelled":
            eventType = .runCancelled
            let reason = payloadJSON["error"] as? String ?? "Cancelled"
            payload = .runCancelled(RunCancelledPayload(reason: reason))

        case "reconnecting":
            // D1/D2: Connector signals that the events stream closed without
            // run.completed — the run may still be executing.
            eventType = .runRequeued
            payload = .runRequeued(RunRequeuedPayload(fromAttempt: 0, toAttempt: 0))

        case "started":
            eventType = .runStarted
            let phase = json["phase"] as? String ?? "starting"
            payload = .runStarted(RunStartedPayload(phase: phase, attempt: 0))

        case "heartbeat":
            eventType = .commentary
            let phase = json["phase"] as? String ?? "unknown"
            payload = .commentary(CommentaryPayload(text: phase))

        case "done":
            let status = json["status"] as? String ?? "completed"
            // Capture the terminal message object so LiveHeraldClient can
            // reconstruct a complete Message with server-assigned ID and
            // attachment metadata (Build 23).
            if let msgDict = json["message"] as? [String: Any] {
                self.pendingTerminalMessageJSON = msgDict
            }
            switch status {
            case "completed":
                eventType = .runCompleted
                let text = Self.parseTerminalText(from: json) ?? ""
                // Extract terminal reasoning from the done payload so it survives
                // the SSE→client bridge. DeepSeek/Qwen models embed chain-of-thought
                // as <think> tags inline in the text; the relay may also return a
                // separate "reasoning" field or a reasoning object with a "content"
                // key. parseTerminalReasoning handles all three shapes.
                let terminalReasoning = Self.parseTerminalReasoning(from: json)
                let usageDict = json["usage"] as? [String: Any]
                let usage = usageDict.map { Usage(
                    promptTokens: $0["prompt_tokens"] as? Int,
                    completionTokens: $0["completion_tokens"] as? Int,
                    totalTokens: $0["total_tokens"] as? Int
                )}
                // Store context data and reasoning for later extraction
                if let contextDict = json["context"] as? [String: Any] {
                    self.pendingContextWindow = contextDict["window"] as? Int
                    self.pendingContextUsed = contextDict["used"] as? Int
                }
                if let reasoning = terminalReasoning {
                    self.pendingReasoning = reasoning
                }
                payload = .runCompleted(RunCompletedPayload(messageId: "", text: text, usage: usage, diff: nil))
            case "failed":
                eventType = .runFailed
                let error = json["error"] as? String ?? "Unknown error"
                let errorCategory = json["errorCategory"] as? String
                let errorAction = json["errorAction"] as? String
                payload = .runFailed(RunFailedPayload(
                    error: error, retryable: false,
                    errorCategory: errorCategory, errorAction: errorAction
                ))
            case "cancelled":
                eventType = .runCancelled
                let reason = json["error"] as? String ?? "Cancelled"
                payload = .runCancelled(RunCancelledPayload(reason: reason))
            default:
                return nil
            }

        case "comment":
            // SSE comment keepalive — do not advance sequence counter
            return nil

        default:
            return nil
        }

        return JobEventEnvelope(
            contractVersion: 1,
            jobId: envelopeJobId,
            conversationId: "",
            attempt: 0,
            seq: seq,
            type: eventType,
            timestamp: Date(),
            payload: payload
        )
    }

    private func mapToStreamingUpdate(_ envelope: JobEventEnvelope) -> StreamingUpdate? {
        switch envelope.type {
        case .runStarted:
            if case .runStarted(let payload) = envelope.payload {
                return .started(phase: payload.phase)
            }
            return .started(phase: "starting")
        case .textDelta:
            if case .textDelta(let payload) = envelope.payload {
                return .textDelta(payload.delta)
            }
            return nil
        case .reasoningDelta:
            if case .reasoningDelta(let payload) = envelope.payload {
                return .reasoningDelta(payload.delta)
            }
            return nil
        case .toolStarted:
            if case .toolStarted(let payload) = envelope.payload {
                return .toolStarted(ToolActivity(label: payload.args.isEmpty ? payload.name : payload.args, toolCallID: payload.toolCallId, name: payload.name, emoji: payload.emoji, argsPreview: payload.args))
            }
            return .toolActivity("Working...")
        case .toolProgress:
            if case .toolProgress(let payload) = envelope.payload {
                return .toolActivity(payload.label)
            }
            return .toolActivity("Working...")
        case .toolCompleted:
            if case .toolCompleted(let payload) = envelope.payload {
                return .toolCompleted(toolCallID: payload.toolCallId, resultPreview: payload.output, isError: payload.isError, durationMs: payload.durationMs)
            }
            return nil
        case .toolOutput:
            if case .toolOutput(let payload) = envelope.payload {
                return .toolOutput(toolCallID: payload.toolCallId, chunk: payload.chunk)
            }
            return nil
        case .commentary:
            return .heartbeat(phase: "commentary")
        case .approvalRequired:
            if case .approvalRequired(let payload) = envelope.payload {
                return .toolActivity(payload.prompt)
            }
            return .toolActivity("Approval needed")
        case .runCompleted:
            return nil
        case .runFailed:
            if case .runFailed(let payload) = envelope.payload {
                return .failed(payload.error, category: payload.errorCategory, action: payload.errorAction)
            }
            return .failed("Unknown error")
        case .runCancelled:
            return .cancelled
        case .runRequeued:
            return .reconnecting
        }
    }

    private func extractTerminalResult(from envelope: JobEventEnvelope) -> TerminalResult {
        // Snapshot the pending terminal message JSON captured in parseEnvelope
        // so LiveHeraldClient can reconstruct a complete Message with the
        // canonical server-assigned ID and attachment metadata (Build 23).
        let rawMessageJSON = pendingTerminalMessageJSON

        switch envelope.payload {
        case .runCompleted(let p):
            return TerminalResult(
                text: p.text,
                reasoning: pendingReasoning,
                promptTokens: p.usage?.promptTokens,
                completionTokens: p.usage?.completionTokens,
                totalTokens: p.usage?.totalTokens,
                contextWindow: pendingContextWindow,
                contextUsed: pendingContextUsed,
                error: nil,
                errorCategory: nil,
                errorAction: nil,
                messageJSON: rawMessageJSON
            )
        case .runFailed(let p):
            return TerminalResult(
                text: nil, reasoning: nil,
                promptTokens: nil, completionTokens: nil, totalTokens: nil,
                contextWindow: nil, contextUsed: nil,
                error: p.error, errorCategory: p.errorCategory, errorAction: p.errorAction,
                messageJSON: nil
            )
        case .runCancelled(let p):
            return TerminalResult(
                text: nil, reasoning: nil,
                promptTokens: nil, completionTokens: nil, totalTokens: nil,
                contextWindow: nil, contextUsed: nil,
                error: p.reason, errorCategory: nil, errorAction: nil,
                messageJSON: nil
            )
        default:
            return TerminalResult(
                text: nil, reasoning: nil,
                promptTokens: nil, completionTokens: nil, totalTokens: nil,
                contextWindow: nil, contextUsed: nil,
                error: nil, errorCategory: nil, errorAction: nil,
                messageJSON: nil
            )
        }
    }
}
