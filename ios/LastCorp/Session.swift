import Foundation

struct PhoneError: Error, LocalizedError, Sendable {
    var message: String
    var errorDescription: String? { message }
    init(_ message: String) { self.message = message }
}

/// One thread with a 64 MiB stack that runs every call into the LastDB core, in order.
/// Opening a node, a grant check and a sync turn need more stack than a Swift task has.
final class CoreThread: @unchecked Sendable {
    private let condition = NSCondition()
    private var jobs: [() -> Void] = []

    init() {
        let thread = Thread { [condition] in
            while true {
                condition.lock()
                while self.jobs.isEmpty {
                    condition.wait()
                }
                let job = self.jobs.removeFirst()
                condition.unlock()
                job()
            }
        }
        thread.name = "lastdb-core"
        thread.stackSize = 64 * 1024 * 1024
        thread.start()
    }

    func run<T>(_ work: @escaping () throws -> T) async throws -> T {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<T, Error>) in
            condition.lock()
            jobs.append {
                continuation.resume(with: Result(catching: work))
            }
            condition.signal()
            condition.unlock()
        }
    }
}

/// One record as the phone reads it: its key and its fields.
struct PhoneRecord: Sendable {
    var hash: String
    var range: String?
    var json: String
}

/// The phone's own LastDB node, in Application Support. The phone is not paired with the
/// Mac: it has its own identity, and the Mac grants that identity access to the company's
/// database. The seed stays in the core.
final class PhoneSession: @unchecked Sendable {
    static let databaseName = "lastcorp"
    static let defaultRelay = "https://api.lastdb.com"

    private let core = CoreThread()
    private var node: Node?

    static func environment(_ name: String) -> String? {
        let value = ProcessInfo.processInfo.environment[name]?
            .trimmingCharacters(in: .whitespacesAndNewlines)
        guard let value, !value.isEmpty else { return nil }
        return value
    }

    static var relayURL: String {
        environment("LASTCORP_RELAY_URL") ?? defaultRelay
    }

    static var usesDev: Bool {
        environment("LASTCORP_ENV") == "dev"
    }

    static func suppressRecoveryPhraseLogging() {
        setenv("LASTDB_SUPPRESS_RECOVERY_PHRASE", "1", 1)
    }

    static func homeURL() throws -> URL {
        let base = try FileManager.default.url(
            for: .applicationSupportDirectory,
            in: .userDomainMask,
            appropriateFor: nil,
            create: true
        )
        let home = base
            .appendingPathComponent("LastCorp", isDirectory: true)
            .appendingPathComponent("node", isDirectory: true)
        try FileManager.default.createDirectory(at: home, withIntermediateDirectories: true)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: home.path)
        return home
    }

    private func opened() throws -> Node {
        guard let node else { throw PhoneError("the node is not open") }
        return node
    }

    /// Open the node. Returns the recovery phrase when this start created the node, and nil
    /// when the node already existed.
    func open() async throws -> String? {
        Self.suppressRecoveryPhraseLogging()
        let home = try Self.homeURL()
        let relay = Self.relayURL
        return try await core.run { [self] in
            let started = try Self.redacted {
                try Node.open(dataDir: home.path, relayUrl: relay)
            }
            node = started
            // A node that already existed has no phrase to show, and says so with an error.
            guard let phrase = try? started.recoveryPhrase() else { return nil }
            let words = phrase.split(whereSeparator: { $0.isWhitespace })
            return words.count == 24 ? phrase : nil
        }
    }

    func confirmPhrase() async throws {
        try await core.run { [self] in
            let node = try opened()
            try Self.redacted { try node.confirmRecoveryPhrase() }
        }
    }

    /// Register this node's identity with LastDB Cloud. A node that is registered returns at once.
    func connect() async throws {
        let dev = Self.usesDev
        try await core.run { [self] in
            let node = try opened()
            try Self.redacted {
                if dev {
                    try node.connectDev()
                } else {
                    try node.connectCloud()
                }
            }
        }
    }

    func nodeKey() async throws -> String {
        try await core.run { [self] in
            let node = try opened()
            return try Self.redacted { try node.nodeKey() }
        }
    }

    /// The id of the company's database on this phone, or nil before the link was accepted.
    func joinedDatabase() async throws -> String? {
        try await core.run { [self] in
            let node = try opened()
            let rows = try Self.redacted { try node.listDatabases() }
            return rows.first(where: { $0.name == Self.databaseName })?.id
        }
    }

    /// Add the database the share link names. Reading it still needs the Mac's grant.
    func join(link: String) async throws -> String {
        try await core.run { [self] in
            let node = try opened()
            let added = try Self.redacted {
                try node.acceptLink(link: link, name: Self.databaseName)
            }
            return added.id
        }
    }

    func syncTick() async throws {
        try await core.run { [self] in
            let node = try opened()
            try Self.redacted { try node.syncTick() }
        }
    }

    /// `read`, `submit`, `write`, or nil while this node holds no grant.
    func role(database: String) async throws -> String? {
        try await core.run { [self] in
            let node = try opened()
            return try Self.redacted { try node.databaseRole(database: database) }
        }
    }

    func get(database: String, schema: String, hash: String, range: String?) async throws -> PhoneRecord? {
        try await core.run { [self] in
            let node = try opened()
            let found = try Self.redacted {
                try node.getRecord(database: database, schema: schema, hash: hash, range: range)
            }
            return found.map { PhoneRecord(hash: $0.hash, range: $0.range, json: $0.recordJson) }
        }
    }

    /// The primary keys of a schema. LastDB returns at most 4096 and refuses a longer list.
    func keys(database: String, schema: String) async throws -> [(hash: String, range: String?)] {
        try await core.run { [self] in
            let node = try opened()
            let rows = try Self.redacted {
                try node.listRecords(database: database, schema: schema)
            }
            return rows.map { (hash: $0.hash, range: $0.range) }
        }
    }

    /// Read many records by key in one visit to the core thread. A key with no record is left out.
    func getMany(
        database: String,
        schema: String,
        keys: [(hash: String, range: String?)]
    ) async throws -> [PhoneRecord] {
        try await core.run { [self] in
            let node = try opened()
            var out: [PhoneRecord] = []
            out.reserveCapacity(keys.count)
            for key in keys {
                let found = try Self.redacted {
                    try node.getRecord(database: database, schema: schema, hash: key.hash, range: key.range)
                }
                if let found {
                    out.append(PhoneRecord(hash: found.hash, range: found.range, json: found.recordJson))
                }
            }
            return out
        }
    }

    func put(database: String, schema: String, hash: String, range: String?, json: String) async throws {
        try await core.run { [self] in
            let node = try opened()
            _ = try Self.redacted {
                try node.putRecord(write: RecordWrite(
                    database: database,
                    schema: schema,
                    hash: hash,
                    range: range,
                    recordJson: json,
                    file: nil,
                    inlineFile: nil
                ))
            }
        }
    }

    static func redacted<T>(_ body: () throws -> T) throws -> T {
        do {
            return try body()
        } catch let error as PhoneError {
            throw error
        } catch {
            throw PhoneError(redact(error.localizedDescription))
        }
    }

    /// Drop an error that looks like recovery-phrase words or carries a share link.
    static func redact(_ text: String) -> String {
        if text.contains("lastdb-read-v") {
            return "an error included a share link and was redacted"
        }
        let words = text.split(whereSeparator: { $0.isWhitespace })
        if words.count >= 12 {
            for start in 0...(words.count - 12) {
                let window = words[start..<(start + 12)]
                if window.allSatisfy({ word in
                    word.count > 2 && word.allSatisfy { $0.isASCII && $0.isLetter }
                }) {
                    return "an error included recovery-phrase words and was redacted"
                }
            }
        }
        return text
    }
}
