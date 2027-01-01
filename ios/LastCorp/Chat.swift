import Foundation
import LastDB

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

    /// The largest number a message key can hold: 8 decimal digits.
    static let largestNumber = 99_999_999

    /// A count or a message number, from 0 to `largestNumber`. A value that is negative,
    /// larger, not finite or not a number is 0.
    static func int(_ value: Any?) -> Int {
        var real: Double?
        switch value {
        case let text as String:
            let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
            if let whole = Int(trimmed) {
                return (0...largestNumber).contains(whole) ? whole : 0
            }
            real = Double(trimmed)
        case let number as NSNumber:
            real = number.doubleValue
        default:
            break
        }
        guard let real, real.isFinite, real >= 0, real <= Double(largestNumber) else { return 0 }
        return Int(exactly: real.rounded(.towardZero)) ?? 0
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
    /// The roster's short name for lists. Empty when the roster has none.
    var short = ""
    /// Nil means the roster predates the employee marker.
    var isEmployee: Bool? = nil
    /// The agent's 0-based position in the roster. An avatar takes its color and shape from it.
    var tint = 0

    var displayName: String { short.isEmpty ? name : short }

    /// The first letters of the first two words of `displayName`, or the first two letters of
    /// its only word. A part with no letters, such as "&", is not a word.
    var initials: String {
        let words = displayName
            .split(whereSeparator: { $0.isWhitespace || $0 == "-" || $0 == "/" || $0 == "_" })
            .map { $0.filter(\.isLetter) }
            .filter { !$0.isEmpty }
        let letters: String
        if words.count >= 2 {
            letters = String(words[0].prefix(1)) + String(words[1].prefix(1))
        } else {
            letters = String((words.first ?? id).prefix(2))
        }
        return letters.uppercased()
    }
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
    /// One sentence for the owner about what the agent is doing or last finished.
    var headline = ""
    /// When the agent's state or summary last changed.
    var activeAt = ""
    /// Owner side -> the highest message number the Mac has processed for the agent.
    var delivered: [String: Int] = [:]
    /// Owner side -> recent message numbers at or below `delivered` that the Mac passed over.
    var skipped: [String: Set<Int>] = [:]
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

    /// The canonical summary published for the current state, with old records as fallback.
    var currentSummary: String { summary.isEmpty ? headline : summary }

    var statusLine: String { headline.isEmpty ? summary : headline }

    /// `active_at`, else `updated_at`, else the newest message time.
    var activeDate: Date? {
        ChatTime.parse(activeAt) ?? ChatTime.parse(updatedAt) ?? newestDate
    }

    var listDate: Date? {
        [activeDate, newestDate].compactMap { $0 }.max()
    }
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

    /// The latest activity or message time over all threads.
    var lastActivity: Date? {
        threads.flatMap { [$0.activeDate, $0.newestDate] }.compactMap { $0 }.max()
    }
}

/// What a send did. `stranded` is a message record that was written while the thread record
/// that counts it was not: the message is on this phone, and nobody reads it yet.
enum SendOutcome {
    case sent(Int)
    case stranded(n: Int, problem: String)
}

enum ChatStore {
    /// The message records of this phone's side above `count`, left by a write that stopped
    /// before the thread record. Returns the new count and the newest of them, or nil.
    private static func orphans(
        _ node: LastDB, database: String, agentID: String, phoneSide: String, above count: Int
    ) throws -> (count: Int, newest: Fields)? {
        var count = count
        var newest: Fields?
        while count < Fields.largestNumber, let record = try PhoneSession.fetch(
            node,
            database: database,
            schema: ChatSchema.message,
            hash: agentID,
            range: ChatKeys.messageRange(side: phoneSide, n: count + 1)
        ) {
            count += 1
            newest = Fields(json: record.json)
        }
        return newest.map { (count, $0) }
    }

    /// Read the roster, then every agent's thread record for side `a` and each owner side.
    /// A message of this phone's side that its thread record does not count yet is adopted
    /// here, so it is delivered without waiting for the next send.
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
                var thread = AgentThread(agent: ChatAgent(
                    id: id,
                    name: name.isEmpty ? id : name,
                    short: (entry["short"] as? String) ?? "",
                    isEmployee: entry["is_employee"] as? Bool,
                    tint: state.threads.count
                ))
                for side in [ChatKeys.agentSide] + sides {
                    guard let record = try PhoneSession.fetch(
                        node, database: database, schema: ChatSchema.thread, hash: id, range: side
                    ) else { continue }
                    let row = Fields(json: record.json)
                    thread.sides[side] = SideThread(
                        side: side,
                        count: row.int("count"),
                        lastAt: row.string("last_at"),
                        lastPreview: FileIndex.previewText(row.string("last_preview"))
                    )
                    if side == ChatKeys.agentSide {
                        thread.state = row.string("state")
                        thread.summary = row.string("summary")
                        thread.updatedAt = row.string("updated_at")
                        thread.headline = row.string("headline")
                        thread.activeAt = row.string("active_at")
                        let deliveredMap = (row.nested("delivered_json") as? [String: Any]) ?? [:]
                        for (owner, number) in deliveredMap {
                            guard !owner.hasPrefix("_") else { continue }
                            thread.delivered[owner] = Fields.int(number)
                        }
                        if let skippedMap = deliveredMap["_skipped"] as? [String: Any] {
                            for (owner, rawList) in skippedMap {
                                guard !owner.hasPrefix("_"), let list = rawList as? [Any] else { continue }
                                let numbers = Set(list.map(Fields.int).filter { $0 > 0 })
                                if !numbers.isEmpty {
                                    thread.skipped[owner] = numbers
                                }
                            }
                        }
                    }
                }
                let counted = thread.sides[phoneSide]?.count ?? 0
                if let found = try orphans(
                    node, database: database, agentID: id, phoneSide: phoneSide, above: counted
                ) {
                    let lastAt = found.newest.string("sent_at")
                    let body = found.newest.string("body")
                    // A write that is refused leaves the messages for the next read.
                    if (try? PhoneSession.store(
                        node,
                        database: database,
                        schema: ChatSchema.thread,
                        hash: id,
                        range: phoneSide,
                        json: threadJSON(agentID: id, side: phoneSide, count: found.count, lastAt: lastAt, lastBody: body)
                    )) != nil {
                        thread.sides[phoneSide] = SideThread(
                            side: phoneSide,
                            count: found.count,
                            lastAt: lastAt,
                            lastPreview: FileIndex.previewText(String(body.prefix(140)))
                        )
                    }
                }
                state.threads.append(thread)
            }
            return state
        }
    }

    /// The newest messages of every side by number, merged by `sent_at`. A side with more
    /// messages than are read starts later than the others, so everything older than the
    /// latest such start is left out: what is shown has no holes.
    static func conversation(
        session: PhoneSession, database: String, thread: AgentThread
    ) async throws -> [ChatMessage] {
        let agentID = thread.id
        let sides = thread.sides.values.filter { $0.count > 0 }.sorted { $0.side < $1.side }
        return try await session.run { node in
            var messages: [ChatMessage] = []
            var cutoff: Date?
            for side in sides {
                let first = max(1, side.count - ChatKeys.newestPerSide + 1)
                var oldest: Date?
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
                    let date = ChatTime.parse(sentAt)
                    if let date, oldest.map({ date < $0 }) ?? true {
                        oldest = date
                    }
                    messages.append(ChatMessage(
                        side: side.side,
                        n: n,
                        subject: row.string("subject"),
                        body: row.string("body"),
                        sentAt: sentAt,
                        date: date
                    ))
                }
                if first > 1, let oldest, cutoff.map({ oldest > $0 }) ?? true {
                    cutoff = oldest
                }
            }
            if let cutoff {
                messages.removeAll { ($0.date ?? Date.distantPast) < cutoff }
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
    /// the count and never overwritten. When the newest such message has the text that is
    /// being sent, it is the same send, stopped halfway: it is finished, not written again.
    static func send(
        session: PhoneSession,
        database: String,
        agentID: String,
        phoneSide: String,
        body: String,
        inlineFile: AttachedBytes? = nil
    ) async throws -> SendOutcome {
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

            if let found = try orphans(
                node, database: database, agentID: agentID, phoneSide: phoneSide, above: count
            ) {
                count = found.count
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
                        lastAt: found.newest.string("sent_at"),
                        lastBody: found.newest.string("body")
                    )
                )
                if found.newest.string("body") == text {
                    return .sent(count)
                }
            }
            guard count < Fields.largestNumber else {
                throw PhoneError("This conversation is full.")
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
                json: try encode(message),
                inlineFile: inlineFile
            )
            let thread = try threadJSON(agentID: agentID, side: phoneSide, count: n, lastAt: sentAt, lastBody: text)
            do {
                try PhoneSession.store(
                    node, database: database, schema: ChatSchema.thread, hash: agentID, range: phoneSide, json: thread
                )
            } catch {
                return .stranded(n: n, problem: PhoneSession.redact(error.localizedDescription))
            }
            return .sent(n)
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

    /// True when this phone holds its own hello record, which it writes only after the Mac gave
    /// access. The roster proves nothing: it comes with the snapshot, before any access.
    static func saidHello(session: PhoneSession, database: String, phoneSide: String) async throws -> Bool {
        try await session.run { node in
            try PhoneSession.fetch(
                node, database: database, schema: ChatSchema.thread, hash: ChatKeys.helloHash, range: phoneSide
            ) != nil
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
    private static func prefix(_ database: String) -> String {
        "lastcorp.chat.shown." + database + "."
    }

    private static func baselineKey(_ database: String) -> String {
        "lastcorp.chat.baseline." + database
    }

    /// Nil until this phone has stored a count for the agent.
    static func shown(database: String, agentID: String) -> Int? {
        UserDefaults.standard.object(forKey: prefix(database) + agentID) as? Int
    }

    static func setShown(_ count: Int, database: String, agentID: String) {
        UserDefaults.standard.set(count, forKey: prefix(database) + agentID)
    }

    /// True once the history that was there when this phone connected has been marked as
    /// shown. An agent that appears after that starts with nothing shown.
    static func baselineDone(database: String) -> Bool {
        UserDefaults.standard.bool(forKey: baselineKey(database))
    }

    static func setBaselineDone(database: String) {
        UserDefaults.standard.set(true, forKey: baselineKey(database))
    }

    static func forget(database: String) {
        let defaults = UserDefaults.standard
        let shownPrefix = prefix(database)
        for key in defaults.dictionaryRepresentation().keys where key.hasPrefix(shownPrefix) {
            defaults.removeObject(forKey: key)
        }
        defaults.removeObject(forKey: baselineKey(database))
    }
}

/// The id of the chat database this phone has been connected to. It is not a secret. It is
/// what tells a connected phone whose Mac is away from a phone that never connected.
enum ConnectedState {
    private static let key = "lastcorp.connected.database"

    static var database: String? {
        UserDefaults.standard.string(forKey: key)
    }

    static func has(_ database: String) -> Bool {
        self.database == database
    }

    static func mark(_ database: String) {
        if !has(database) {
            UserDefaults.standard.set(database, forKey: key)
        }
    }

    static func clear() {
        UserDefaults.standard.removeObject(forKey: key)
    }
}
