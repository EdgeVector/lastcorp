import Foundation

/// The owner's conversations, as the chat record contract defines them. Three schemas, every
/// key computable, every record with one writer. The phone reads the Mac's records and
/// writes only the records of its own side.
enum ChatSchema {
    static let roster = "lastcorp/ChatRoster"
    static let thread = "lastcorp/ChatThread"
    static let message = "lastcorp/ChatMessage"
}

enum ChatKeys {
    static let rosterHash = "company"
    static let rosterRange = "roster"
    /// The hash of a phone's hello record. It is not an agent id.
    static let helloHash = "company"
    static let agentSide = "a"
    /// How many of a side's newest messages a conversation reads.
    static let newestPerSide = 40

    /// `p-` and the first 8 lowercase hex characters of the phone's node key.
    static func phoneSide(nodeKey: String) -> String {
        "p-" + String(nodeKey.lowercased().prefix(8))
    }

    /// `<side>#<n as 8 decimal digits>`.
    static func messageRange(side: String, n: Int) -> String {
        let digits = String(max(0, n))
        return side + "#" + String(repeating: "0", count: max(0, 8 - digits.count)) + digits
    }
}

/// The fields of one record. A field that is absent reads as empty.
struct Fields {
    var object: [String: Any]

    init(json: String) {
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

    /// A decimal string or a JSON number. Anything else is 0.
    func int(_ key: String) -> Int {
        Fields.int(object[key])
    }

    static func int(_ value: Any?) -> Int {
        switch value {
        case let text as String:
            let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
            if let whole = Int(trimmed) { return max(0, whole) }
            if let real = Double(trimmed), real.isFinite { return max(0, Int(real)) }
            return 0
        case let number as NSNumber:
            return max(0, number.intValue)
        default:
            return 0
        }
    }

    /// A field that holds JSON as a string, or the JSON value itself.
    func nested(_ key: String) -> Any? {
        if let text = object[key] as? String {
            return text.data(using: .utf8).flatMap { try? JSONSerialization.jsonObject(with: $0) }
        }
        return object[key]
    }
}

enum ChatTime {
    private static let withFraction: ISO8601DateFormatter = {
        let formatter = ISO8601DateFormatter()
        formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        return formatter
    }()

    private static let plain: ISO8601DateFormatter = {
        let formatter = ISO8601DateFormatter()
        formatter.formatOptions = [.withInternetDateTime]
        return formatter
    }()

    static func parse(_ text: String) -> Date? {
        guard !text.isEmpty else { return nil }
        return withFraction.date(from: text) ?? plain.date(from: text)
    }

    /// RFC 3339 UTC with milliseconds and `Z`.
    static func stamp(_ date: Date) -> String {
        let epochMillis = UInt64(max(0, (date.timeIntervalSince1970 * 1000).rounded(.down)))
        let formatter = DateFormatter()
        formatter.calendar = Calendar(identifier: .gregorian)
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.timeZone = TimeZone(secondsFromGMT: 0)
        formatter.dateFormat = "yyyy-MM-dd'T'HH:mm:ss"
        let seconds = formatter.string(from: Date(timeIntervalSince1970: TimeInterval(epochMillis / 1000)))
        let fraction = String(epochMillis % 1000)
        return seconds + "." + String(repeating: "0", count: 3 - fraction.count) + fraction + "Z"
    }
}

struct ChatAgent: Identifiable, Hashable {
    var id: String
    var name: String
}

/// One side's ChatThread record.
struct SideThread: Equatable {
    var side: String
    var count = 0
    var lastAt = ""
    var lastPreview = ""
}

/// One agent with every side's thread record.
struct AgentThread: Identifiable, Equatable {
    var agent: ChatAgent
    var state = ""
    var summary = ""
    var updatedAt = ""
    /// Owner side -> the highest message number the Mac has delivered to the agent.
    var delivered: [String: Int] = [:]
    var sides: [String: SideThread] = [:]

    var id: String { agent.id }

    /// How many messages the agent has written to the owner.
    var agentCount: Int { sides[ChatKeys.agentSide]?.count ?? 0 }

    var isWorking: Bool { state.lowercased() == "working" }

    var hasMessages: Bool { sides.values.contains { $0.count > 0 } }

    /// The side whose newest message is the newest of the conversation.
    var newest: SideThread? {
        var best: SideThread?
        var bestDate = Date.distantPast
        for side in sides.keys.sorted() {
            guard let thread = sides[side], thread.count > 0 else { continue }
            let date = ChatTime.parse(thread.lastAt) ?? Date.distantPast
            if best == nil || date > bestDate {
                best = thread
                bestDate = date
            }
        }
        return best
    }

    var newestDate: Date? { newest.flatMap { ChatTime.parse($0.lastAt) } }
}

struct ChatMessage: Identifiable, Equatable {
    var side: String
    var n: Int
    var subject: String
    var body: String
    var sentAt: String
    var date: Date?

    var id: String { ChatKeys.messageRange(side: side, n: n) }
    var fromAgent: Bool { side == ChatKeys.agentSide }
}

/// Everything the chat list shows.
struct ChatState: Equatable {
    /// False until the Mac's roster record has arrived.
    var rosterFound = false
    var threads: [AgentThread] = []
    /// Every owner side: the roster's, and this phone's.
    var ownerSides: [String] = []

    func thread(_ agentID: String) -> AgentThread? {
        threads.first { $0.id == agentID }
    }
}

enum ChatStore {
    /// Read the roster, then every agent's thread record for side `a` and each owner side.
    static func load(session: PhoneSession, database: String, phoneSide: String) async throws -> ChatState {
        try await session.run { node in
            var state = ChatState()
            state.ownerSides = [phoneSide]
            guard let roster = try PhoneSession.fetch(
                node,
                database: database,
                schema: ChatSchema.roster,
                hash: ChatKeys.rosterHash,
                range: ChatKeys.rosterRange
            ) else { return state }
            state.rosterFound = true
            let fields = Fields(json: roster.json)

            var sides: [String] = []
            for value in (fields.nested("sides_json") as? [Any]) ?? [] {
                guard let side = value as? String else { continue }
                if side.isEmpty || side == ChatKeys.agentSide || side.contains("#") || sides.contains(side) {
                    continue
                }
                sides.append(side)
            }
            if !sides.contains(phoneSide) {
                sides.append(phoneSide)
            }
            state.ownerSides = sides

            var seen = Set<String>()
            for value in (fields.nested("agents_json") as? [Any]) ?? [] {
                guard let entry = value as? [String: Any],
                      let id = entry["id"] as? String, !id.isEmpty, !seen.contains(id)
                else { continue }
                seen.insert(id)
                let name = (entry["name"] as? String) ?? ""
                var thread = AgentThread(agent: ChatAgent(id: id, name: name.isEmpty ? id : name))
                for side in [ChatKeys.agentSide] + sides {
                    guard let record = try PhoneSession.fetch(
                        node, database: database, schema: ChatSchema.thread, hash: id, range: side
                    ) else { continue }
                    let row = Fields(json: record.json)
                    thread.sides[side] = SideThread(
                        side: side,
                        count: row.int("count"),
                        lastAt: row.string("last_at"),
                        lastPreview: row.string("last_preview")
                    )
                    if side == ChatKeys.agentSide {
                        thread.state = row.string("state")
                        thread.summary = row.string("summary")
                        thread.updatedAt = row.string("updated_at")
                        for (owner, number) in (row.nested("delivered_json") as? [String: Any]) ?? [:] {
                            thread.delivered[owner] = Fields.int(number)
                        }
                    }
                }
                state.threads.append(thread)
            }
            return state
        }
    }

    /// The newest messages of every side by number, merged by `sent_at`.
    static func conversation(
        session: PhoneSession, database: String, thread: AgentThread
    ) async throws -> [ChatMessage] {
        let agentID = thread.id
        let sides = thread.sides.values.filter { $0.count > 0 }.sorted { $0.side < $1.side }
        return try await session.run { node in
            var messages: [ChatMessage] = []
            for side in sides {
                let first = max(1, side.count - ChatKeys.newestPerSide + 1)
                for n in first...side.count {
                    guard let record = try PhoneSession.fetch(
                        node,
                        database: database,
                        schema: ChatSchema.message,
                        hash: agentID,
                        range: ChatKeys.messageRange(side: side.side, n: n)
                    ) else { continue }
                    let row = Fields(json: record.json)
                    let sentAt = row.string("sent_at")
                    messages.append(ChatMessage(
                        side: side.side,
                        n: n,
                        subject: row.string("subject"),
                        body: row.string("body"),
                        sentAt: sentAt,
                        date: ChatTime.parse(sentAt)
                    ))
                }
            }
            return messages.sorted(by: ChatStore.earlier)
        }
    }

    static func earlier(_ left: ChatMessage, _ right: ChatMessage) -> Bool {
        let leftDate = left.date ?? Date.distantPast
        let rightDate = right.date ?? Date.distantPast
        if leftDate != rightDate { return leftDate < rightDate }
        if left.side != right.side { return left.side < right.side }
        return left.n < right.n
    }

    /// Write one message of this phone's side and return its number. The message record is
    /// written first, then the thread record with the new count. A message that already sits
    /// above the count is left by a write that stopped between the two: it is adopted into
    /// the count and never overwritten.
    static func send(
        session: PhoneSession, database: String, agentID: String, phoneSide: String, body: String
    ) async throws -> Int {
        let text = body.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty, text.utf8.count <= 60_000 else {
            throw PhoneError("Write 1 to 60000 bytes")
        }
        guard !agentID.isEmpty, !phoneSide.contains("#") else {
            throw PhoneError("the message has no valid thread")
        }
        let hex = UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()
        let messageID = "mp-" + String(hex.prefix(16))
        let sentAt = ChatTime.stamp(Date())

        return try await session.run { node in
            var count = 0
            if let record = try PhoneSession.fetch(
                node, database: database, schema: ChatSchema.thread, hash: agentID, range: phoneSide
            ) {
                count = Fields(json: record.json).int("count")
            }

            var adopted: Fields?
            var probes = 0
            while let record = try PhoneSession.fetch(
                node,
                database: database,
                schema: ChatSchema.message,
                hash: agentID,
                range: ChatKeys.messageRange(side: phoneSide, n: count + 1)
            ) {
                count += 1
                adopted = Fields(json: record.json)
                probes += 1
                if probes > 10_000 {
                    throw PhoneError("this phone's thread could not be read")
                }
            }
            if let adopted {
                try PhoneSession.store(
                    node,
                    database: database,
                    schema: ChatSchema.thread,
                    hash: agentID,
                    range: phoneSide,
                    json: try threadJSON(
                        agentID: agentID,
                        side: phoneSide,
                        count: count,
                        lastAt: adopted.string("sent_at"),
                        lastBody: adopted.string("body")
                    )
                )
            }

            let n = count + 1
            let message: [String: Any] = [
                "agent_id": agentID,
                "side": phoneSide,
                "n": String(n),
                "msg_id": messageID,
                "subject": "",
                "body": text,
                "sent_at": sentAt,
            ]
            try PhoneSession.store(
                node,
                database: database,
                schema: ChatSchema.message,
                hash: agentID,
                range: ChatKeys.messageRange(side: phoneSide, n: n),
                json: try encode(message)
            )
            try PhoneSession.store(
                node,
                database: database,
                schema: ChatSchema.thread,
                hash: agentID,
                range: phoneSide,
                json: try threadJSON(agentID: agentID, side: phoneSide, count: n, lastAt: sentAt, lastBody: text)
            )
            return n
        }
    }

    /// The hello record of the connect contract: a thread record of this phone's side under
    /// the hash `company`, with count 0. The Mac reads it to learn that the phone connected.
    /// It is written once. Returns false when it was already there.
    static func hello(session: PhoneSession, database: String, phoneSide: String) async throws -> Bool {
        guard !phoneSide.contains("#") else {
            throw PhoneError("this phone has no valid side")
        }
        let now = ChatTime.stamp(Date())
        return try await session.run { node in
            if try PhoneSession.fetch(
                node, database: database, schema: ChatSchema.thread, hash: ChatKeys.helloHash, range: phoneSide
            ) != nil {
                return false
            }
            try PhoneSession.store(
                node,
                database: database,
                schema: ChatSchema.thread,
                hash: ChatKeys.helloHash,
                range: phoneSide,
                json: try threadJSON(
                    agentID: ChatKeys.helloHash, side: phoneSide, count: 0, lastAt: now, lastBody: ""
                )
            )
            return true
        }
    }

    /// An owner side's thread record. The fields that only side `a` uses are empty strings.
    private static func threadJSON(
        agentID: String, side: String, count: Int, lastAt: String, lastBody: String
    ) throws -> String {
        try encode([
            "agent_id": agentID,
            "side": side,
            "count": String(count),
            "last_at": lastAt,
            "last_preview": String(lastBody.prefix(140)),
            "state": "",
            "summary": "",
            "delivered_json": "",
            "updated_at": "",
        ])
    }

    private static func encode(_ fields: [String: Any]) throws -> String {
        let data = try JSONSerialization.data(withJSONObject: fields, options: [.sortedKeys])
        guard let json = String(data: data, encoding: .utf8) else {
            throw PhoneError("the record could not be encoded")
        }
        return json
    }
}

/// The last agent-side count this phone showed, per agent. Read state is local to the phone.
enum ReadState {
    private static func key(database: String, agentID: String) -> String {
        "lastcorp.chat.shown." + database + "." + agentID
    }

    /// Nil until this phone has seen the agent's thread once.
    static func shown(database: String, agentID: String) -> Int? {
        UserDefaults.standard.object(forKey: key(database: database, agentID: agentID)) as? Int
    }

    static func setShown(_ count: Int, database: String, agentID: String) {
        UserDefaults.standard.set(count, forKey: key(database: database, agentID: agentID))
    }
}
