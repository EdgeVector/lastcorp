import Foundation
import LastDB
import LastDBDevices

struct PhoneError: Error, LocalizedError, Sendable {
    var message: String
    var errorDescription: String? { message }
    init(_ message: String) { self.message = message }
}

/// One thread with a 64 MiB stack that runs every call into the LastDB core, in order.
/// Opening a node, a grant check and a sync turn need more stack than a Swift task has.
/// The LastDB SDK's `async` helpers use `Task.detached`, which is not enough here.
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

/// The phone's own LastDB node, in Application Support. The phone is a separate node from
/// the Mac. Its seed comes from the Mac's connect code and is kept in the Keychain: the
/// node is always opened with that seed and never creates an identity of its own.
final class PhoneSession: @unchecked Sendable {
    static let databaseName = "lastcorp-chat"
    static let defaultRelay = "https://api.lastdb.com"

    private let core = CoreThread()
    private var db: LastDB?
    /// How far this phone has read each database's change list. Used on the core thread only.
    private var heard: [String: (list: String, through: UInt64)] = [:]
    /// Databases with changes read by a call that then failed. The next call reports them.
    private var owed: Set<String> = []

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

    /// The bytes the node keeps on this phone.
    static func storedBytes() -> Int64 {
        guard let home = try? homeLocation(),
              let files = FileManager.default.enumerator(at: home, includingPropertiesForKeys: [.fileSizeKey])
        else { return 0 }
        var total: Int64 = 0
        while let file = files.nextObject() as? URL {
            total += Int64((try? file.resourceValues(forKeys: [.fileSizeKey]))?.fileSize ?? 0)
        }
        return total
    }

    static func devicesDirectory() throws -> URL {
        try FileManager.default.url(
            for: .applicationSupportDirectory, in: .userDomainMask,
            appropriateFor: nil, create: true
        ).appendingPathComponent("LastCorp-device", isDirectory: true)
    }

    static func legacyHome() throws -> URL {
        try FileManager.default.url(
            for: .applicationSupportDirectory,
            in: .userDomainMask,
            appropriateFor: nil,
            create: true
        )
        .appendingPathComponent("LastCorp", isDirectory: true)
        .appendingPathComponent("node", isDirectory: true)
    }

    private static func homeLocation() throws -> URL {
        let directory = try devicesDirectory()
        if FileManager.default.fileExists(atPath: directory.path) {
            return directory.appendingPathComponent("node", isDirectory: true)
        }
        return try legacyHome()
    }

    static func homeURL() throws -> URL {
        let home = try homeLocation()
        try FileManager.default.createDirectory(at: home, withIntermediateDirectories: true)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: home.path)
        return home
    }

    /// Configuration that keeps every existing install's Keychain item and node home.
    private static func configuration(home: URL, seed: Data) -> Configuration {
        Configuration(
            dataDirectory: home,
            relayURL: relayURL,
            seedStore: PhoneSeedStore(),
            seed: seed,
            persistInjectedSeed: false,
            allowNewHomeWithoutSeed: false
        )
    }

    private func opened() throws -> LastDB {
        guard let db else { throw PhoneError("the node is not open") }
        return db
    }

    /// Open the node with the stored seed. The core does not write the seed to the home.
    func open(seed: Data) async throws {
        let home = try Self.homeURL()
        try await core.run { [self] in
            db = try Self.redacted {
                try LastDB.open(Self.configuration(home: home, seed: seed))
            }
        }
    }

    /// Close the node and keep its home, so it can be opened again.
    func closeChecked() async throws {
        try await core.run { [self] in
            if let open = db { try open.close() }
            db = nil
            heard.removeAll()
            owed.removeAll()
        }
    }

    func close() async { try? await closeChecked() }

    /// Close the node and delete its home, so the next open starts clean. The node's
    /// lock on the home ends when the node is released.
    func closeAndDeleteHome() async throws {
        let home = try Self.homeLocation()
        try await core.run { [self] in
            if let open = db { try open.close() }
            db = nil
            heard.removeAll()
            owed.removeAll()
            if FileManager.default.fileExists(atPath: home.path) {
                try FileManager.default.removeItem(at: home)
            }
        }
    }

    /// Register this node's identity with LastDB Cloud. A node that is registered returns at once.
    func connect() async throws {
        let dev = Self.usesDev
        try await core.run { [self] in
            let db = try opened()
            try Self.redacted {
                if dev {
                    try db.connectDev()
                } else {
                    try db.connectCloud()
                }
            }
        }
    }

    func nodeKey() async throws -> String {
        try await core.run { [self] in
            let db = try opened()
            return try Self.redacted { try db.nodeKey() }
        }
    }

    /// The id of the chat database on this phone, or nil before the link was accepted.
    func joinedDatabase() async throws -> String? {
        try await core.run { [self] in
            let db = try opened()
            let rows = try Self.redacted { try db.listDatabases() }
            let list = try Self.devicesDirectory().appendingPathComponent("databases.json")
            if FileManager.default.fileExists(atPath: list.path) {
                let data = try Data(contentsOf: list)
                let databases = try JSONDecoder().decode([LastDBDevice.Database].self, from: data)
                let matches = databases.filter { $0.name == Self.databaseName }
                guard matches.count == 1, let selected = matches.first,
                      rows.contains(where: { $0.id == selected.id }) else {
                    throw PhoneError("The phone's chat database is missing or ambiguous. Its data has been kept.")
                }
                return selected.id
            }
            let matches = rows.filter { $0.name == Self.databaseName }
            guard matches.count <= 1 else {
                throw PhoneError("More than one chat database was found. The phone's data has been kept.")
            }
            return matches.first?.id
        }
    }

    /// Add the database the share link names. Reading it still needs the Mac's grant.
    func join(link: String) async throws -> String {
        try await core.run { [self] in
            let db = try opened()
            let added = try Self.redacted {
                try db.acceptLink(link: link, name: Self.databaseName)
            }
            return added.id
        }
    }

    /// Send what this phone wrote and read what others wrote. `changed` says whether any record
    /// in `database` changed since the last call. `trouble` is what to tell the person about
    /// `database`, or empty: some chats can arrive in a sync that could not do everything. Initial
    /// device setup waits for its grant separately; a sync refusal here must remain visible.
    func syncTick(database: String) async throws -> (changed: Bool, trouble: String) {
        try await core.run { [self] in
            let db = try opened()
            // One turn for each database: a chat send waits behind this call.
            let report = try Self.redacted { try db.sync(budget: .zero) }
            let news = try Self.redacted {
                try db.changes(database: database, after: heard[database]?.through ?? 0)
            }
            if heard[database]?.list != news.id || news.gap || !news.changes.isEmpty {
                owed.insert(database)
            }
            heard[database] = (news.id, news.head)
            let trouble = report.databases.first(where: { $0.id == database }).flatMap(Self.trouble) ?? ""
            return (owed.remove(database) != nil, trouble)
        }
    }

    /// What to tell the person about the sync of one database, or nil when there is nothing.
    private static func trouble(_ database: DatabaseSync) -> String? {
        switch database.outcome {
        case .ok: return nil
        case .noAccess: return "LastDB Cloud has not allowed this phone to sync. Messages on this phone may not have been sent."
        case .offline: return "Offline. What you write is sent when this phone is online again."
        case .paymentRequired: return "Chats are not syncing: LastDB Cloud needs a plan. What you write stays on this phone until then."
        case .linkOutdated: return "The chat database moved. On your Mac, choose Connect a phone, then scan the new code."
        case .failed: return redact(database.reason ?? "The sync failed.")
        }
    }

    /// `read`, `submit`, `write`, or nil while this node holds no grant.
    func role(database: String) async throws -> String? {
        try await core.run { [self] in
            let db = try opened()
            return try Self.redacted { try db.databaseRole(database: database) }
        }
    }

    /// Run several reads and writes in one visit to the core thread. Nothing else reaches
    /// the node between them, so a count read here is still true when the write follows.
    func run<T>(_ work: @escaping (LastDB) throws -> T) async throws -> T {
        try await core.run { [self] in
            let db = try opened()
            return try Self.redacted { try work(db) }
        }
    }

    /// One record by exact key, or nil when there is none.
    static func fetch(
        _ node: LastDB, database: String, schema: String, hash: String, range: String?
    ) throws -> PhoneRecord? {
        let found = try node.getRecord(database: database, schema: schema, hash: hash, range: range)
        return found.map { PhoneRecord(hash: $0.hash, range: $0.range, json: $0.recordJson) }
    }

    /// Create or replace one record.
    static func store(
        _ node: LastDB,
        database: String,
        schema: String,
        hash: String,
        range: String?,
        json: String,
        inlineFile: AttachedBytes? = nil
    ) throws {
        _ = try node.putRecord(RecordWrite(
            database: database,
            schema: schema,
            hash: hash,
            range: range,
            recordJson: json,
            file: nil,
            inlineFile: inlineFile
        ))
    }

    static func redacted<T>(_ body: () throws -> T) throws -> T {
        do {
            return try body()
        } catch let error as PhoneError {
            throw error
        } catch let error as FfiError {
            // The description of this error is its Swift source form; the node's words are inside.
            throw PhoneError(redact(error.nodeMessage ?? error.localizedDescription))
        } catch {
            throw PhoneError(redact(error.localizedDescription))
        }
    }

    /// Drop an error that carries a share link or a connect code.
    static func redact(_ text: String) -> String {
        if text.contains("lastdb-read-v") || text.contains(ConnectCode.family) || text.contains(DeviceCode.family) {
            return "an error included a secret and was redacted"
        }
        return text
    }
}
