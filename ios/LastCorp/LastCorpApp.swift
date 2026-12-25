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
/// register, accept the share link, wait for the Mac's grant, then read the conversations.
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
    @Published var busy = false
    @Published var chat = ChatState()
    /// Agent id -> the messages of the conversation that is open or was open.
    @Published var conversations: [String: [ChatMessage]] = [:]
    /// Agent id -> the agent-side count this phone last showed.
    @Published var shown: [String: Int] = [:]

    private let session = PhoneSession()
    private var database: String?
    private var started = false
    private var proofWritten = false
    private var openAgent: String?

    private static let proofMode = PhoneSession.environment("LASTCORP_PROOF") == "1"
    private static let syncTurnsPerWait = 240
    private static let proofMessage = "A message from the LastCorp phone app, written by its proof run."

    /// This phone's side of every conversation.
    var side: String { ChatKeys.phoneSide(nodeKey: nodeKey) }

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
                await waitForChat()
            } else if !link.isEmpty {
                await join()
            } else {
                showJoin()
            }
        } catch {
            stage = .failed(error.localizedDescription)
        }
    }

    private func showJoin() {
        stage = .join
        if Self.proofMode {
            Proof.noteStage("join", database: PhoneSession.databaseName, side: side)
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
            await waitForChat()
        } catch {
            lastError = error.localizedDescription
            showJoin()
        }
    }

    /// Sync until the Mac's grant arrived. The roster may arrive later: the chat list
    /// shows an empty state until it does.
    func waitForChat() async {
        guard let database else {
            showJoin()
            return
        }
        stage = .syncing
        for turn in 1...Self.syncTurnsPerWait {
            progress = "Sync turn \(turn)"
            do {
                _ = try await session.syncTick()
                lastError = ""
            } catch {
                lastError = error.localizedDescription
            }
            let held = (try? await session.role(database: database)) ?? nil
            role = held ?? ""
            if held != nil {
                await reload()
                stage = .ready
                await writeProofIfReady()
                return
            }
            progress = "Sync turn \(turn): waiting for the Mac to grant this phone's key"
            try? await Task.sleep(nanoseconds: 500_000_000)
        }
        if lastError.isEmpty {
            lastError = "The grant did not arrive. Check the grant on the Mac, then try again."
        }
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
            "message_written": messageWritten,
            "message_n": messageNumber,
        ])
    }
}

/// What an unattended run leaves behind: the node key as soon as the node is open, the join
/// screen when the run has no share link, and one report after the roster was read. None of
/// them holds the recovery phrase or the share link.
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

    static func noteStage(_ stage: String, database: String, side: String) {
        emit(["stage": stage, "database_name": database, "side": side], tag: "LASTCORP_STAGE", file: "stage.json")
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
