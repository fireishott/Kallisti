import Foundation

// MARK: - Routes

/// One route on the Kallisti-Eris device listener.
///
/// The paths are literals from `crates/eris-host/src/device/mod.rs`
/// (`ROUTE_PAIR`, `ROUTE_REFRESH`, `ROUTE_TURNS`, `ROUTE_EVENTS`,
/// `ROUTE_CANCEL`, `ROUTE_SESSION`, `ROUTE_PROJECTS`, `ROUTE_CONVERSATIONS`,
/// `ROUTE_CONVERSATION`, `ROUTE_CONVERSATION_CLEAR`, `ROUTE_SETTINGS`). Every one
/// of them lives under `/v1`; the listener answers a typed 404 for anything else,
/// so a path typo is a hard failure rather than a fallback surprise.
enum ErisRoute: Equatable, Sendable {
    /// `POST /v1/pair` - redeem a pairing code.
    case pair
    /// `POST /v1/token/refresh` - trade a refresh token for an access token.
    case tokenRefresh
    /// `POST /v1/turns` - queue one turn.
    case turns
    /// `GET /v1/turns/{id}/events` - the SSE stream for one job.
    case events(turnID: String)
    /// `POST /v1/turns/{id}/cancel` - stop a running turn.
    case cancel(turnID: String)
    /// `GET /v1/sessions/{id}` - the snapshot a `buffer_miss` points at.
    case session(sessionID: String)
    /// `GET /v1/conversations` - the newest conversations, newest first.
    case conversations
    /// `POST /v1/conversations` - start an empty conversation.
    ///
    /// A case of its own because the router binds two verbs to one path and
    /// [`method`] is total: one case, one verb.
    case createConversation
    /// `GET /v1/conversations/{id}` - one conversation and its transcript.
    case conversation(conversationID: String)
    /// `PATCH /v1/conversations/{id}` - rename one conversation.
    case renameConversation(conversationID: String)
    /// `DELETE /v1/conversations/{id}` - delete one conversation and its rows.
    case deleteConversation(conversationID: String)
    /// `GET /v1/attachments/{id}` - the bytes of one file a turn attached.
    case attachment(attachmentID: String)
    /// `POST /v1/attachments` - take the bytes, hand back an id.
    case uploadAttachment
    /// `GET /v1/cron` - the daemon's schedules. Admin scope.
    case cron
    /// `PATCH /v1/cron/{id}` - turn one schedule on or off. Admin scope.
    case updateCron(id: String)
    /// `DELETE /v1/cron/{id}` - delete one schedule. Admin scope.
    case deleteCron(id: String)
    /// `GET /v1/subagents` - the children this daemon has run, newest first.
    case subagents
    /// `GET /v1/skills` - the daemon's skill catalogue. Admin scope.
    case skills
    /// `POST /v1/skills/audit` - audit the library and open a report session.
    case skillAudit
    /// `GET /v1/gw/update/check` - is there a newer build. Admin scope.
    case updateCheck
    /// `POST /v1/rpc` - the envelope every method speaks.
    case rpc
    /// `POST /v1/turns/{id}/answer` - settle the question a turn is parked on.
    ///
    /// A parked turn blocks its thread until somebody answers, so a phone that can see
    /// the question and not answer it leaves the turn waiting out its deadline while the
    /// operator believes they replied. That is what happened: the protocol carried a
    /// silent default for this and the real client never overrode it.
    case turnAnswer(turnID: String)
    /// `POST /v1/gw/update/apply` - install the available build.
    case updateApply
    /// `GET /v1/gw/update/progress` - how that install is going.
    case updateProgress
    /// `GET /v1/gw/health` - the daemon's own health. Admin scope.
    case gatewayHealth
    /// `GET /v1/diagnostics` - the recent-events ring. Admin scope.
    case diagnostics
    /// `POST /v1/conversations/{id}/clear` - drop that conversation's messages.
    case clearConversation(conversationID: String)
    /// `POST /v1/conversations/{id}/compress` - summarise now instead of waiting for
    /// the planner to decide the window is full.
    case compressConversation(conversationID: String)
    /// `GET /v1/settings` - the operator-facing settings snapshot.
    case settings
    /// `POST /v1/settings` - change a subset of those settings.
    case updateSettings
    /// `GET /v1/projects` - the names a conversation's `project_id` points at.
    case projects
    /// `GET /v1/approvals` - the calls parked for a person, newest first.
    case approvals
    /// `POST /v1/approvals/{id}/decide` - settle one, and run it when approved.
    case decideApproval(approvalID: String)
    /// `POST /v1/device/sensor/location` - deliver one location sample.
    case sensorLocation
    /// `POST /v1/device/sensor/health` - deliver a batch of health samples.
    case sensorHealth
    /// `GET /v1/device/health/latest` - the newest metric per tracked kind.
    case healthLatest
    /// `GET /v1/device/location` - the most recent location the daemon holds.
    case location
    /// `GET /v1/inbox` - list the device's inbox items.
    case inbox
    /// `POST /v1/inbox/{item_id}/action` - act on one inbox item.
    case inboxAction(itemID: String)
    /// `GET /v1/notes` - list the device's notes.
    case notes
    /// `POST /v1/notes` - create a note.
    case createNote
    /// `GET /v1/notes/{note_id}` - one note.
    case noteDetail(noteID: String)
    /// `PATCH /v1/notes/{note_id}` - update a note's metadata (If-Match gated).
    case updateNote(noteID: String)
    /// `DELETE /v1/notes/{note_id}` - delete a note.
    case deleteNote(noteID: String)
    /// `GET /v1/talk/readiness` - the voice lane's placeholder readiness probe.
    case talkReadiness
    /// `GET /v1/models` - the pin, the probed catalogue and the providers.
    case models
    /// `POST /v1/models` - pin the default model.
    case setModel
    /// `GET /v1/aux` - the auxiliary roles and the ids a picker may choose.
    case aux
    /// `POST /v1/aux` - pin one auxiliary role.
    case setAux

    /// The request path, with ids percent-encoded so one id cannot escape its
    /// path segment.
    var path: String {
        switch self {
        case .pair:
            return "/v1/pair"
        case .tokenRefresh:
            return "/v1/token/refresh"
        case .turns:
            return "/v1/turns"
        case .events(let turnID):
            return "/v1/turns/\(Self.segment(turnID))/events"
        case .cancel(let turnID):
            return "/v1/turns/\(Self.segment(turnID))/cancel"
        case .session(let sessionID):
            return "/v1/sessions/\(Self.segment(sessionID))"
        case .conversations, .createConversation:
            return "/v1/conversations"
        case .conversation(let conversationID),
             .renameConversation(let conversationID),
             .deleteConversation(let conversationID):
            return "/v1/conversations/\(Self.segment(conversationID))"
        case .attachment(let attachmentID):
            return "/v1/attachments/\(Self.segment(attachmentID))"
        case .uploadAttachment:
            return "/v1/attachments"
        case .cron:
            return "/v1/cron"
        case .updateCron(let id), .deleteCron(let id):
            return "/v1/cron/\(Self.segment(id))"
        case .subagents:
            return "/v1/subagents"
        case .skills:
            return "/v1/skills"
        case .skillAudit:
            return "/v1/skills/audit"
        case .updateCheck:
            return "/v1/gw/update/check"
        case .rpc:
            return "/v1/rpc"
        case .turnAnswer(let turnID):
            return "/v1/turns/\(Self.segment(turnID))/answer"
        case .updateApply:
            return "/v1/gw/update/apply"
        case .updateProgress:
            return "/v1/gw/update/progress"
        case .gatewayHealth:
            return "/v1/gw/health"
        case .diagnostics:
            return "/v1/diagnostics"
        case .clearConversation(let conversationID):
            return "/v1/conversations/\(Self.segment(conversationID))/clear"
        case .compressConversation(let conversationID):
            return "/v1/conversations/\(Self.segment(conversationID))/compress"
        case .settings, .updateSettings:
            return "/v1/settings"
        case .projects:
            return "/v1/projects"
        case .approvals:
            return "/v1/approvals"
        case .decideApproval(let approvalID):
            return "/v1/approvals/\(Self.segment(approvalID))/decide"
        case .sensorLocation:
            return "/v1/device/sensor/location"
        case .sensorHealth:
            return "/v1/device/sensor/health"
        case .healthLatest:
            return "/v1/device/health/latest"
        case .location:
            return "/v1/device/location"
        case .inbox:
            return "/v1/inbox"
        case .inboxAction(let itemID):
            return "/v1/inbox/\(Self.segment(itemID))/action"
        case .notes, .createNote:
            return "/v1/notes"
        case .noteDetail(let noteID):
            return "/v1/notes/\(Self.segment(noteID))"
        case .updateNote(let noteID):
            return "/v1/notes/\(Self.segment(noteID))"
        case .deleteNote(let noteID):
            return "/v1/notes/\(Self.segment(noteID))"
        case .talkReadiness:
            return "/v1/talk/readiness"
        case .models, .setModel:
            return "/v1/models"
        case .aux, .setAux:
            return "/v1/aux"
        }
    }

    /// The HTTP method the daemon's router binds this path to.
    var method: String {
        switch self {
        case .events, .session, .conversations, .conversation, .settings, .projects, .approvals,
             .cron, .subagents, .skills, .updateCheck, .gatewayHealth, .diagnostics, .updateProgress, .attachment,
             .healthLatest, .location, .inbox, .notes, .noteDetail, .talkReadiness,
             .models, .aux:
            return "GET"
        case .pair, .tokenRefresh, .turns, .cancel, .createConversation, .clearConversation,
             .compressConversation, .updateSettings, .rpc, .updateApply,
             .skillAudit, .uploadAttachment,
             .decideApproval, .sensorLocation, .sensorHealth, .inboxAction, .createNote,
             .setModel, .setAux, .turnAnswer:
            return "POST"
        case .updateNote, .updateCron, .renameConversation:
            return "PATCH"
        case .deleteNote, .deleteCron, .deleteConversation:
            return "DELETE"
        }
    }

    /// Percent-encode one path segment, leaving unreserved characters alone.
    static func segment(_ value: String) -> String {
        var allowed = CharacterSet.alphanumerics
        allowed.insert(charactersIn: "-._~")
        return value.addingPercentEncoding(withAllowedCharacters: allowed) ?? value
    }
}

// MARK: - Client

/// The Kallisti-Eris device transport.
///
/// Foundation only: no UIKit, no app types, so this layer can be exercised with
/// an injected `URLSession` and an in-memory token store. An actor because every
/// call mutates or reads the stored pair (a 401 refresh rewrites it while other
/// calls may be in flight).
actor ErisClient {
    /// How much of a non-2xx body is read to recover `{code,message}`.
    private static let maximumErrorBodyBytes = 64 * 1024

    /// The device listener base URL, e.g. `http://192.168.1.20:7341`.
    private let baseURL: URL
    /// The session requests go through. Injected so tests never touch a socket.
    private let session: URLSession
    /// Where the bearer and refresh token live.
    private let tokenStore: any ErisTokenStoring

    /// Build a client for one listener.
    init(baseURL: URL, tokenStore: any ErisTokenStoring, session: URLSession = .shared) {
        self.baseURL = baseURL
        self.tokenStore = tokenStore
        self.session = session
    }

    // MARK: Routes

    /// Join a route path onto a base URL.
    ///
    /// String concatenation rather than `URLComponents`: the route paths already
    /// carry percent-escaped ids, and re-encoding them through a path component
    /// would double-escape `%`.
    static func url(baseURL: URL, route: ErisRoute) throws -> URL {
        var base = baseURL.absoluteString
        if base.hasSuffix("/") { base = String(base.dropLast()) }
        // The onboarding field is a relay URL, and a relay URL ends in `/v1`.
        // The device listener already serves `/v1`, so drop one trailing
        // segment instead of producing `/v1/v1/pair`.
        if base.hasSuffix("/v1") { base = String(base.dropLast(3)) }
        let trimmed = base
        guard let url = URL(string: trimmed + route.path) else {
            throw ErisError.invalidBaseURL(base)
        }
        return url
    }

    /// The URL this client would call for a route.
    func url(for route: ErisRoute) throws -> URL {
        try Self.url(baseURL: baseURL, route: route)
    }

    // MARK: Pairing

    /// `POST /v1/pair` - redeem a single-use pairing code.
    ///
    /// The daemon answers `201` with `{ok, access_token, refresh_token,
    /// device_id, scopes, expires_at}` and binds the pair to this device. The
    /// pair is stored before it is returned, so a caller that crashes between the
    /// response and the next screen has not lost the only refresh token.
    func pair(code: String, deviceName: String) async throws -> ErisTokenPair {
        let trimmedCode = code.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedCode.isEmpty else {
            throw ErisError.server(
                status: 401,
                code: "pairing_code_invalid",
                message: "a pairing code is required"
            )
        }
        var form = ["code": trimmedCode]
        let name = deviceName.trimmingCharacters(in: .whitespacesAndNewlines)
        if !name.isEmpty {
            form["device_name"] = name
        }
        let data = try await sendAnonymous(route: .pair, form: form)
        let tokens = try decode(ErisTokenPair.self, from: data)
        try await tokenStore.save(ErisStoredTokens(baseURL: baseURL, tokens: tokens))
        return tokens
    }

    /// `POST /v1/token/refresh` - one fresh access token.
    ///
    /// The daemon does not rotate the refresh token on this route, so the stored
    /// pair keeps the refresh token it already had and only the access half is
    /// replaced.
    /// The refresh in flight, if one is. Two calls arriving together each rotated
    /// the family, and the loser of that race presented a token the winner had
    /// already retired: the app read that as "pair me again".
    private var refreshInFlight: Task<ErisTokenPair, Error>?

    func refresh() async throws -> ErisTokenPair {
        if let inFlight = refreshInFlight {
            return try await inFlight.value
        }
        let task = Task { try await self.performRefresh() }
        refreshInFlight = task
        defer { refreshInFlight = nil }
        return try await task.value
    }

    private func performRefresh() async throws -> ErisTokenPair {
        guard let stored = try await tokenStore.load() else {
            throw ErisError.missingToken
        }
        guard let refreshToken = stored.refreshToken, !refreshToken.isEmpty else {
            throw ErisError.missingToken
        }
        let data = try await sendAnonymous(route: .tokenRefresh, form: ["refresh_token": refreshToken])
        let fresh = try decode(ErisTokenPair.self, from: data)
        let merged = stored.tokens.mergingRefreshResponse(fresh)
        try await tokenStore.save(ErisStoredTokens(baseURL: baseURL, tokens: merged))
        return merged
    }

    // MARK: Turns

    /// `POST /v1/turns` - queue one turn and take the `202`.
    ///
    /// The response arrives before the provider is called, so this returns as
    /// soon as the job exists; the text comes from `events(turnID:)`.
    ///
    /// `conversation` is the optional field the handler reads to make this turn a
    /// transcript row pair instead of a session of its own. A conversation id the
    /// daemon does not hold is refused here, before anything is written, so a
    /// refused turn never leaves half a conversation behind.
    /// The daemon's own health: ready, version, unit, uptime, work in flight.
    func gatewayHealth() async throws -> ErisGatewayHealth {
        let data = try await send(route: .gatewayHealth, form: nil)
        return try decode(ErisGatewayHealth.self, from: data)
    }

    /// The recent-events ring behind the Logs screen.
    func diagnosticsBundle() async throws -> ErisDiagnostics {
        let data = try await send(route: .diagnostics, form: nil)
        return try decode(ErisDiagnostics.self, from: data)
    }

    /// Round trip to the daemon, in milliseconds.
    ///
    /// Measured with the RPC `ping`, which does nothing but answer, so the number is
    /// transport and not work.
    func pingLatencyMs() async -> Int? {
        guard let base = try? await authorizedRequest(
            route: .rpc,
            form: nil,
            accept: "application/json"
        ) else { return nil }
        var request = base
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try? JSONSerialization.data(
            withJSONObject: ["method": "ping", "params": [:]]
        )
        let started = DispatchTime.now()
        guard let (data, response) = try? await perform(request),
              (200..<300).contains(Self.status(of: response)),
              (try? decode(ErisRPCAnswer.self, from: data)) != nil
        else { return nil }
        let elapsed = DispatchTime.now().uptimeNanoseconds - started.uptimeNanoseconds
        return Int(elapsed / 1_000_000)
    }

    /// Start the update the check offered.
    func updateApply() async throws {
        _ = try await send(route: .updateApply, form: ["target": "eris"])
    }

    /// How the install is going, as the daemon words it.
    func updateProgress() async throws -> String {
        let data = try await send(route: .updateProgress, form: nil)
        struct Body: Decodable {
            struct Data: Decodable {
                let state: String?
                let percent: Int?
                let message: String?
            }
            let data: Data?
        }
        let body = try decode(Body.self, from: data)
        if let message = body.data?.message, !message.isEmpty { return message }
        if let state = body.data?.state {
            if let percent = body.data?.percent { return "\(state) (\(percent)%)" }
            return state
        }
        return "working"
    }

    /// The settings record as flat key/value pairs, so an editor can show every
    /// field the daemon has rather than the handful this client models.
    func settingsFields() async throws -> [String: String] {
        let data = try await send(route: .settings, form: nil)
        guard let object = try JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            return [:]
        }
        // `capabilities` is the daemon's whole published record: every field with its
        // label, group, type and current value. Falling back to the top-level scalars
        // would show a fraction of it.
        var fields: [String: String] = [:]
        if let capabilities = object["capabilities"] as? [[String: Any]] {
            for capability in capabilities {
                guard let key = capability["key"] as? String else { continue }
                guard let raw = capability["value"] else { continue }
                if let text = raw as? String { fields[key] = text }
                else if let number = raw as? NSNumber { fields[key] = number.stringValue }
                else if raw is NSNull { fields[key] = "" }
            }
        }
        if fields.isEmpty {
            for (key, value) in object {
                switch value {
                case let text as String: fields[key] = text
                case let number as NSNumber: fields[key] = number.stringValue
                default: break
                }
            }
        }
        fields.removeValue(forKey: "ok")
        return fields
    }

    /// The labels and groups behind each field, so the editor can annotate lines.
    func settingsLabels() async throws -> [String: String] {
        let data = try await send(route: .settings, form: nil)
        guard let object = try JSONSerialization.jsonObject(with: data) as? [String: Any],
              let capabilities = object["capabilities"] as? [[String: Any]]
        else { return [:] }
        var labels: [String: String] = [:]
        for capability in capabilities {
            guard let key = capability["key"] as? String else { continue }
            let label = capability["label"] as? String ?? key
            let group = capability["group"] as? String ?? ""
            labels[key] = group.isEmpty ? label : "\(group) - \(label)"
        }
        return labels
    }

    /// Write settings. The daemon ignores keys it does not own and names what it
    /// accepted, so a stale editor cannot corrupt the record.
    func updateSettings(_ fields: [String: String]) async throws {
        guard !fields.isEmpty else { return }
        var request = try await authorizedRequest(
            route: .updateSettings,
            form: nil,
            accept: "application/json"
        )
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try JSONSerialization.data(withJSONObject: fields)
        let (data, response) = try await perform(request)
        let status = Self.status(of: response)
        guard (200..<300).contains(status) else {
            throw Self.serverError(status: status, data: data)
        }
    }

    /// One job's state, over the RPC envelope.
    func jobState(_ daemonJobID: String) async throws -> ErisTurnState {
        guard let base = try? await authorizedRequest(
            route: .rpc,
            form: nil,
            accept: "application/json"
        ) else {
            throw ErisError.server(status: 0, code: "not_connected", message: "no daemon paired")
        }
        var request = base
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try? JSONSerialization.data(withJSONObject: [
            "method": "turn.state",
            "params": ["job_id": daemonJobID],
        ])
        let (data, response) = try await perform(request)
        let status = Self.status(of: response)
        guard (200..<300).contains(status) else {
            throw Self.serverError(status: status, data: data)
        }
        struct Envelope: Decodable { let result: ErisTurnState? }
        guard let envelope = try? decode(Envelope.self, from: data), let result = envelope.result else {
            throw ErisError.server(status: status, code: "no_result", message: "the daemon returned no result")
        }
        return result
    }

    /// Whether the daemon has a newer build, and what it says about it.
    func updateCheck() async throws -> ErisUpdateCheck {
        let data = try await send(route: .updateCheck, form: nil)
        return try decode(ErisUpdateCheck.self, from: data)
    }

    /// The daemon's schedules.
    ///
    /// Admin scope: a phone paired without administration is refused, and the
    /// refusal is the daemon's own sentence rather than an empty list.
    func cronJobs() async throws -> [ErisCronJob] {
        let data = try await send(route: .cron, form: nil)
        struct Body: Decodable { let jobs: [ErisCronJob] }
        return try decode(Body.self, from: data).jobs
    }

    /// Create one schedule. The daemon parses the expression before it stores
    /// anything, so a schedule that would never fire is refused here.
    func createCronJob(name: String, schedule: String, prompt: String) async throws -> ErisCronJob {
        let data = try await send(
            route: .cron,
            form: ["name": name, "schedule": schedule, "prompt": prompt]
        )
        struct Body: Decodable { let job: ErisCronJob }
        return try decode(Body.self, from: data).job
    }

    /// Turn one schedule on or off, and return the row as stored.
    func setCronJobEnabled(id: String, enabled: Bool) async throws -> ErisCronJob {
        struct Patch: Encodable { let enabled: Bool }
        struct Body: Decodable { let job: ErisCronJob }
        let body: Body = try await sendJSON(
            route: .updateCron(id: id),
            body: Patch(enabled: enabled)
        )
        return body.job
    }

    /// Delete one schedule and its run history.
    func deleteCronJob(id: String) async throws {
        struct Empty: Encodable {}
        struct Reply: Decodable { let ok: Bool }
        let _: Reply = try await sendJSON(route: .deleteCron(id: id), body: Empty())
    }

    /// The daemon's skill catalogue. Admin scope, same rule.
    func skillCatalog() async throws -> [ErisSkill] {
        let data = try await send(route: .skills, form: nil)
        struct Body: Decodable { let skills: [ErisSkill] }
        return try decode(Body.self, from: data).skills
    }

    /// Audit the skill library and return the report conversation it opened.
    /// Admin scope, same rule as the catalogue.
    func skillAudit() async throws -> ErisSkillAudit {
        let data = try await send(route: .skillAudit, form: nil)
        return try decode(ErisSkillAudit.self, from: data)
    }

    /// Take the bytes, hand back the id a turn names them by.
    ///
    /// The body is the file itself, not a multipart form: the daemon's route says
    /// so, and a phone has the bytes in hand. The two headers are the file's name
    /// and the conversation it belongs to.
    /// Upload one file, reporting bytes as they leave.
    ///
    /// `URLSession.data(for:)` is a single opaque await: it produces no byte counts, so a
    /// 40 MB photo and a 4 KB note look identical right up until they finish, and a file
    /// that takes a minute reads as the app being unresponsive. This variant drives the
    /// same request through a session whose delegate is told each chunk, which is the only
    /// place that information exists.
    ///
    /// `progress` is called on the main actor with (sent, total). The total is `data.count`
    /// rather than a server-advertised size: the body is what this client is sending, so
    /// that is the number that can be trusted to be right.
    func uploadAttachment(
        data: Data,
        fileName: String,
        mediaType: String,
        conversationID: String?,
        progress: (@MainActor @Sendable (Int64, Int64) -> Void)? = nil
    ) async throws -> String {
        guard let progress else {
            return try await uploadAttachment(
                data: data,
                fileName: fileName,
                mediaType: mediaType,
                conversationID: conversationID
            )
        }
        var request = try await authorizedRequest(
            route: .uploadAttachment,
            form: nil,
            accept: "application/json"
        )
        request.httpMethod = "POST"
        request.httpBody = data
        request.setValue(mediaType, forHTTPHeaderField: "Content-Type")
        request.setValue(fileName, forHTTPHeaderField: "x-kallisti-filename")
        if let conversationID, !conversationID.isEmpty {
            request.setValue(conversationID, forHTTPHeaderField: "x-kallisti-conversation")
        }
        let total = Int64(data.count)
        let reporter = UploadProgressReporter(total: total, progress: progress)
        let uploadSession = URLSession(
            configuration: session.configuration,
            delegate: reporter,
            delegateQueue: nil
        )
        defer { uploadSession.finishTasksAndInvalidate() }
        let (body, response) = try await perform(request, on: uploadSession)
        let status = Self.status(of: response)
        guard (200..<300).contains(status) else {
            throw Self.serverError(status: status, data: body)
        }
        struct Uploaded: Decodable {
            struct Inner: Decodable { let id: String }
            let attachment: Inner
        }
        return try decode(Uploaded.self, from: body).attachment.id
    }

    func uploadAttachment(
        data: Data,
        fileName: String,
        mediaType: String,
        conversationID: String?
    ) async throws -> String {
        var request = try await authorizedRequest(
            route: .uploadAttachment,
            form: nil,
            accept: "application/json"
        )
        request.httpMethod = "POST"
        request.httpBody = data
        request.setValue(mediaType, forHTTPHeaderField: "Content-Type")
        request.setValue(fileName, forHTTPHeaderField: "x-kallisti-filename")
        if let conversationID, !conversationID.isEmpty {
            request.setValue(conversationID, forHTTPHeaderField: "x-kallisti-conversation")
        }
        let (body, response) = try await perform(request)
        let status = Self.status(of: response)
        guard (200..<300).contains(status) else {
            throw Self.serverError(status: status, data: body)
        }
        // The daemon answers {"attachment":{"id":...},"conversation_id":...}.
        // Reading a top-level id would have failed here and been swallowed by the
        // caller try?, which is how an upload could succeed and still be dropped.
        struct Uploaded: Decodable {
            struct Inner: Decodable { let id: String }
            let attachment: Inner
        }
        return try decode(Uploaded.self, from: body).attachment.id
    }

    func createTurn(
        text: String,
        conversation: String? = nil,
        attachments: [String] = [],
        idempotencyKey: String? = nil,
        model: String? = nil,
        title: String? = nil
    ) async throws -> ErisTurn {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        // A picture is a message. The daemon already accepts a turn whose text
        // is empty when it carries files; this guard used to refuse it before
        // the request left the phone, so an image with no caption died as
        // "text_required" and nothing was sent.
        guard !trimmed.isEmpty || !attachments.isEmpty else {
            throw ErisError.server(status: 400, code: "text_required", message: "the turn text must not be empty")
        }
        var form = ["text": trimmed]
        if let conversation {
            let trimmedID = conversation.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmedID.isEmpty {
                form["conversation"] = trimmedID
            }
        }
        if let model {
            let trimmedModel = model.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmedModel.isEmpty {
                form["model"] = trimmedModel
            }
        }
        if let title {
            let trimmedTitle = title.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmedTitle.isEmpty {
                form["title"] = trimmedTitle
            }
        }
        if !attachments.isEmpty {
            form["attachments"] = attachments.joined(separator: ",")
        }
        // The daemon answers a repeated key with the job it already made, so a
        // retried send resumes the same turn instead of asking the model again.
        var headers: [String: String] = [:]
        if let idempotencyKey, !idempotencyKey.isEmpty {
            headers["Idempotency-Key"] = idempotencyKey
            // The daemon stores the id the sender minted on the user row, and
            // a refresh can only collapse the optimistic copy onto that row
            // when both carry the same value. The header alone keys the job;
            // this field is what makes the transcript agree on identity.
            form["client_message_id"] = idempotencyKey
        }
        let data = try await send(route: .turns, form: form, headers: headers.isEmpty ? nil : headers)
        return try decode(ErisTurn.self, from: data)
    }

    /// `GET /v1/turns/{id}/events` - the turn as server-sent events.
    ///
    /// Frames are `delta`, `done`, `error` and `cancelled`. The stream finishes
    /// after the first terminal frame; a transport failure or a malformed frame
    /// finishes it with a thrown error, so a caller can distinguish "the turn
    /// ended" from "the stream broke".
    func events(turnID: String) -> AsyncThrowingStream<ErisFrame, Error> {
        events(turnID: turnID, lastEventID: nil)
    }

    /// The same stream, asked to continue after `lastEventID`.
    ///
    /// With no id the daemon starts at the tail, which is "watch". With the id of
    /// the last frame the app saw it replays what was missed, which is "catch up".
    func events(turnID: String, lastEventID: String?) -> AsyncThrowingStream<ErisFrame, Error> {
        AsyncThrowingStream { continuation in
            let task = Task {
                do {
                    try await self.streamEvents(turnID: turnID, lastEventID: lastEventID, into: continuation)
                } catch {
                    continuation.finish(throwing: error)
                }
            }
            continuation.onTermination = { _ in task.cancel() }
        }
    }

    /// `POST /v1/turns/{id}/cancel` - stop a running turn.
    ///
    /// A second cancel is the daemon's `409 turn_not_cancellable`, surfaced as
    /// `ErisError.server(status: 409, code: "turn_not_cancellable", ...)`.
    /// `POST /v1/turns/{id}/answer` - settle the question this turn is parked on.
    ///
    /// The daemon takes either a picked choice or typed words, never an empty answer, and
    /// refuses one carrying neither. A choice travels as `labels` separated by the unit
    /// separator, the same wire shape the dashboard posts, so one card serves both
    /// surfaces.
    ///
    /// This existed only as a protocol default that did nothing, which is why a parked
    /// turn never resumed: the app reported the answer accepted and sent no request.
    func answerTurn(turnID: String, choice: String?, typed: String?) async throws {
        var form: [String: String] = [:]
        if let choice, !choice.isEmpty {
            form["labels"] = choice
        }
        if let typed, !typed.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            form["text"] = typed.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        guard !form.isEmpty else {
            throw ErisError.transport("an answer needs a choice or some words")
        }
        _ = try await send(route: .turnAnswer(turnID: turnID), form: form)
    }

    func cancel(turnID: String) async throws {
        _ = try await send(route: .cancel(turnID: turnID), form: nil)
    }

    /// `GET /v1/sessions/{id}` - the session snapshot.
    func session(sessionID: String) async throws -> ErisSession {
        let data = try await send(route: .session(sessionID: sessionID), form: nil)
        return try decode(ErisSession.self, from: data)
    }

    // MARK: Conversations

    /// `GET /v1/conversations` - the newest conversations, newest first.
    ///
    /// `truncated` in the answer is the daemon saying it cut the page, which is a
    /// fact the client has to be able to state rather than a silent cap.
    func conversations() async throws -> ErisConversationPage {
        let data = try await send(route: .conversations, form: nil)
        return try decode(ErisConversationPage.self, from: data)
    }

    /// `POST /v1/conversations` - start an empty conversation, `201` with its id.
    ///
    /// The route takes no body: the daemon names it with the same placeholder the
    /// browser uses, and the first question renames it through the same code.
    /// `GET /v1/subagents` - the children this daemon has run.
    func subagents() async throws -> ErisSubagentPage {
        let data = try await send(route: .subagents, form: nil)
        return try decode(ErisSubagentPage.self, from: data)
    }

    func createConversation() async throws -> ErisCreatedConversation {
        let data = try await send(route: .createConversation, form: nil)
        return try decode(ErisCreatedConversation.self, from: data)
    }

    /// `GET /v1/conversations/{id}` - one conversation and its stored transcript.
    ///
    /// An id the daemon does not hold is a typed 404 (`conversation_not_found`),
    /// not an empty transcript, so "gone" and "nothing said yet" stay distinct.
    /// One page of a conversation.
    ///
    /// `before` names the oldest message the caller already holds; the daemon
    /// answers the page just before it, which is how the transcript loads older
    /// rows when the operator scrolls to the top. Without it the newest page comes
    /// back, which is what opening a chat wants.
    func conversation(id: String, before: String? = nil) async throws -> ErisConversationDetail {
        let headers = before.map { ["x-before": $0] }
        let data = try await send(
            route: .conversation(conversationID: id),
            form: nil,
            headers: headers
        )
        return try decode(ErisConversationDetail.self, from: data)
    }

    /// `PATCH /v1/conversations/{id}` - rename one conversation.
    func renameConversation(id: String, title: String) async throws -> ErisRenamedConversation {
        let data = try await send(
            route: .renameConversation(conversationID: id),
            form: ["title": title]
        )
        return try decode(ErisRenamedConversation.self, from: data)
    }

    /// `DELETE /v1/conversations/{id}` - delete the conversation and its rows.
    func deleteConversation(id: String) async throws {
        _ = try await send(route: .deleteConversation(conversationID: id), form: nil)
    }

    /// `POST /v1/conversations/{id}/clear` - drop that conversation's messages.
    ///
    /// Returns how many messages the daemon dropped. The conversation row itself
    /// stays: clearing a conversation is not deleting it.
    /// The bytes of a file a turn attached.
    ///
    /// Served by the device API with the paired bearer, so the phone never needs a
    /// dashboard session cookie for a file its own daemon already holds.
    func attachmentBytes(id: String) async throws -> Data {
        try await send(route: .attachment(attachmentID: id), form: nil)
    }

    func clearConversation(id: String) async throws -> Int {
        let data = try await send(route: .clearConversation(conversationID: id), form: nil)
        return try decode(ErisClearResult.self, from: data).cleared
    }

    /// `POST /v1/conversations/{id}/compress` - summarise the settled history now.
    ///
    /// Returns the daemon's own verdict rather than a bare success: a refusal has a
    /// reason (nothing to summarise, already covered, the summariser is down) and the
    /// operator deserves to be told which, not shown a spinner that ends in nothing.
    func compressConversation(id: String) async throws -> ErisCompressResult {
        let data = try await send(route: .compressConversation(conversationID: id), form: nil)
        return try decode(ErisCompressResult.self, from: data)
    }

    /// `GET /v1/projects` - the project list, so `project_id` can be shown as a
    /// name. The conversation list carries ids only.
    func projects() async throws -> [ErisProjectSummary] {
        let data = try await send(route: .projects, form: nil)
        return try decode(ErisProjectList.self, from: data).projects
    }

    // MARK: Settings

    /// `GET /v1/settings` - the operator-facing snapshot.
    ///
    /// Needs the `admin` scope. A device paired from a code minted without the
    /// administration box gets a typed `403 scope_denied` whose message is the
    /// daemon's own sentence about the pairing code; that message is what the
    /// settings screen shows, because it is more accurate than anything a client
    /// could invent here.
    func settings() async throws -> ErisSettingsSnapshot {
        let data = try await send(route: .settings, form: nil)
        return try decode(ErisSettingsSnapshot.self, from: data)
    }

    /// `POST /v1/settings` - write the subset of settings that actually changed.
    ///
    /// An empty patch is refused here rather than sent: the daemon answers an
    /// empty body with `400 settings_empty`, and a client that knows it changed
    /// nothing has no reason to make the daemon say so.
    func updateSettings(_ patch: ErisSettingsPatch) async throws -> [String] {
        guard !patch.isEmpty else {
            throw ErisError.server(
                status: 400,
                code: "settings_empty",
                message: "nothing changed, so nothing was sent"
            )
        }
        let data = try await send(route: .updateSettings, form: patch.fields)
        return try decode(ErisSettingsUpdate.self, from: data).changed
    }

    /// `GET /v1/approvals` - the queue an admin device can answer.
    ///
    /// Needs the `admin` scope: a device paired from a code minted without the
    /// administration box is refused with the daemon's own sentence.
    func approvals() async throws -> ErisApprovalPage {
        let data = try await send(route: .approvals, form: nil)
        return try ErisApprovalPage.decode(data)
    }

    /// `POST /v1/approvals/{id}/decide` - answer one.
    ///
    /// An approval runs the call, so the answer carries what the tool said. The
    /// client returns that rather than discarding it: a person tapping Allow
    /// wants to see the consequence.
    func decideApproval(id: String, decision: ErisApprovalDecision) async throws -> ErisApprovalOutcome {
        let data = try await send(
            route: .decideApproval(approvalID: id),
            form: ["decision": decision.rawValue]
        )
        return try ErisApprovalOutcome.decode(data)
    }

    // MARK: Sensors & health
    //
    // These routes mirror the legacy connector payloads exactly, so the daemon
    // being built to accept them sees the same shapes the old relay forwarded.

    /// `POST /v1/device/sensor/location` - deliver one location sample.
    func uploadSensorLocation(_ body: ErisSensorLocationPayload) async throws -> ErisDeliveryResult {
        try await sendJSON(route: .sensorLocation, body: body)
    }

    /// `POST /v1/device/sensor/health` - deliver a batch of health samples.
    func uploadSensorHealth(_ body: ErisSensorHealthPayload) async throws -> ErisDeliveryResult {
        try await sendJSON(route: .sensorHealth, body: body)
    }

    /// `GET /v1/device/health/latest` - the newest metric per tracked kind.
    func latestHealthMetrics() async throws -> ErisHealthLatest {
        let data = try await send(route: .healthLatest, form: nil)
        return try decode(ErisHealthLatest.self, from: data)
    }

    /// `GET /v1/device/location` - the most recent location the daemon holds.
    func latestLocation() async throws -> ErisLocationSnapshot {
        let data = try await send(route: .location, form: nil)
        return try decode(ErisLocationSnapshot.self, from: data)
    }

    // MARK: Inbox

    /// `GET /v1/inbox` - the device's inbox items.
    func inbox() async throws -> ErisInboxEnvelope {
        let data = try await send(route: .inbox, form: nil)
        return try decode(ErisInboxEnvelope.self, from: data)
    }

    /// `POST /v1/inbox/{item_id}/action` - act on one inbox item.
    func inboxAction(itemID: String, action: String) async throws -> ErisInboxActionEnvelope {
        try await sendJSON(route: .inboxAction(itemID: itemID), body: ErisInboxActionPayload(actionId: action))
    }

    // MARK: Notes

    /// `GET /v1/notes` - the device's notes.
    func notes() async throws -> ErisNotesListEnvelope {
        let data = try await send(route: .notes, form: nil)
        return try decode(ErisNotesListEnvelope.self, from: data)
    }

    /// `POST /v1/notes` - create a note.
    func createNote(_ payload: ErisNoteCreatePayload) async throws -> ErisNoteEnvelope {
        try await sendJSON(route: .createNote, body: payload)
    }

    /// `GET /v1/notes/{note_id}` - one note.
    func note(id: String) async throws -> ErisNoteEnvelope {
        let data = try await send(route: .noteDetail(noteID: id), form: nil)
        return try decode(ErisNoteEnvelope.self, from: data)
    }

    /// `PATCH /v1/notes/{note_id}` - update a note's metadata, gated by the
    /// quoted `If-Match` revision so a stale edit cannot clobber a newer one.
    func updateNote(id: String, revision: Int64, payload: ErisNotePatchPayload) async throws -> ErisNoteEnvelope {
        try await sendJSON(
            route: .updateNote(noteID: id),
            body: payload,
            extraHeaders: ["If-Match": "\"\(revision)\""]
        )
    }

    /// `DELETE /v1/notes/{note_id}` - delete a note.
    func deleteNote(id: String) async throws {
        _ = try await send(route: .deleteNote(noteID: id), form: nil)
    }

    // MARK: Control plane (models and auxiliary roles)
    //
    // Every one of these needs the `admin` scope, so a device paired without the
    // administration box gets the daemon's own 403 scope_denied sentence and no
    // second implementation of the gate lives over here.

    /// `GET /v1/models` - the pin, the probed catalogue and the providers.
    func controlModels() async throws -> ErisControlModels {
        let data = try await send(route: .models, form: nil)
        return try decode(ErisControlModels.self, from: data)
    }

    /// `POST /v1/models` - pin the default model. The id is the catalogue id.
    func setControlModel(_ model: String) async throws {
        let _: ErisControlModelSet = try await sendJSON(
            route: .setModel,
            body: ErisControlModelBody(model: model)
        )
    }

    /// `GET /v1/aux` - the roles, and the ids a picker may choose from.
    func controlAux() async throws -> ErisControlAuxList {
        let data = try await send(route: .aux, form: nil)
        return try decode(ErisControlAuxList.self, from: data)
    }

    /// `POST /v1/aux` - pin one role. `"primary"` means "follow the primary".
    func setControlAux(role: String, provider: String, model: String) async throws {
        let _: ErisControlAuxSet = try await sendJSON(
            route: .setAux,
            body: ErisControlAuxBody(role: role, provider: provider, model: model)
        )
    }

    // MARK: Talk

    /// `GET /v1/talk/readiness` - the voice lane's placeholder readiness probe.
    func talkReadiness() async throws -> ErisTalkReadiness {
        let data = try await send(route: .talkReadiness, form: nil)
        return try decode(ErisTalkReadiness.self, from: data)
    }

    // MARK: Streaming

    /// Open the stream, refresh once on a 401, and feed bytes to the decoder.
    private func streamEvents(
        turnID: String,
        lastEventID: String?,
        into continuation: AsyncThrowingStream<ErisFrame, Error>.Continuation
    ) async throws {
        let route = ErisRoute.events(turnID: turnID)
        func request() async throws -> URLRequest {
            var request = try await authorizedRequest(route: route, form: nil, accept: "text/event-stream")
            if let lastEventID, !lastEventID.isEmpty {
                request.setValue(lastEventID, forHTTPHeaderField: "Last-Event-ID")
            }
            return request
        }
        var (bytes, status) = try await openStream(try await request())
        if status == 401 {
            _ = try await refresh()
            (bytes, status) = try await openStream(try await request())
        }
        guard (200..<300).contains(status) else {
            let body = await collect(bytes: bytes, limit: Self.maximumErrorBodyBytes)
            throw Self.serverError(status: status, data: body)
        }

        var decoder = ErisSSEDecoder()
        var pending = Data()
        for try await byte in bytes {
            if Task.isCancelled {
                continuation.finish()
                return
            }
            pending.append(byte)
            // Complete the line on the newline, so a frame that straddles two
            // chunks is decoded once, when its blank-line terminator lands.
            guard byte == 0x0A else { continue }
            let chunk = pending
            pending.removeAll(keepingCapacity: true)
            if emit(try decoder.consume(chunk), into: continuation) {
                return
            }
        }
        if !pending.isEmpty, emit(try decoder.consume(pending), into: continuation) {
            return
        }
        if emit(try decoder.finish(), into: continuation) {
            return
        }
        continuation.finish()
    }

    /// Yield frames, and report whether a terminal one ended the stream.
    private func emit(
        _ frames: [ErisFrame],
        into continuation: AsyncThrowingStream<ErisFrame, Error>.Continuation
    ) -> Bool {
        for frame in frames {
            continuation.yield(frame)
            if frame.isTerminal {
                continuation.finish()
                return true
            }
        }
        return false
    }

    // MARK: Requests

    /// A request that carries the bearer, retried once after a refresh on a 401.
    private func send(
        route: ErisRoute,
        form: [String: String]?,
        headers: [String: String]? = nil
    ) async throws -> Data {
        var refreshed = false
        while true {
            let request = try await authorizedRequest(
                route: route,
                form: form,
                accept: "application/json",
                headers: headers
            )
            let (data, response) = try await perform(request)
            let status = Self.status(of: response)
            if status == 401 && !refreshed {
                _ = try await refresh()
                refreshed = true
                continue
            }
            guard (200..<300).contains(status) else {
                throw Self.serverError(status: status, data: data)
            }
            return data
        }
    }

    /// A request with no bearer: pairing and refresh are the two routes that
    /// mint credentials rather than use them.
    private func sendAnonymous(route: ErisRoute, form: [String: String]?) async throws -> Data {
        let request = try makeRequest(route: route, form: form)
        let (data, response) = try await perform(request)
        let status = Self.status(of: response)
        guard (200..<300).contains(status) else {
            throw Self.serverError(status: status, data: data)
        }
        return data
    }

    private func authorizedRequest(
        route: ErisRoute,
        form: [String: String]?,
        accept: String,
        headers: [String: String]? = nil
    ) async throws -> URLRequest {
        guard let stored = try await tokenStore.load(), !stored.accessToken.isEmpty else {
            throw ErisError.missingToken
        }
        var request = try makeRequest(route: route, form: form)
        request.setValue("Bearer \(stored.accessToken)", forHTTPHeaderField: "Authorization")
        request.setValue(accept, forHTTPHeaderField: "Accept")
        for (name, value) in headers ?? [:] {
            request.setValue(value, forHTTPHeaderField: name)
        }
        return request
    }

    private func makeRequest(route: ErisRoute, form: [String: String]?) throws -> URLRequest {
        var request = URLRequest(url: try Self.url(baseURL: baseURL, route: route))
        request.httpMethod = route.method
        request.timeoutInterval = 30
        if route.method == "POST" {
            request.httpBody = Data(Self.formEncode(form ?? [:]).utf8)
            request.setValue(
                "application/x-www-form-urlencoded; charset=utf-8",
                forHTTPHeaderField: "Content-Type"
            )
        }
        request.setValue("application/json", forHTTPHeaderField: "Accept")
        return request
    }

    /// A JSON-bodied request carrying the bearer, retried once after a refresh on
    /// a 401. Same contract as `send`, but the body is `application/json` rather
    /// than form-encoded - the sensor, inbox and notes routes take structured
    /// payloads. `extraHeaders` (e.g. the notes `If-Match`) ride on every attempt.
    private func sendJSON<Body: Encodable, T: Decodable>(
        route: ErisRoute,
        body: Body,
        extraHeaders: [String: String] = [:]
    ) async throws -> T {
        var refreshed = false
        while true {
            let request = try await authorizedJSONRequest(route: route, body: body, extraHeaders: extraHeaders)
            let (data, response) = try await perform(request)
            let status = Self.status(of: response)
            if status == 401 && !refreshed {
                _ = try await refresh()
                refreshed = true
                continue
            }
            guard (200..<300).contains(status) else {
                throw Self.serverError(status: status, data: data)
            }
            return try decode(T.self, from: data)
        }
    }

    private func authorizedJSONRequest<Body: Encodable>(
        route: ErisRoute,
        body: Body,
        extraHeaders: [String: String] = [:]
    ) async throws -> URLRequest {
        guard let stored = try await tokenStore.load(), !stored.accessToken.isEmpty else {
            throw ErisError.missingToken
        }
        var request = try makeJSONRequest(route: route, body: body)
        request.setValue("Bearer \(stored.accessToken)", forHTTPHeaderField: "Authorization")
        request.setValue("application/json", forHTTPHeaderField: "Accept")
        for (field, value) in extraHeaders {
            request.setValue(value, forHTTPHeaderField: field)
        }
        return request
    }

    private func makeJSONRequest<Body: Encodable>(route: ErisRoute, body: Body) throws -> URLRequest {
        var request = URLRequest(url: try Self.url(baseURL: baseURL, route: route))
        request.httpMethod = route.method
        request.timeoutInterval = 30
        if route.method == "POST" || route.method == "PATCH" {
            let encoder = JSONEncoder()
            request.httpBody = try encoder.encode(body)
            request.setValue("application/json; charset=utf-8", forHTTPHeaderField: "Content-Type")
        }
        request.setValue("application/json", forHTTPHeaderField: "Accept")
        return request
    }

    private func perform(_ request: URLRequest) async throws -> (Data, URLResponse) {
        try await perform(request, on: session)
    }

    /// The same request on a chosen session, which is how an upload gets a delegate.
    private func perform(
        _ request: URLRequest,
        on session: URLSession
    ) async throws -> (Data, URLResponse) {
        do {
            return try await session.data(for: request)
        } catch {
            throw ErisError.transport(error.localizedDescription)
        }
    }

    private func openStream(_ request: URLRequest) async throws -> (URLSession.AsyncBytes, Int) {
        do {
            let (bytes, response) = try await session.bytes(for: request)
            return (bytes, Self.status(of: response))
        } catch {
            throw ErisError.transport(error.localizedDescription)
        }
    }

    /// Read a bounded body, so an error response can be decoded instead of
    /// leaving the caller with a bare status code.
    private func collect(bytes: URLSession.AsyncBytes, limit: Int) async -> Data {
        var data = Data()
        do {
            for try await byte in bytes {
                data.append(byte)
                if data.count >= limit { break }
            }
        } catch {
            return data
        }
        return data
    }

    // MARK: Wire helpers

    private func decode<T: Decodable>(_ type: T.Type, from data: Data) throws -> T {
        do {
            return try JSONDecoder().decode(type, from: data)
        } catch let error as ErisError {
            throw error
        } catch {
            throw ErisError.decoding("\(T.self) did not decode: \(error.localizedDescription)")
        }
    }

    private static func status(of response: URLResponse) -> Int {
        (response as? HTTPURLResponse)?.statusCode ?? 0
    }

    /// Turn a non-2xx body into the daemon's typed refusal.
    ///
    /// The device surface always answers `{"ok":false,"code":"...","message":
    /// "..."}`; a proxy or a wrong host may answer HTML instead, so the raw text
    /// is kept (truncated) rather than dropped.
    static func serverError(status: Int, data: Data) -> ErisError {
        if let value = try? JSONSerialization.jsonObject(with: data),
           let object = value as? [String: Any] {
            return .server(
                status: status,
                code: object["code"] as? String,
                message: object["message"] as? String
            )
        }
        let text = String(decoding: data, as: UTF8.self)
            .trimmingCharacters(in: .whitespacesAndNewlines)
        return .server(
            status: status,
            code: nil,
            message: text.isEmpty ? nil : String(text.prefix(200))
        )
    }

    /// Form-encode fields, sorted so the body is deterministic.
    static func formEncode(_ fields: [String: String]) -> String {
        fields.keys.sorted().map { key in
            "\(escapeForm(key))=\(escapeForm(fields[key] ?? ""))"
        }.joined(separator: "&")
    }

    /// Percent-encode one form component (`x-www-form-urlencoded`).
    static func escapeForm(_ value: String) -> String {
        var allowed = CharacterSet.alphanumerics
        allowed.insert(charactersIn: "-._~")
        return value.addingPercentEncoding(withAllowedCharacters: allowed) ?? value
    }
}

/// Reports upload bytes as `URLSession` writes them.
///
/// `URLSession` tells a task delegate how much of the BODY it has sent through
/// `didSendBodyData`, which is the only place a client can learn this: the async
/// `data(for:)` surface returns nothing until it is finished. The delegate is therefore the
/// mechanism, not an optimisation - without it a large upload has no progress to show.
///
/// Kept deliberately dumb: it forwards and does not accumulate. The caller owns the state
/// and decides how often to redraw, because a SwiftUI body re-rendering per chunk would
/// cost more than the progress is worth.
final class UploadProgressReporter: NSObject, URLSessionTaskDelegate {
    private let total: Int64
    private let progress: @MainActor @Sendable (Int64, Int64) -> Void

    init(total: Int64, progress: @escaping @MainActor @Sendable (Int64, Int64) -> Void) {
        self.total = total
        self.progress = progress
    }

    /// Sent bytes for one task.
    ///
    /// `totalBytesSent` is cumulative for that task, so this reports it directly rather
    /// than adding anything up.
    nonisolated func urlSession(
        _ session: URLSession,
        task: URLSessionTask,
        didSendBodyData bytesSent: Int64,
        totalBytesSent: Int64,
        totalBytesExpectedToSend: Int64
    ) {
        // The expected size the session knows can be -1 when the body was set without a
        // length; the length this client actually attached is authoritative.
        let expected = totalBytesExpectedToSend > 0 ? totalBytesExpectedToSend : total
        let progress = self.progress
        Task { @MainActor in
            progress(totalBytesSent, expected)
        }
    }
}

extension URL {
    /// The daemon API URL for `path`, from a base that may or may not already end in `/v1`.
    ///
    /// The relay base URL is normalised to always end in `/v1` - that is what
    /// `RelayConfiguration.normalizeBaseURL` guarantees - so a call that appends a path
    /// starting with `/v1` produces `/v1/v1/...`, and the daemon answers 404 for a route
    /// that exists. The watch pairing request hit exactly that, and it took the phone's
    /// credentials with it into a path the daemon does not serve.
    ///
    /// Every daemon route in the app goes through here now: the `/v1` is stated once, in
    /// the base, and the path names the route.
    func daemonAPIURL(path: String) -> URL {
        var base = self
        var route = path
        if route.hasPrefix("/v1/") {
            route = String(route.dropFirst(3))
        } else if route == "/v1" {
            route = ""
        }
        if !route.hasPrefix("/") {
            route = "/" + route
        }
        if !base.path.hasSuffix("/v1") {
            base = base.appending(path: "v1")
        }
        return base.appending(path: route)
    }
}
