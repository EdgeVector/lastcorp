import Foundation

/// The company's records, as LastCorp on the Mac writes them (`src/company.rs`, `src/schemas.rs`
/// and the schemas of `lastdb-app.json`). Every reader here accepts a record with missing or
/// unknown fields: a field that is absent reads as empty, and the raw JSON is kept for display.
enum Schemas {
    static let agentDoc = "lastcorp/AgentDoc"
    static let commMessage = "lastcorp/CommMessage"
    static let dailyDigest = "lastcorp/DailyDigest"
    static let workItem = "lastcorp/WorkItem"
}

enum Keys {
    /// `COMPANY` in `src/company.rs`: the hash of the agent list and the charter.
    static let company = "company"
    /// `AGENT_PREFIX`: an agent is `AgentDoc` hash `company`, range `agent/<id>`.
    static let agentPrefix = "agent/"
    static let charter = "charter"
    /// `OWNER`: the sender of the owner's mail, and the owner's inbox.
    static let owner = "owner"
    static let latestDigest = "LATEST"
}

struct Fields {
    var raw: String
    var object: [String: Any]

    init(json: String) {
        raw = json
        let parsed = json.data(using: .utf8).flatMap { try? JSONSerialization.jsonObject(with: $0) }
        object = parsed as? [String: Any] ?? [:]
    }

    func string(_ key: String) -> String {
        switch object[key] {
        case let text as String:
            return text
        case let number as NSNumber:
            return number.stringValue
        default:
            return ""
        }
    }

    func bool(_ key: String) -> Bool {
        (object[key] as? Bool) ?? false
    }

    var pretty: String {
        guard !object.isEmpty,
              let data = try? JSONSerialization.data(
                  withJSONObject: object,
                  options: [.prettyPrinted, .sortedKeys]
              ),
              let text = String(data: data, encoding: .utf8)
        else { return raw }
        return text
    }
}

/// One agent. The record is an `AgentDoc` whose `body_markdown` holds the agent as JSON
/// (`agent_from` in `src/company.rs`).
struct Agent: Identifiable, Hashable {
    var id: String
    var name: String
    var parent: String
    var state: String
    var summary: String
    var instructions: String
    var lastError: String
    var result: String
    var employee: Bool
    var onBreak: Bool
    var turns: String
    var updatedAt: String
    var raw: String

    init?(record: PhoneRecord) {
        let doc = Fields(json: record.json)
        let body = Fields(json: doc.string("body_markdown"))
        let fromKey = record.range.map { String($0.dropFirst(Keys.agentPrefix.count)) } ?? ""
        let found = body.string("id")
        let agentId = found.isEmpty ? fromKey : found
        guard !agentId.isEmpty else { return nil }
        id = agentId
        let label = body.string("name")
        name = label.isEmpty ? agentId : label
        parent = body.string("parent")
        state = body.string("state")
        summary = body.string("summary")
        instructions = body.string("instructions")
        lastError = body.string("last_error")
        result = body.string("result")
        employee = body.bool("employee") || body.string("parent").isEmpty
        onBreak = body.bool("on_break")
        turns = Fields(json: Self.nested(body.object["usage"])).string("turns")
        updatedAt = body.string("updated_at")
        raw = body.object.isEmpty ? doc.pretty : body.pretty
    }

    private static func nested(_ value: Any?) -> String {
        guard let value, JSONSerialization.isValidJSONObject(value),
              let data = try? JSONSerialization.data(withJSONObject: value),
              let text = String(data: data, encoding: .utf8)
        else { return "{}" }
        return text
    }
}

struct Digest {
    var date: String
    var headline: String
    var health: String
    var body: String
    var compiledAt: String
    var waiting: String
    var raw: String

    init(record: PhoneRecord) {
        let fields = Fields(json: record.json)
        date = fields.string("digest_date")
        headline = fields.string("headline")
        health = fields.string("overall_health")
        body = fields.string("body_markdown")
        compiledAt = fields.string("compiled_at")
        waiting = fields.string("waiting_on_founder_json")
        raw = fields.pretty
    }
}

struct WorkEntry: Identifiable, Hashable {
    var id: String
    var title: String
    var status: String
    var owner: String
    var domain: String
    var summary: String
    var when: String
    var raw: String

    init(record: PhoneRecord) {
        let fields = Fields(json: record.json)
        let item = fields.string("item_id")
        id = item.isEmpty ? record.hash : item
        let label = fields.string("title")
        title = label.isEmpty ? id : label
        status = fields.string("work_status")
        owner = fields.string("owner_agent")
        domain = fields.string("domain")
        summary = fields.string("summary")
        let updated = fields.string("updated_at")
        when = updated.isEmpty ? fields.string("created_at") : updated
        raw = fields.pretty
    }
}

/// What the phone reads from the company's database.
struct Company {
    var agents: [Agent] = []
    var agentsError = ""
    var charter = ""
    var digest: Digest?
    var digestError = ""
    var work: [WorkEntry] = []
    var workError = ""

    static func load(session: PhoneSession, database: String) async -> Company {
        var company = Company()
        do {
            // LastDB on the phone has no range read, so the agents are the keys of AgentDoc
            // under `company` that start with `agent/`. The key list stops at 4096 keys.
            let keys = try await session.keys(database: database, schema: Schemas.agentDoc)
                .filter { $0.hash == Keys.company && ($0.range ?? "").hasPrefix(Keys.agentPrefix) }
            let rows = try await session.getMany(database: database, schema: Schemas.agentDoc, keys: keys)
            company.agents = rows.compactMap(Agent.init(record:)).sorted { left, right in
                if left.employee != right.employee { return left.employee }
                return left.name.localizedCaseInsensitiveCompare(right.name) == .orderedAscending
            }
        } catch {
            company.agentsError = error.localizedDescription
        }
        if let row = try? await session.get(
            database: database, schema: Schemas.agentDoc, hash: Keys.company, range: Keys.charter
        ) {
            company.charter = Fields(json: row.json).string("body_markdown")
        }
        do {
            if let row = try await session.get(
                database: database, schema: Schemas.dailyDigest, hash: Keys.latestDigest, range: nil
            ) {
                company.digest = Digest(record: row)
            }
        } catch {
            company.digestError = error.localizedDescription
        }
        do {
            let keys = try await session.keys(database: database, schema: Schemas.workItem)
            let rows = try await session.getMany(database: database, schema: Schemas.workItem, keys: keys)
            company.work = rows.map(WorkEntry.init(record:)).sorted { $0.when > $1.when }
        } catch {
            company.workError = error.localizedDescription
        }
        return company
    }
}

/// The owner's message to an agent, written as `send_with_priority` in `src/company.rs`
/// writes it for `owner_send` in `src/web.rs`: schema `lastcorp/CommMessage`, hash the
/// agent's id (its inbox), range an inverted millisecond time and 16 hex characters.
enum OwnerMail {
    /// `INV_MAX_MS` in `src/time_util.rs`.
    static let inverseMax: UInt64 = 9_999_999_999_999

    struct Draft {
        var id: String
        var hash: String
        var range: String
        var json: String
    }

    static func draft(to agent: String, body: String, now: Date = Date()) throws -> Draft {
        let text = body.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty, body.utf8.count <= 60_000 else {
            throw PhoneError("Write 1 to 60000 bytes")
        }
        let epoch = UInt64(max(0, now.timeIntervalSince1970 * 1000))
        let short = UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()
        let suffix = String(short.prefix(16))
        let id = "m-\(suffix)"
        let inverse = inverseMax > epoch ? inverseMax - epoch : 0
        let digits = String(inverse)
        let padded = String(repeating: "0", count: max(0, 15 - digits.count)) + digits
        let range = "\(padded)#\(suffix)"
        let fields: [String: Any] = [
            "msg_id": id,
            "thread_id": "inbox/\(agent)",
            "inbox_id": agent,
            "sender_id": Keys.owner,
            "recipient_id": agent,
            "msg_kind": "message",
            "subject": String(body.prefix(80)),
            "body": body,
            "msg_status": "unread",
            "related_work_id": "",
            "created_at": stamp(epoch, millis: false),
            "sent_at": stamp(epoch, millis: true),
        ]
        let data = try JSONSerialization.data(withJSONObject: fields, options: [.sortedKeys])
        guard let json = String(data: data, encoding: .utf8) else {
            throw PhoneError("the message could not be encoded")
        }
        return Draft(id: id, hash: agent, range: range, json: json)
    }

    /// `YYYY-MM-DDTHH:MM:SSZ`, or with three fraction digits: the two forms of `src/time_util.rs`.
    static func stamp(_ epochMillis: UInt64, millis: Bool) -> String {
        let formatter = DateFormatter()
        formatter.calendar = Calendar(identifier: .gregorian)
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.timeZone = TimeZone(secondsFromGMT: 0)
        formatter.dateFormat = "yyyy-MM-dd'T'HH:mm:ss"
        let seconds = formatter.string(from: Date(timeIntervalSince1970: TimeInterval(epochMillis / 1000)))
        if millis {
            let fraction = String(epochMillis % 1000)
            return seconds + "." + String(repeating: "0", count: 3 - fraction.count) + fraction + "Z"
        }
        return seconds + "Z"
    }

    static func send(session: PhoneSession, database: String, to agent: String, body: String) async throws -> String {
        let draft = try draft(to: agent, body: body)
        try await session.put(
            database: database,
            schema: Schemas.commMessage,
            hash: draft.hash,
            range: draft.range,
            json: draft.json
        )
        return draft.id
    }
}
