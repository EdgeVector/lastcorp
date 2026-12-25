import SwiftUI

@main
struct LastCorpApp: App {
    @StateObject private var model = AppModel()

    var body: some Scene {
        WindowGroup {
            RootView()
                .environmentObject(model)
        }
    }
}

/// What the screen shows, and the steps that move it on: read the Mac's connect code, keep
/// its seed, open the node with it, accept the share link, wait for the Mac's grant, write
/// the hello record, then read the conversations.
@MainActor
final class AppModel: ObservableObject {
    enum Stage: Equatable {
        case starting
        case welcome
        case connecting
        case ready
        case failed(String)
    }

    /// The lines of the connecting screen, in order.
    enum ConnectStep: Int, CaseIterable {
        case found
        case access
        case download

        var title: String {
            switch self {
            case .found: return "Found your company"
            case .access: return "Getting access"
            case .download: return "Downloading your conversations"
            }
        }
    }

    @Published var stage: Stage = .starting
    /// The step in progress. The steps before it are done.
    @Published var connectStep = ConnectStep.found
    /// Why connecting stopped, or empty while it runs.
    @Published var connectError = ""
    @Published var nodeKey = ""
    @Published var lastError = ""
    @Published var role = ""
    @Published var busy = false
    @Published var chat = ChatState()
    /// Agent id -> the messages of the conversation that is open or was open.
    @Published var conversations: [String: [ChatMessage]] = [:]
    /// Agent id -> the agent-side count this phone last showed.
    @Published var shown: [String: Int] = [:]

    private let session = PhoneSession()
    private var database: String?
    private var started = false
    private var connecting = false
    private var environmentCodeUsed = false
    /// True while this node is not registered with LastDB Cloud.
    private var registrationPending = false
    /// True once the Mac's grant was seen on this node.
    private var gotAccess = false
    /// True when a scan is finishing, false when a connected phone is starting.
    private var firstConnect = false
    private var helloPresent = false
    private var proofWritten = false
    private var openAgent: String?

    private static let proofMode = PhoneSession.environment("LASTCORP_PROOF") == "1"
    private static let syncTurnsPerWait = 240
    private static let downloadTurns = 20
    private static let proofMessage = "A message from the LastCorp phone app, written by its proof run."

    /// This phone's side of every conversation.
    var side: String { ChatKeys.phoneSide(nodeKey: nodeKey) }

    func start() async {
        guard !started else { return }
        started = true
        do {
            guard let seed = try SeedStore.load() else {
                await welcomeOrEnvironmentCode()
                return
            }
            try await session.open(seed: seed)
            try await identify()
            database = try await session.joinedDatabase()
            if database != nil {
                firstConnect = false
                await enter()
            } else {
                // A seed without the database: the app's data is new. A scan starts clean.
                await welcomeOrEnvironmentCode()
            }
        } catch {
            stage = .failed(error.localizedDescription)
        }
    }

    private func welcomeOrEnvironmentCode() async {
        if !environmentCodeUsed, let code = PhoneSession.environment("LASTCORP_CONNECT_CODE") {
            environmentCodeUsed = true
            await connect(code: code)
        } else {
            showWelcome()
        }
    }

    private func showWelcome() {
        stage = .welcome
        if Self.proofMode {
            Proof.noteStage("welcome", database: PhoneSession.databaseName)
        }
    }

    private func stopConnecting(_ message: String) {
        connectError = message
        if Self.proofMode {
            Proof.noteStage("connect_failed", database: PhoneSession.databaseName, error: message)
        }
    }

    /// The node key, and registration with LastDB Cloud. A failed registration is tried
    /// again with each sync turn of the wait for access.
    private func identify() async throws {
        nodeKey = try await session.nodeKey()
        Proof.noteNodeKey(nodeKey)
        do {
            try await session.connect()
            registrationPending = false
        } catch {
            registrationPending = true
            lastError = "LastDB Cloud: \(error.localizedDescription)"
        }
    }

    /// Connect with the code the Mac shows. Any identity and data this phone had are replaced.
    func connect(code: String) async {
        guard !connecting else { return }
        connecting = true
        defer { connecting = false }
        stage = .connecting
        connectStep = .found
        connectError = ""
        lastError = ""
        gotAccess = false
        firstConnect = true
        helloPresent = false
        do {
            let decoded = try ConnectCode.decode(code)
            try await session.closeAndDeleteHome()
            database = nil
            nodeKey = ""
            role = ""
            chat = ChatState()
            conversations = [:]
            shown = [:]
            try SeedStore.save(decoded.seed)
            try await session.open(seed: decoded.seed)
            try await identify()
            database = try await session.join(link: decoded.link)
        } catch {
            stopConnecting(error.localizedDescription)
            return
        }
        await enter()
    }

    /// The button under a connecting error. A node that got access goes on from where it
    /// stopped. A node that never got access is discarded with its seed, and the welcome
    /// screen asks for a new code.
    func tryAgain() async {
        guard !connecting else { return }
        if gotAccess, database != nil {
            connecting = true
            defer { connecting = false }
            await enter()
            return
        }
        try? await session.closeAndDeleteHome()
        SeedStore.delete()
        database = nil
        nodeKey = ""
        role = ""
        lastError = ""
        connectError = ""
        showWelcome()
    }

    /// Sync until the Mac's grant shows, write the hello record, then read the conversations.
    /// A scan needs `write`. A phone that is already connected goes on with any role. The
    /// roster may arrive later: the chat list shows an empty state until it does.
    private func enter() async {
        guard let database else {
            showWelcome()
            return
        }
        stage = .connecting
        connectStep = .access
        connectError = ""
        var held: String?
        var granted = false
        for _ in 1...Self.syncTurnsPerWait {
            if registrationPending, (try? await session.connect()) != nil {
                registrationPending = false
            }
            do {
                _ = try await session.syncTick()
                lastError = ""
            } catch {
                lastError = error.localizedDescription
            }
            held = (try? await session.role(database: database)) ?? nil
            role = held ?? ""
            granted = firstConnect ? held == "write" : held != nil
            if granted { break }
            try? await Task.sleep(nanoseconds: 500_000_000)
        }
        guard granted else {
            stopConnecting(
                lastError.isEmpty
                    ? "Your Mac did not give this phone access. On your Mac, choose Connect a phone again, then scan the new code."
                    : lastError
            )
            return
        }
        gotAccess = true
        connectStep = .download

        if held == "write" {
            do {
                _ = try await ChatStore.hello(session: session, database: database, phoneSide: side)
                helloPresent = true
            } catch {
                stopConnecting(error.localizedDescription)
                return
            }
        }
        if firstConnect {
            // Upload the hello record and wait a short time for the roster.
            for _ in 0..<Self.downloadTurns {
                do {
                    _ = try await session.syncTick()
                    lastError = ""
                } catch {
                    lastError = error.localizedDescription
                }
                await reload()
                let pending = (try? await session.uploadPending()) ?? false
                if chat.rosterFound, !pending { break }
                try? await Task.sleep(nanoseconds: 500_000_000)
            }
        } else {
            await reload()
        }
        stage = .ready
        await writeProofIfReady()
    }

    /// One sync turn, then read again when the turn reports a change or `force` is set.
    func refresh(force: Bool = false) async {
        guard let database, stage == .ready, !busy else { return }
        busy = true
        defer { busy = false }
        var changed = force || !chat.rosterFound
        do {
            if try await session.syncTick() {
                changed = true
            }
            lastError = ""
        } catch {
            lastError = error.localizedDescription
        }
        role = ((try? await session.role(database: database)) ?? nil) ?? ""
        if changed {
            await reload()
            await writeProofIfReady()
        }
    }

    /// Read the roster and the thread records, then the open conversation.
    private func reload() async {
        guard let database else { return }
        do {
            let read = try await ChatStore.load(session: session, database: database, phoneSide: side)
            var counts: [String: Int] = [:]
            for thread in read.threads {
                if let seen = ReadState.shown(database: database, agentID: thread.id) {
                    counts[thread.id] = seen
                } else {
                    // The first sight of a thread: its history is not news.
                    ReadState.setShown(thread.agentCount, database: database, agentID: thread.id)
                    counts[thread.id] = thread.agentCount
                }
            }
            if read != chat { chat = read }
            if counts != shown { shown = counts }
        } catch {
            lastError = error.localizedDescription
            return
        }
        if let openAgent {
            await loadConversation(openAgent)
        }
    }

    private func loadConversation(_ agentID: String) async {
        guard let database, let thread = chat.thread(agentID) else { return }
        do {
            let messages = try await ChatStore.conversation(session: session, database: database, thread: thread)
            if conversations[agentID] != messages {
                conversations[agentID] = messages
            }
            if openAgent == agentID {
                markShown(thread)
            }
        } catch {
            lastError = error.localizedDescription
        }
    }

    private func markShown(_ thread: AgentThread) {
        guard let database, shown[thread.id] != thread.agentCount else { return }
        ReadState.setShown(thread.agentCount, database: database, agentID: thread.id)
        shown[thread.id] = thread.agentCount
    }

    /// The agent's messages this phone has not shown yet.
    func unread(_ thread: AgentThread) -> Int {
        max(0, thread.agentCount - (shown[thread.id] ?? 0))
    }

    /// True when the Mac has put this phone's message in the agent's inbox.
    func delivered(_ message: ChatMessage, in thread: AgentThread) -> Bool {
        message.side == side && (thread.delivered[side] ?? 0) >= message.n
    }

    func openConversation(_ agentID: String) async {
        openAgent = agentID
        await loadConversation(agentID)
    }

    func closeConversation(_ agentID: String) {
        if openAgent == agentID {
            openAgent = nil
        }
    }

    /// Write one message to an agent. Returns an error text, or nil when it was written.
    func send(to agentID: String, body: String) async -> String? {
        guard let database else { return "This phone has not joined a database." }
        do {
            _ = try await ChatStore.send(
                session: session, database: database, agentID: agentID, phoneSide: side, body: body
            )
        } catch {
            return error.localizedDescription
        }
        await reload()
        if openAgent != agentID {
            await loadConversation(agentID)
        }
        // Push the new records now, without holding the composer. The loop's next turn
        // retries a push that failed.
        Task { [session] in
            _ = try? await session.syncTick()
        }
        return nil
    }

    /// The report of an unattended run, written once, after the first read that found a roster.
    private func writeProofIfReady() async {
        guard Self.proofMode, !proofWritten, chat.rosterFound, let database else { return }
        proofWritten = true
        var messageWritten = false
        var messageNumber: Any = NSNull()
        if let agent = PhoneSession.environment("LASTCORP_PROOF_MESSAGE_AGENT") {
            do {
                let n = try await ChatStore.send(
                    session: session, database: database, agentID: agent, phoneSide: side, body: Self.proofMessage
                )
                messageWritten = true
                messageNumber = n
                for _ in 0..<20 {
                    _ = try await session.syncTick()
                }
            } catch {
                lastError = error.localizedDescription
            }
            await reload()
        }
        let newest = chat.threads
            .compactMap { $0.sides[ChatKeys.agentSide] }
            .filter { $0.count > 0 }
            .map(\.lastAt)
            .max() ?? ""
        Proof.write([
            "database": database,
            "database_name": PhoneSession.databaseName,
            "node_key": nodeKey,
            "side": side,
            "role": role,
            "agents": chat.threads.count,
            "threads_with_messages": chat.threads.filter(\.hasMessages).count,
            "newest_agent_message_at": newest,
            "last_error": lastError,
            "hello_written": helloPresent,
            "message_written": messageWritten,
            "message_n": messageNumber,
        ])
    }
}

/// What an unattended run leaves behind: the node key when a node is open, the screen the
/// run stopped at when it has no connect code or could not connect, and one report after the
/// roster was read. None of them holds the connect code, the seed or the share link.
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

    static func noteStage(_ stage: String, database: String, error: String? = nil) {
        var report = ["stage": stage, "database_name": database]
        if let error {
            report["error"] = PhoneSession.redact(error)
        }
        emit(report, tag: "LASTCORP_STAGE", file: "stage.json")
    }

    static func write(_ report: [String: Any]) {
        emit(report, tag: "LASTCORP_PROOF", file: "proof.json")
    }

    private static func emit(_ report: [String: Any], tag: String, file: String) {
        guard let data = try? JSONSerialization.data(withJSONObject: report, options: [.sortedKeys]),
              let text = String(data: data, encoding: .utf8)
        else { return }
        print("\(tag) \(text)")
        fflush(stdout)
        if let url = documents()?.appendingPathComponent(file) {
            try? data.write(to: url, options: .atomic)
        }
    }
}
