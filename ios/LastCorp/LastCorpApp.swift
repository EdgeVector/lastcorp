import SwiftUI

@main
struct LastCorpApp: App {
    @StateObject private var model = AppModel()

    init() {
        PhoneSession.suppressRecoveryPhraseLogging()
    }

    var body: some Scene {
        WindowGroup {
            RootView()
                .environmentObject(model)
        }
    }
}

/// What the screen shows, and the steps that move it on: open the node, confirm the phrase,
/// register, accept the share link, wait for the Mac's grant, then read the company.
@MainActor
final class AppModel: ObservableObject {
    enum Stage: Equatable {
        case starting
        case phrase(String)
        case join
        case syncing
        case ready
        case failed(String)
    }

    @Published var stage: Stage = .starting
    @Published var nodeKey = ""
    @Published var link = PhoneSession.environment("LASTCORP_SHARE_LINK") ?? ""
    @Published var progress = ""
    @Published var lastError = ""
    @Published var role = ""
    @Published var company = Company()
    @Published var busy = false
    @Published var sentNote = ""

    private let session = PhoneSession()
    private var database: String?
    private var started = false
    private var proofWritten = false

    private static let proofMode = PhoneSession.environment("LASTCORP_PROOF") == "1"
    private static let syncTurnsPerWait = 240

    func start() async {
        guard !started else { return }
        started = true
        do {
            if let phrase = try await session.open() {
                if Self.proofMode {
                    // An unattended run has nobody to read the words. They are never shown or logged.
                    try await session.confirmPhrase()
                } else {
                    stage = .phrase(phrase)
                    return
                }
            }
            await afterPhrase()
        } catch {
            stage = .failed(error.localizedDescription)
        }
    }

    func confirmPhrase() async {
        do {
            try await session.confirmPhrase()
            await afterPhrase()
        } catch {
            stage = .failed(error.localizedDescription)
        }
    }

    private func afterPhrase() async {
        do {
            nodeKey = try await session.nodeKey()
            Proof.noteNodeKey(nodeKey)
            do {
                try await session.connect()
            } catch {
                lastError = "LastDB Cloud: \(error.localizedDescription)"
            }
            database = try await session.joinedDatabase()
            if database != nil {
                await waitForCompany()
            } else if !link.isEmpty {
                await join()
            } else {
                stage = .join
            }
        } catch {
            stage = .failed(error.localizedDescription)
        }
    }

    func join() async {
        let entered = link.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !entered.isEmpty else { return }
        busy = true
        defer { busy = false }
        do {
            if lastError.hasPrefix("LastDB Cloud:") {
                try await session.connect()
                lastError = ""
            }
            database = try await session.join(link: entered)
            link = ""
            await waitForCompany()
        } catch {
            lastError = error.localizedDescription
            stage = .join
        }
    }

    /// Sync until the Mac's grant arrived and the company reads.
    func waitForCompany() async {
        guard let database else {
            stage = .join
            return
        }
        stage = .syncing
        for turn in 1...Self.syncTurnsPerWait {
            progress = "Sync turn \(turn)"
            do {
                try await session.syncTick()
                lastError = ""
            } catch {
                lastError = error.localizedDescription
            }
            let held = (try? await session.role(database: database)) ?? nil
            role = held ?? ""
            if held != nil {
                let read = await Company.load(session: session, database: database)
                if !read.agents.isEmpty || read.digest != nil {
                    company = read
                    stage = .ready
                    await writeProof()
                    return
                }
                progress = "Sync turn \(turn): access is \(held ?? ""), the records have not arrived"
            } else {
                progress = "Sync turn \(turn): waiting for the Mac to grant this phone's key"
            }
            try? await Task.sleep(nanoseconds: 500_000_000)
        }
        if lastError.isEmpty {
            lastError = "The company's records did not arrive. Check the grant on the Mac, then try again."
        }
    }

    func refresh() async {
        guard let database, stage == .ready, !busy else { return }
        busy = true
        defer { busy = false }
        do {
            try await session.syncTick()
            lastError = ""
        } catch {
            lastError = error.localizedDescription
        }
        role = ((try? await session.role(database: database)) ?? nil) ?? ""
        company = await Company.load(session: session, database: database)
    }

    func send(to agent: String, body: String) async -> Bool {
        guard let database else { return false }
        do {
            let id = try await OwnerMail.send(session: session, database: database, to: agent, body: body)
            sentNote = "Sent \(id)"
            try? await session.syncTick()
            return true
        } catch {
            sentNote = error.localizedDescription
            return false
        }
    }

    private func writeProof() async {
        guard Self.proofMode, !proofWritten, let database else { return }
        proofWritten = true
        var messageWritten = false
        var messageError = ""
        if let agent = PhoneSession.environment("LASTCORP_PROOF_MESSAGE_AGENT") {
            do {
                _ = try await OwnerMail.send(
                    session: session,
                    database: database,
                    to: agent,
                    body: "A message from the LastCorp phone app, written by its proof run."
                )
                messageWritten = true
                for _ in 0..<20 {
                    try await session.syncTick()
                }
            } catch {
                messageError = error.localizedDescription
            }
        }
        Proof.write([
            "node_key": nodeKey,
            "database": database,
            "role": role,
            "agents": company.agents.count,
            "agents_error": company.agentsError,
            "work_items": company.work.count,
            "work_error": company.workError,
            "digest_date": company.digest?.date ?? "",
            "digest_compiled_at": company.digest?.compiledAt ?? "",
            "charter_bytes": company.charter.utf8.count,
            "message_written": messageWritten,
            "message_error": messageError,
            "last_error": lastError,
        ])
    }
}

/// What an unattended run leaves behind: the node key as soon as the node is open, and one
/// report after the company was read. Neither holds the recovery phrase or the share link.
enum Proof {
    private static func documents() -> URL? {
        FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first
    }

    static func noteNodeKey(_ key: String) {
        print("LASTCORP_NODE_KEY \(key)")
        fflush(stdout)
        if let url = documents()?.appendingPathComponent("node-key.txt") {
            try? (key + "\n").write(to: url, atomically: true, encoding: .utf8)
        }
    }

    static func write(_ report: [String: Any]) {
        guard let data = try? JSONSerialization.data(withJSONObject: report, options: [.sortedKeys]),
              let text = String(data: data, encoding: .utf8)
        else { return }
        print("LASTCORP_PROOF \(text)")
        fflush(stdout)
        if let url = documents()?.appendingPathComponent("proof.json") {
            try? data.write(to: url, options: .atomic)
        }
    }
}
