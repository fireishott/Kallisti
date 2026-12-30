import Foundation

// MARK: - Conversation wire types
//
// Shapes mirror `crates/eris-host/src/device/handlers.rs`
// (`list_conversations`, `create_conversation`, `conversation`,
// `clear_conversation`) and the rows they serialize out of
// `crates/eris-host/src/web/chat.rs` (`Conversation`, `Message`, `ToolRecord`).
//
// `updated_at` and `created_at` are the database stamps the daemon stores, not
// RFC 3339, so they stay `String` here: this app compares and displays them but
// never re-parses them into a `Date` that could come back nil.

// MARK: - List

/// One row of `GET /v1/conversations`.
struct ErisConversationSummary: Identifiable, Equatable, Sendable {
    /// Opaque id, also the transcript key.
    let id: String
    /// What the operator reads.
    let title: String
    /// The stamp of the last message. The daemon already ordered rows by it.
    let updatedAt: String
    /// The project this conversation is filed under, when it is filed.
    let projectID: String?
    /// How many messages the conversation holds.
    let messageCount: Int

    init(id: String, title: String, updatedAt: String, projectID: String?, messageCount: Int) {
        self.id = id
        self.title = title
        self.updatedAt = updatedAt
        self.projectID = projectID
        self.messageCount = messageCount
    }

    /// A title that is never an empty row.
    var displayTitle: String {
        let trimmed = title.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? "Untitled conversation" : trimmed
    }

    /// The message count as a phrase, because "1 messages" reads like a bug.
    var messageCountText: String {
        messageCount == 1 ? "1 message" : "\(messageCount) messages"
    }
}

extension ErisConversationSummary: Decodable {
    private enum CodingKeys: String, CodingKey {
        case id
        case title
        case updatedAt = "updated_at"
        case projectID = "project_id"
        case messageCount = "message_count"
    }

    init(from decoder: any Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        guard
            let id = try container.decodeIfPresent(String.self, forKey: .id),
            !id.isEmpty
        else {
            throw ErisError.decoding("a conversation in the list carried no id")
        }
        self.init(
            id: id,
            title: try container.decodeIfPresent(String.self, forKey: .title) ?? "",
            updatedAt: try container.decodeIfPresent(String.self, forKey: .updatedAt) ?? "",
            projectID: try container.decodeIfPresent(String.self, forKey: .projectID),
            messageCount: try container.decodeIfPresent(Int.self, forKey: .messageCount) ?? 0
        )
    }
}

/// One file a turn attached, as the daemon states it.
///
/// The bytes are not here: `GET /v1/attachments/{id}` serves them with the paired
/// bearer. Carrying the id is what lets a phone open the file at all.
struct ErisAttachmentRef: Equatable, Sendable, Decodable, Identifiable {
    let id: String
    let name: String
    let size: Int
    let mediaType: String?

    private enum CodingKeys: String, CodingKey {
        case id
        case name
        case size
        case mediaType = "media_type"
    }
}

/// One subagent row from `GET /v1/subagents`.
struct ErisSubagent: Identifiable, Decodable, Equatable, Sendable {
    let id: String
    let label: String
    let status: String
    let result: String?
    let errorCode: String?
    let parentConversation: String?
    let parentTurn: String?
    let elapsedSecs: Int?
    /// Seconds until the parent turn's check-in, only while it is parked.
    let checkinSecs: Int?

    private enum CodingKeys: String, CodingKey {
        case id, label, status, result
        case errorCode = "error_code"
        case parentConversation = "parent_conversation"
        case parentTurn = "parent_turn"
        case elapsedSecs = "elapsed_secs"
        case checkinSecs = "checkin_secs"
    }

    var isActive: Bool { status == "running" || status == "queued" }
}

/// The `GET /v1/subagents` body.
struct ErisSubagentPage: Decodable, Sendable {
    let count: Int
    let truncated: Bool
    let subagents: [ErisSubagent]
}

/// The `PATCH /v1/conversations/{id}` body: the id and the title it now holds.
struct ErisRenamedConversation: Decodable {
    let id: String
    let title: String
}

/// The `GET /v1/conversations` body.
struct ErisConversationPage: Equatable, Sendable, Decodable {
    /// How many rows this page carries.
    let count: Int
    /// Whether the daemon cut the page, so the client knows it is not seeing all.
    let truncated: Bool
    /// The rows, newest first.
    let conversations: [ErisConversationSummary]

    init(count: Int, truncated: Bool, conversations: [ErisConversationSummary]) {
        self.count = count
        self.truncated = truncated
        self.conversations = conversations
    }

    private enum CodingKeys: String, CodingKey {
        case count
        case truncated
        case conversations
    }

    init(from decoder: any Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let rows = try container.decodeIfPresent([ErisConversationSummary].self, forKey: .conversations) ?? []
        self.init(
            count: try container.decodeIfPresent(Int.self, forKey: .count) ?? rows.count,
            truncated: try container.decodeIfPresent(Bool.self, forKey: .truncated) ?? false,
            conversations: rows
        )
    }
}

/// The `201` body from `POST /v1/conversations`.
struct ErisCreatedConversation: Equatable, Sendable, Decodable {
    /// The new conversation's id, which is what a turn is filed under.
    let id: String
    /// The daemon's placeholder title (`New chat`).
    let title: String

    init(id: String, title: String) {
        self.id = id
        self.title = title
    }

    private enum CodingKeys: String, CodingKey {
        case id
        case title
    }

    init(from decoder: any Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        guard
            let id = try container.decodeIfPresent(String.self, forKey: .id),
            !id.isEmpty
        else {
            throw ErisError.decoding("the created conversation carried no id")
        }
        self.init(
            id: id,
            title: try container.decodeIfPresent(String.self, forKey: .title) ?? ""
        )
    }
}

/// The `POST /v1/conversations/{id}/clear` body.
struct ErisClearResult: Equatable, Sendable, Decodable {
    /// How many messages were dropped.
    let cleared: Int

    init(cleared: Int) {
        self.cleared = cleared
    }

    private enum CodingKeys: String, CodingKey {
        case cleared
    }

    init(from decoder: any Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.init(cleared: try container.decodeIfPresent(Int.self, forKey: .cleared) ?? 0)
    }
}

// MARK: - Detail

/// One tool call a turn ran, exactly as the transcript keeps it.
///
/// `arguments` is the JSON the model sent and `output` is what the tool returned,
/// both already bounded by the daemon. `isError` is what makes a refusal visible
/// as a refusal rather than as an answer that quietly ignored it.
struct ErisToolCall: Equatable, Sendable, Decodable {
    /// The tool name.
    let name: String
    /// The arguments, as JSON.
    let arguments: String
    /// What the tool returned.
    let output: String
    /// Whether the tool reported a failure.
    let isError: Bool

    init(name: String, arguments: String, output: String, isError: Bool) {
        self.name = name
        self.arguments = arguments
        self.output = output
        self.isError = isError
    }

    private enum CodingKeys: String, CodingKey {
        case name
        case arguments
        case output
        case isError = "is_error"
    }

    init(from decoder: any Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.init(
            name: try container.decodeIfPresent(String.self, forKey: .name) ?? "",
            arguments: try container.decodeIfPresent(String.self, forKey: .arguments) ?? "",
            output: try container.decodeIfPresent(String.self, forKey: .output) ?? "",
            isError: try container.decodeIfPresent(Bool.self, forKey: .isError) ?? false
        )
    }
}

/// One transcript row of `GET /v1/conversations/{id}`.
struct ErisConversationMessage: Identifiable, Equatable, Sendable {
    /// Row id.
    let id: String
    /// `user` or `assistant`, as stored.
    let role: String
    /// What was said, so far.
    let body: String
    /// `complete`, `streaming` or `failed`.
    let state: String
    /// When the row was written, as the database stamps it.
    let createdAt: String
    /// The model's own reasoning, when the provider streamed any.
    let reasoning: String?
    /// The tool calls this turn ran, in order.
    let tools: [ErisToolCall]
    /// The job that wrote this row, when the daemon recorded one. This is the
    /// handle a live stream's placeholder carries, so a refresh can match the row
    /// it just fetched to the bubble already on screen instead of drawing it
    /// again.
    let jobID: String?
    /// The client message id the phone minted for its own row, echoed back.
    let clientMessageID: String?
    /// Files this turn attached, in the order the daemon lists them.
    let attachments: [ErisAttachmentRef]
    /// What this turn cost, when the daemon measured it. nil is the old row
    /// shape, so a transcript from a daemon without the object still reads.
    let accounting: TurnAccounting?

    init(
        id: String,
        role: String,
        body: String,
        state: String,
        createdAt: String,
        reasoning: String?,
        tools: [ErisToolCall],
        jobID: String? = nil,
        clientMessageID: String? = nil,
        attachments: [ErisAttachmentRef] = [],
        accounting: TurnAccounting? = nil
    ) {
        self.id = id
        self.role = role
        self.body = body
        self.state = state
        self.createdAt = createdAt
        self.reasoning = reasoning
        self.tools = tools
        self.jobID = jobID
        self.clientMessageID = clientMessageID
        self.attachments = attachments
        self.accounting = accounting
    }

    /// Whether the row is the operator's question.
    var isUser: Bool { role == "user" }

    /// Whether the turn behind this row was refused.
    var isFailed: Bool { state == "failed" }

    /// The reasoning text, when there is any worth a row.
    var displayReasoning: String? {
        guard let reasoning else { return nil }
        let trimmed = reasoning.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }
}

extension ErisConversationMessage: Decodable {
    private enum CodingKeys: String, CodingKey {
        case id
        case role
        case body
        case state
        case createdAt = "created_at"
        case reasoning
        case tools
        case jobID = "job_id"
        case clientMessageID = "client_message_id"
        case attachments
        case accounting
    }

    init(from decoder: any Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.init(
            id: try container.decodeIfPresent(String.self, forKey: .id) ?? UUID().uuidString,
            role: try container.decodeIfPresent(String.self, forKey: .role) ?? "",
            body: try container.decodeIfPresent(String.self, forKey: .body) ?? "",
            state: try container.decodeIfPresent(String.self, forKey: .state) ?? "complete",
            createdAt: try container.decodeIfPresent(String.self, forKey: .createdAt) ?? "",
            reasoning: try container.decodeIfPresent(String.self, forKey: .reasoning),
            tools: try container.decodeIfPresent([ErisToolCall].self, forKey: .tools) ?? [],
            jobID: try container.decodeIfPresent(String.self, forKey: .jobID),
            clientMessageID: try container.decodeIfPresent(String.self, forKey: .clientMessageID),
            attachments: try container.decodeIfPresent([ErisAttachmentRef].self, forKey: .attachments) ?? [],
            accounting: try container.decodeIfPresent(TurnAccounting.self, forKey: .accounting)
        )
    }
}

/// The `GET /v1/conversations/{id}` body: the conversation and its transcript.
struct ErisConversationDetail: Equatable, Sendable, Decodable {
    /// Opaque id.
    let id: String
    /// The stored title.
    let title: String
    /// The model this conversation is on, provider-qualified.
    ///
    /// The daemon records a model PER CONVERSATION (`chat_conversations.model`),
    /// writes it on every turn, and returns it here so a client can draw the right
    /// chip for the chat it reopened. This field did not exist on the client, so
    /// the decoder dropped it and the only model the app knew about was the
    /// process-global picked in the last picker: open chat A after switching chat B
    /// to MiniMax and A's chip read MiniMax while A's turns kept running on A's own
    /// recorded model. Optional so a daemon that does not send the key still
    /// decodes; absent means the conversation has never run a turn.
    let model: String?
    /// The transcript, oldest first.
    let messages: [ErisConversationMessage]
    /// Whether the daemon bounded the page, so older rows are not in this body.
    let truncated: Bool
    /// Whether an older page exists. Optional so a daemon that does not send the
    /// key still decodes; absent means unknown, and the caller should not page.
    let hasMore: Bool?
    /// The conversation's own totals: turns, answers, and what it has cost.
    ///
    /// Separate from the per-row receipts because two of the footer's fields are
    /// conversation-scoped and cannot be derived from the rows on screen: the
    /// turn counter would restart every time an older page loaded, and a session
    /// cost summed from a partial page would be a floor presented as a total.
    /// Optional so a daemon that does not send the object still decodes.
    let totals: ErisConversationTotals?

    /// Where compaction stands, when the daemon reports it.
    ///
    /// Additive: an older daemon omits the block and every client renders what it did
    /// before. Present, it is what lets the chat say how full the window is, when a
    /// summary will replace history, and whether the summariser is currently held off.
    let compaction: CompactionStatus?

    init(
        id: String,
        title: String,
        messages: [ErisConversationMessage],
        truncated: Bool,
        hasMore: Bool? = nil,
        totals: ErisConversationTotals? = nil,
        model: String? = nil,
        compaction: CompactionStatus? = nil
    ) {
        self.id = id
        self.title = title
        self.messages = messages
        self.truncated = truncated
        self.hasMore = hasMore
        self.totals = totals
        self.model = model
        self.compaction = compaction
    }

    private enum CodingKeys: String, CodingKey {
        case id
        case title
        case messages
        case truncated
        case hasMore = "has_more"
        case totals
        case model
        case compaction
    }

    init(from decoder: any Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        guard
            let id = try container.decodeIfPresent(String.self, forKey: .id),
            !id.isEmpty
        else {
            throw ErisError.decoding("the conversation carried no id")
        }
        self.init(
            id: id,
            title: try container.decodeIfPresent(String.self, forKey: .title) ?? "",
            messages: try container.decodeIfPresent([ErisConversationMessage].self, forKey: .messages) ?? [],
            truncated: try container.decodeIfPresent(Bool.self, forKey: .truncated) ?? false,
            hasMore: try container.decodeIfPresent(Bool.self, forKey: .hasMore),
            totals: try container.decodeIfPresent(ErisConversationTotals.self, forKey: .totals),
            model: try container.decodeIfPresent(String.self, forKey: .model),
            compaction: try container.decodeIfPresent(CompactionStatus.self, forKey: .compaction)
        )
    }

    /// A title that is never an empty row.
    var displayTitle: String {
        let trimmed = title.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? "Untitled conversation" : trimmed
    }
}

/// What a conversation has done so far, as the daemon totals it.
///
/// Every count is optional because the daemon omits what it did not measure, and
/// a total the daemon could not compute must not arrive as a zero: "this chat
/// has cost nothing" and "nobody priced this chat" are different sentences and
/// the footer prints different things for them.
struct ErisConversationTotals: Equatable, Sendable, Decodable {
    /// Questions asked.
    let turns: Int?
    /// Answers that settled.
    let answers: Int?
    /// Answers that carry a dollar cost, so a session total can be described as
    /// complete or as a floor.
    let pricedAnswers: Int?
    /// What the whole conversation has cost, when any row carried a price.
    let sessionCostUSD: Double?
    /// What the newest answer cost, when its model had a price.
    let turnCostUSD: Double?
    /// The live context size, newest reading wins.
    let contextUsed: Int?
    /// The window declared for the model that answered.
    let contextWindow: Int?
    /// Prompt plus completion across the transcript.
    let totalTokens: Int?
    /// The cached share of the prompt, when there is a denominator.
    let cacheHitPercent: Int?
    /// Every tool call the conversation has made.
    let toolCalls: Int?
    /// How many of those were skill reads.
    let skillCalls: Int?
    /// Skills this conversation brought into the library.
    ///
    /// Not the same as `skillCalls`: that counts reads, this counts what the
    /// learning loop decided was worth keeping. A chat can read forty skills and
    /// teach none, or teach three without reading any.
    let skillsCreated: Int?
    /// Existing skills this conversation added a section to.
    let skillsAppended: Int?

    init(
        turns: Int? = nil,
        answers: Int? = nil,
        pricedAnswers: Int? = nil,
        sessionCostUSD: Double? = nil,
        turnCostUSD: Double? = nil,
        contextUsed: Int? = nil,
        contextWindow: Int? = nil,
        totalTokens: Int? = nil,
        cacheHitPercent: Int? = nil,
        toolCalls: Int? = nil,
        skillCalls: Int? = nil,
        skillsCreated: Int? = nil,
        skillsAppended: Int? = nil
    ) {
        self.turns = turns
        self.answers = answers
        self.pricedAnswers = pricedAnswers
        self.sessionCostUSD = sessionCostUSD
        self.turnCostUSD = turnCostUSD
        self.contextUsed = contextUsed
        self.contextWindow = contextWindow
        self.totalTokens = totalTokens
        self.cacheHitPercent = cacheHitPercent
        self.toolCalls = toolCalls
        self.skillCalls = skillCalls
        self.skillsCreated = skillsCreated
        self.skillsAppended = skillsAppended
    }

    private enum CodingKeys: String, CodingKey {
        case turns
        case answers
        case pricedAnswers = "priced_answers"
        case sessionCostUSD = "session_cost_usd"
        case turnCostUSD = "turn_cost_usd"
        case contextUsed = "context_used"
        case contextWindow = "context_window"
        case totalTokens = "total_tokens"
        case cacheHitPercent = "cache_hit_pct"
        case toolCalls = "tool_calls"
        case skillCalls = "skill_calls"
        case skillsCreated = "skills_created"
        case skillsAppended = "skills_appended"
    }

    /// Tolerant per key, so one shape this build does not know costs that field
    /// and not the transcript it was attached to.
    init(from decoder: any Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        func count(_ key: CodingKeys) -> Int? {
            if let value = try? container.decodeIfPresent(Int.self, forKey: key) {
                return value
            }
            if let value = try? container.decodeIfPresent(Double.self, forKey: key) {
                return Int(value)
            }
            return nil
        }
        func money(_ key: CodingKeys) -> Double? {
            if let value = try? container.decodeIfPresent(Double.self, forKey: key) {
                return value.isFinite ? value : nil
            }
            if let value = try? container.decodeIfPresent(Int.self, forKey: key) {
                return Double(value)
            }
            return nil
        }
        self.init(
            turns: count(.turns),
            answers: count(.answers),
            pricedAnswers: count(.pricedAnswers),
            sessionCostUSD: money(.sessionCostUSD),
            turnCostUSD: money(.turnCostUSD),
            contextUsed: count(.contextUsed),
            contextWindow: count(.contextWindow),
            totalTokens: count(.totalTokens),
            cacheHitPercent: count(.cacheHitPercent),
            toolCalls: count(.toolCalls),
            skillCalls: count(.skillCalls),
            skillsCreated: count(.skillsCreated),
            skillsAppended: count(.skillsAppended)
        )
    }
}

// MARK: - Projects

/// One project a conversation can be filed under.
///
/// The conversation list carries a `project_id` only, so this is what turns that
/// id into the name a person reads.
struct ErisProjectSummary: Identifiable, Equatable, Sendable, Decodable {
    /// Opaque id, the value `project_id` holds.
    let id: String
    /// What the operator reads.
    let name: String

    init(id: String, name: String) {
        self.id = id
        self.name = name
    }

    private enum CodingKeys: String, CodingKey {
        case id
        case name
    }

    init(from decoder: any Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.init(
            id: try container.decodeIfPresent(String.self, forKey: .id) ?? "",
            name: try container.decodeIfPresent(String.self, forKey: .name) ?? ""
        )
    }
}

/// The `GET /v1/projects` body.
struct ErisProjectList: Equatable, Sendable, Decodable {
    /// Every project the daemon holds.
    let projects: [ErisProjectSummary]

    init(projects: [ErisProjectSummary]) {
        self.projects = projects
    }

    private enum CodingKeys: String, CodingKey {
        case projects
    }

    init(from decoder: any Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.init(projects: try container.decodeIfPresent([ErisProjectSummary].self, forKey: .projects) ?? [])
    }

    /// The names, keyed by id, for a list row to resolve its own `project_id`.
    var namesByID: [String: String] {
        var names: [String: String] = [:]
        for project in projects where !project.id.isEmpty {
            names[project.id] = project.name
        }
        return names
    }
}


// MARK: - Schedules and skills

/// One schedule as the daemon states it.
struct ErisCronJob: Decodable, Identifiable, Equatable, Sendable {
    let id: String
    let name: String
    /// The five-field expression.
    let schedule: String
    let prompt: String
    let enabled: Bool
    let nextRun: String?
    let lastRun: String?
    let lastStatus: String?

    private enum CodingKeys: String, CodingKey {
        case id, name, schedule, prompt, enabled
        case nextRun = "next_run"
        case lastRun = "last_run"
        case lastStatus = "last_status"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decodeIfPresent(String.self, forKey: .id) ?? ""
        name = try c.decodeIfPresent(String.self, forKey: .name) ?? "Untitled schedule"
        schedule = try c.decodeIfPresent(String.self, forKey: .schedule) ?? ""
        prompt = try c.decodeIfPresent(String.self, forKey: .prompt) ?? ""
        enabled = try c.decodeIfPresent(Bool.self, forKey: .enabled) ?? false
        nextRun = try c.decodeIfPresent(String.self, forKey: .nextRun)
        lastRun = try c.decodeIfPresent(String.self, forKey: .lastRun)
        lastStatus = try c.decodeIfPresent(String.self, forKey: .lastStatus)
    }
}

/// One skill as the daemon states it.
struct ErisSkill: Decodable, Identifiable, Equatable, Sendable {
    let key: String
    let name: String
    let description: String
    let enabled: Bool
    let state: String?
    let path: String?

    var id: String { key }

    private enum CodingKeys: String, CodingKey {
        case key, name, description, enabled, state, path
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        key = try c.decodeIfPresent(String.self, forKey: .key) ?? ""
        name = try c.decodeIfPresent(String.self, forKey: .name) ?? "Untitled skill"
        description = try c.decodeIfPresent(String.self, forKey: .description) ?? ""
        enabled = try c.decodeIfPresent(Bool.self, forKey: .enabled) ?? false
        state = try c.decodeIfPresent(String.self, forKey: .state)
        path = try c.decodeIfPresent(String.self, forKey: .path)
    }
}


/// The `POST /v1/skills/audit` result: the report conversation the audit opened.
struct ErisSkillAudit: Decodable, Sendable {
    let conversationID: String
    let title: String
    let report: String?
    let summary: ErisSkillAuditSummary?

    private enum CodingKeys: String, CodingKey {
        case conversationID = "conversation_id"
        case title, report, summary
    }
}

struct ErisSkillAuditSummary: Decodable, Sendable {
    let total: Int?
    let active: Int?
    let stale: Int?
    let archived: Int?
    let pinned: Int?
    let neverUsed: Int?
    let duplicates: Int?
    let oversized: Int?
    let lintWarnings: Int?

    private enum CodingKeys: String, CodingKey {
        case total, active, stale, archived, pinned, duplicates, oversized
        case neverUsed = "never_used"
        case lintWarnings = "lint_warnings"
    }
}

/// What the daemon says about updates.
struct ErisUpdateCheck: Decodable, Equatable, Sendable {
    struct Release: Decodable, Equatable, Sendable {
        let version: String?
        let tag: String?
    }

    let version: String?
    let build: Int?
    let updateAvailable: Bool?
    let canInstall: Bool?
    /// Whether the daemon runs a build newer than the newest published release.
    ///
    /// `updateAvailable == false` cannot distinguish "you are current" from "you are
    /// ahead of anything published", and the second is the normal state on a host that
    /// deploys from source.
    let ahead: Bool?
    let blocker: String?
    let note: String?
    let latest: Release?

    private enum CodingKeys: String, CodingKey {
        case version, build, blocker, note, latest, ahead
        case updateAvailable = "update_available"
        case canInstall = "can_install"
    }
}


/// The daemon's answer to "are you well".
struct ErisGatewayHealth: Decodable, Equatable, Sendable {
    struct Work: Decodable, Equatable, Sendable {
        let running: Int?
        let queued: Int?
    }

    let ready: Bool?
    let profile: String?
    let unit: String?
    let mainPid: Int?
    let uptimeSeconds: Int?
    let connectorVersion: String?
    let modelCatalogAvailable: Bool?
    let deviceListener: Bool?
    let deviceBound: Bool?
    let activeWork: Work?

    private enum CodingKeys: String, CodingKey {
        case ready, profile, unit, mainPid, uptimeSeconds, connectorVersion
        case modelCatalogAvailable, deviceListener, deviceBound, activeWork
    }
}

/// The diagnostics ring the Logs screen shows.
struct ErisDiagnostics: Decodable, Equatable, Sendable {
    struct Entry: Decodable, Equatable, Sendable, Identifiable {
        let at: String?
        let kind: String?
        let detail: String?
        let durationMs: Int?
        var id: String { (at ?? "") + (kind ?? "") + (detail ?? "") }

        private enum CodingKeys: String, CodingKey {
            case at, kind, detail
            case durationMs = "duration_ms"
        }
    }

    let version: String?
    let capacity: Int?
    let entries: [Entry]?
}


/// The RPC envelope, reduced to what a ping needs to see.
struct ErisRPCAnswer: Decodable, Equatable, Sendable {
    let ok: Bool?
    let method: String?
}


/// One job's state, as `turn.state` answers it.
struct ErisTurnState: Decodable, Equatable, Sendable {
    let jobID: String?
    let state: String?
    let conversationID: String?

    private enum CodingKeys: String, CodingKey {
        case jobID = "job_id"
        case state
        case conversationID = "conversation_id"
    }
}

/// Where context compaction stands for a conversation.
///
/// Compaction is otherwise invisible: the window fills quietly, the planner trims
/// history quietly, and the only record was an audit row written afterwards. These are
/// facts the daemon's planner already computed for the turn it is about to run, so a
/// countdown derived from them cannot disagree with what the turn will actually do.
///
/// Every field is optional because an older daemon does not send the block at all, and
/// a client must render exactly what it did before rather than inventing a zero.
struct CompactionStatus: Codable, Hashable {
    /// Estimated tokens the next turn would carry, after the planner's trim.
    let estimateTokens: Int?
    /// The budget those tokens are measured against, when the window is known.
    let budgetTokens: Int?
    /// Percentage of the budget in use, 0-100.
    let usedPercent: Int?
    /// The percentage at which compaction fires.
    let triggerPercent: Int?
    /// Settled messages the next turn would carry.
    let keep: Int?
    /// Settled messages the planner would drop, which is what a summary replaces.
    let dropping: Int?
    /// How many settled rows the stored summary already covers.
    let covered: Int?
    /// Whether the estimate passed the budget even at the minimum window.
    let over: Bool?
    /// Whether the breaker would refuse a compaction right now.
    let held: Bool?
    /// Why it is held, when it is.
    let heldReason: String?
    /// Whether a compaction would run on the next turn.
    let willCompact: Bool?

    /// How far past the trigger the window is, 0 when it is not near it.
    ///
    /// The daemon decides; this only reports. A client that recomputed the decision from
    /// `usedPercent` alone would guess at the breaker and at whether anything is
    /// droppable.
    var isHolding: Bool { held == true }
    /// True when there is a summary to show and history behind it.
    var hasSummary: Bool { (covered ?? 0) > 0 }

    private enum CodingKeys: String, CodingKey {
        case estimateTokens = "estimate_tokens"
        case budgetTokens = "budget_tokens"
        case usedPercent = "used_pct"
        case triggerPercent = "trigger_pct"
        case keep
        case dropping
        case covered
        case over
        case held
        case heldReason = "held_reason"
        case willCompact = "will_compact"
    }

    init(from decoder: any Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        func int(_ key: CodingKeys) -> Int? {
            (try? container.decodeIfPresent(Int.self, forKey: key)) ?? nil
        }
        func bool(_ key: CodingKeys) -> Bool? {
            (try? container.decodeIfPresent(Bool.self, forKey: key)) ?? nil
        }
        estimateTokens = int(.estimateTokens)
        budgetTokens = int(.budgetTokens)
        usedPercent = int(.usedPercent)
        triggerPercent = int(.triggerPercent)
        keep = int(.keep)
        dropping = int(.dropping)
        covered = int(.covered)
        over = bool(.over)
        held = bool(.held)
        heldReason = (try? container.decodeIfPresent(String.self, forKey: .heldReason)) ?? nil
        willCompact = bool(.willCompact)
    }
}

/// The daemon's answer to an explicit compress request.
///
/// `ok` false is not an error: every refusal names a reason, because "nothing
/// happened" with no explanation is the least useful thing this call could return.
struct ErisCompressResult: Decodable {
    let ok: Bool
    /// Machine-readable reason when `ok` is false.
    let reason: String?
    /// Sentence for the operator.
    let message: String?
    /// Settled rows the new summary covers.
    let covered: Int?
    /// How long the summary is.
    let summaryChars: Int?

    private enum CodingKeys: String, CodingKey {
        case ok
        case reason
        case message
        case covered
        case summaryChars = "summary_chars"
    }
}
