import ImageIO
import LastDB
import LastDBDevices
import SwiftUI
import UIKit

/// A photo picked in a conversation composer, downscaled to fit a message record's inline
/// file attachment and hashed with the deterministic owner file id.
struct DraftPhoto: Equatable, @unchecked Sendable {
    var id: String
    var name: String
    var mediaType: String
    var data: Data
    var preview: UIImage

    var entry: ChatFileEntry {
        ChatFileEntry(
            id: id,
            name: name,
            agentID: "owner",
            size: data.count,
            createdAt: "",
            date: nil,
            mediaType: mediaType
        )
    }

    var markdownLink: String {
        "![\(name)](/files/\(id))"
    }

    static func == (lhs: DraftPhoto, rhs: DraftPhoto) -> Bool {
        lhs.id == rhs.id && lhs.name == rhs.name && lhs.data == rhs.data
    }

    nonisolated static func prepare(from rawData: Data, now: Date = Date()) -> DraftPhoto? {
        guard let sourceImage = decodeBaseImage(from: rawData, maxPixelSize: 1600) else {
            return nil
        }
        guard let jpegData = compressJPEG(sourceImage, maxBytes: FileStore.maxInlineBytes) else {
            return nil
        }
        let name = "photo-" + compactUTCStamp(now) + ".jpg"
        let id = FileStore.ownerFileID(name: name, bytes: jpegData)
        let preview = renderScaled(sourceImage, maxDimension: 160) ?? sourceImage
        return DraftPhoto(
            id: id,
            name: name,
            mediaType: "image/jpeg",
            data: jpegData,
            preview: preview
        )
    }

    nonisolated private static func decodeBaseImage(from data: Data, maxPixelSize: Int) -> UIImage? {
        if let source = CGImageSourceCreateWithData(data as CFData, nil) {
            let options: [CFString: Any] = [
                kCGImageSourceCreateThumbnailFromImageAlways: true,
                kCGImageSourceShouldCacheImmediately: true,
                kCGImageSourceCreateThumbnailWithTransform: true,
                kCGImageSourceThumbnailMaxPixelSize: maxPixelSize,
            ]
            if let cgImage = CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary) {
                return UIImage(cgImage: cgImage)
            }
        }
        return UIImage(data: data)
    }

    nonisolated private static func compressJPEG(_ image: UIImage, maxBytes: Int) -> Data? {
        let dimensions: [CGFloat] = [1600, 1440, 1280, 1080, 920, 768, 640, 512, 384, 256]
        let standardQualities: [CGFloat] = [0.78, 0.66, 0.54, 0.42]
        let fallbackQualities: [CGFloat] = [0.78, 0.66, 0.54, 0.42, 0.30, 0.20, 0.10]

        for (index, maxDimension) in dimensions.enumerated() {
            guard let scaled = renderScaled(image, maxDimension: maxDimension) else { continue }
            let qualities = index == dimensions.count - 1 ? fallbackQualities : standardQualities
            for quality in qualities {
                if let data = scaled.jpegData(compressionQuality: quality),
                   !data.isEmpty, data.count <= maxBytes {
                    return data
                }
            }
        }
        return nil
    }

    nonisolated private static func renderScaled(_ image: UIImage, maxDimension: CGFloat) -> UIImage? {
        let pixelWidth = image.size.width * image.scale
        let pixelHeight = image.size.height * image.scale
        let longest = max(pixelWidth, pixelHeight)
        guard longest > 0 else { return nil }
        let ratio = min(1, maxDimension / longest)
        let targetSize = CGSize(
            width: max(1, (pixelWidth * ratio).rounded()),
            height: max(1, (pixelHeight * ratio).rounded())
        )
        let format = UIGraphicsImageRendererFormat()
        format.scale = 1
        format.opaque = true
        return UIGraphicsImageRenderer(size: targetSize, format: format).image { context in
            UIColor.black.setFill()
            context.fill(CGRect(origin: .zero, size: targetSize))
            image.draw(in: CGRect(origin: .zero, size: targetSize))
        }
    }

    nonisolated private static func compactUTCStamp(_ date: Date) -> String {
        let formatter = DateFormatter()
        formatter.calendar = Calendar(identifier: .gregorian)
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.timeZone = TimeZone(secondsFromGMT: 0)
        formatter.dateFormat = "yyyyMMdd-HHmmss"
        return formatter.string(from: date)
    }
}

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
/// the hello record, then read the conversations. A phone that has been connected opens its
/// conversations at once, with or without the Mac, and is never discarded without a question.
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
        case download
        case finish

        var title: String {
            switch self {
            case .found: return "Found your company"
            case .download: return "Downloading your conversations"
            case .finish: return "Telling your Mac"
            }
        }
    }

    @Published var stage: Stage = .starting
    /// The step in progress. The steps before it are done.
    @Published var connectStep = ConnectStep.found
    /// Why connecting stopped, or empty while it runs.
    @Published var connectError = ""
    /// What the step in progress is doing, or empty while there is nothing to add.
    @Published private(set) var connectNote = ""
    @Published var nodeKey = ""
    @Published var lastError = ""
    @Published var role = ""
    /// True while a sync turn runs.
    @Published private(set) var busy = false
    @Published var chat = ChatState()
    /// The selected employee’s published board, or why it cannot be shown.
    @Published private(set) var boardState: BoardSnapshotState = .unavailable
    /// The files the agents created, as the index lists them.
    @Published private(set) var files = FileIndex()
    /// Incremented as chat and file sync reads complete so unloaded inline previews retry.
    @Published private(set) var syncRevision = 0
    /// Agent id -> the messages of the conversation that is open or was open.
    @Published var conversations: [String: [ChatMessage]] = [:]
    /// Agent id -> the latest successful load of the conversation while it was open.
    @Published private(set) var conversationLoadGenerations: [String: Int] = [:]
    /// Agent id -> the agent-side count this phone last showed.
    @Published var shown: [String: Int] = [:]
    /// Agent id -> the text in the composer.
    @Published var drafts: [String: String] = [:]
    /// Agent id -> a picked photo waiting in the composer.
    @Published var photoDrafts: [String: DraftPhoto] = [:]
    /// The agents a message is being written to.
    @Published private(set) var sending: Set<String> = []
    /// Agent id -> why the last send did not go through.
    @Published private(set) var sendErrors: [String: String] = [:]
    /// True while the chats are open and the Mac has not renewed this phone's access.
    @Published private(set) var waitingForMac = false
    /// True once access has been missing for as long as connecting waits for it.
    @Published private(set) var canConnectAgain = false

    private let session = PhoneSession()
    private var database: String?
    private var started = false
    private var connecting = false
    private var environmentCodeUsed = false
    /// True while this node is not registered with LastDB Cloud.
    private var registrationPending = false
    private var registrationError = ""
    /// True from a scan in this run until the phone is discarded or the app ends. Only then
    /// may a failed connect discard the phone without asking: the scan has just emptied it.
    private var firstConnect = false
    /// The setup of the code scanned in this run, until it is done. "Try again" goes on
    /// with it, so a lost connection does not cost the code.
    private var setup: DeviceCode?
    private var setupDevice: LastDBDevice?
    private var setupComplete = false
    private var helloPresent = false
    private var proofWritten = false
    private var openBoardAgent: String?
    private var boardGeneration = 0
    private var openAgent: String?
    private var nextConversationOpenGeneration = 0
    private var conversationOpenGenerations: [String: Int] = [:]
    private var nextConversationLoadRequestGeneration = 0
    /// Agent id -> the newest conversation read that may publish into its cache.
    private var conversationLoadRequestGenerations: [String: Int] = [:]
    private var nextConversationLoadGeneration = 0
    /// Agent id -> the agent count represented by its latest successful open load.
    private var loadedAgentCounts: [String: Int] = [:]
    /// Callers that wait for the running sync turn to end.
    private var turnWaiters: [CheckedContinuation<Void, Never>] = []
    /// True when a read failed after a change: the next turn reads again.
    private var reloadOwed = false
    private var accessMissingSince: Date?
    /// Agent id -> a message that was written while its thread record was not.
    private var stranded: [String: (n: Int, text: String, photoID: String?, composer: Bool)] = [:]
    /// File id -> the fetch of it that is running.
    private var fileFetches: [String: Task<URL, Error>] = [:]

    private static let proofMode = PhoneSession.environment("LASTCORP_PROOF") == "1"
    private static let syncTurnsPerWait = 240
    private static let downloadTurns = 20
    /// How long connecting waits for access: `syncTurnsPerWait` half seconds.
    private static let accessWait: TimeInterval = 120
    private static let proofMessage = "A message from the LastCorp phone app, written by its proof run."

    /// This phone's side of every conversation.
    var side: String { ChatKeys.phoneSide(nodeKey: nodeKey) }

    /// True under a connecting error when "Try again" keeps what is on this phone. The
    /// screen then also offers "Connect again", which asks first.
    var keepsDataOnTryAgain: Bool { true }

    func start() async {
        guard !started else { return }
        started = true
        do {
            guard let seed = try PhoneSeedStore().load() else {
                let devicePath = try PhoneSession.devicesDirectory().path
                let legacyPath = try PhoneSession.legacyHome().path
                if FileManager.default.fileExists(atPath: devicePath) ||
                    FileManager.default.fileExists(atPath: legacyPath) {
                    throw PhoneError("Phone data exists but its key is missing. The data has been kept.")
                }
                await welcomeOrEnvironmentCode()
                return
            }
            try await session.open(seed: seed)
            try await identify()
            database = try await session.joinedDatabase()
            guard let database else {
                throw PhoneError("Phone setup was interrupted before the chat database was available and cannot resume after restart. Its data has been kept. Connect again removes the retained phone data and requires a new code from your Mac.")
            }
            firstConnect = FileManager.default.fileExists(atPath: try PhoneSession.devicesDirectory().path)
                && !ConnectedState.has(database)
            if !ConnectedState.has(database),
               (try? await ChatStore.saidHello(session: session, database: database, phoneSide: side)) == true {
                ConnectedState.mark(database)
            }
            if ConnectedState.has(database) {
                await openChats()
            } else {
                await enter()
            }
        } catch {
            stage = .failed(error.localizedDescription)
        }
    }

    /// The button of the screen that says the app could not start: start once more.
    func retryStart() async {
        guard case .failed = stage else { return }
        stage = .starting
        await session.close()
        started = false
        await start()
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
        if Self.proofMode {
            Proof.noteNodeKey(nodeKey)
        }
        registrationPending = true
        await register()
        lastError = registrationError
    }

    /// Register this phone on LastDB Cloud when that is still to do. A failure stays on the
    /// screen until a later try succeeds: without it a phone that cannot register looks slow.
    private func register() async {
        guard registrationPending else { return }
        do {
            try await session.connect()
            registrationPending = false
            registrationError = ""
        } catch {
            registrationError = "LastDB Cloud: \(error.localizedDescription)"
        }
    }

    /// Connect with the code the Mac shows. Any identity and data this phone had are replaced.
    /// Only the welcome screen leads here, and a connected phone never shows it.
    func connect(code: String) async {
        guard !connecting else { return }
        connecting = true
        defer { connecting = false }
        stage = .connecting
        connectStep = .found
        connectError = ""
        connectNote = ""
        lastError = ""
        firstConnect = true
        do {
            let decoded = try ConnectCode.decode(code)
            guard decoded.databases.filter({ $0.name == PhoneSession.databaseName }).count == 1 else {
                throw PhoneError("The code must contain exactly one LastCorp chat database.")
            }
            guard try PhoneSeedStore().load() == nil,
                  !FileManager.default.fileExists(atPath: try PhoneSession.devicesDirectory().path),
                  !FileManager.default.fileExists(atPath: try PhoneSession.legacyHome().path) else {
                throw PhoneError("Phone data already exists and has been kept. Connect again only after confirming its removal.")
            }
            forget()
            try await session.closeChecked()
            setupDevice = LastDBDevice(app: "LastCorp", relayURL: PhoneSession.relayURL,
                                       directory: try PhoneSession.devicesDirectory(), seedStore: PhoneSeedStore())
            setup = decoded
        } catch {
            stopConnecting(error.localizedDescription)
            return
        }
        await runSetup()
    }

    private func noteSetup(_ progress: DeviceSetup.Progress) {
        guard setup != nil, stage == .connecting else { return }
        connectStep = .download
        lastError = progress.problem ?? ""
    }

    /// Open the node of the scanned code, join the conversations and wait for the Mac's
    /// grant. It can run again after a failure and goes on where it stopped.
    private func runSetup() async {
        guard let setup, let setupDevice else { return }
        stage = .connecting
        connectError = ""
        lastError = ""
        let progress = noteProgress()
        defer { progress.cancel() }
        do {
            if !setupComplete {
                let databases = try await setupDevice.connect(setup, patience: Self.accessWait) { [weak self] progress in
                    Task { @MainActor in self?.noteSetup(progress) }
                }
                let matches = databases.filter { $0.name == PhoneSession.databaseName }
                guard matches.count == 1, let selected = matches.first else {
                    throw PhoneError("The code must contain exactly one LastCorp chat database.")
                }
                database = selected.id
                setupComplete = true
            }
            try await setupDevice.close()
            try await session.closeChecked()
            guard let seed = try PhoneSeedStore().load() else { throw PhoneError("The phone key is missing.") }
            try await session.open(seed: seed)
            guard let database, try await session.joinedDatabase() == database else {
                throw PhoneError("The selected chat database could not be recovered.")
            }
            role = try await session.role(database: database) ?? ""
            guard role == "write" else {
                throw PhoneError("The phone does not have write access to the chat database. Its data has been kept.")
            }
            nodeKey = try await session.nodeKey()
        } catch let error as DeviceSetup.NoAccess {
            stopConnecting(error.problem
                ?? "Your Mac did not give this phone access. If the code is older than 10 minutes, choose Connect again and scan a new one.")
            return
        } catch {
            stopConnecting(error.localizedDescription)
            return
        }
        self.setup = nil
        self.setupDevice = nil
        registrationPending = false
        registrationError = ""
        lastError = ""
        if Self.proofMode {
            Proof.noteNodeKey(nodeKey)
        }
        progress.cancel()
        await arrive()
    }

    /// Everything this run knows about the database, and what the phone stored about it
    /// outside the node home.
    private func forget() {
        if let database {
            ReadState.forget(database: database)
        }
        ConnectedState.clear()
        database = nil
        setup = nil
        setupDevice = nil
        setupComplete = false
        nodeKey = ""
        role = ""
        chat = ChatState()
        boardGeneration += 1
        openBoardAgent = nil
        boardState = .unavailable
        conversations = [:]
        shown = [:]
        drafts = [:]
        photoDrafts = [:]
        sending = []
        sendErrors = [:]
        stranded = [:]
        files = FileIndex()
        syncRevision = 0
        fileFetches = [:]
        FileCache.removeAll()
        openAgent = nil
        conversationLoadRequestGenerations = [:]
        registrationError = ""
        helloPresent = false
        reloadOwed = false
        accessMissingSince = nil
        waitingForMac = false
        canConnectAgain = false
    }

    /// The button under a connecting error. A phone that has been connected opens its
    /// conversations. A phone that was scanned in this run and did not get through is
    /// discarded with its seed, and the welcome screen asks for a new code. Any other phone
    /// waits for access once more and keeps what it has.
    func tryAgain() async {
        guard !connecting else { return }
        connecting = true
        defer { connecting = false }
        if setup != nil {
            await runSetup()
            return
        }
        if let database {
            if ConnectedState.has(database) {
                await openChats()
                return
            }
            await enter()
            return
        }
        do {
            if try PhoneSeedStore().load() == nil,
               !FileManager.default.fileExists(atPath: try PhoneSession.devicesDirectory().path),
               !FileManager.default.fileExists(atPath: try PhoneSession.legacyHome().path) {
                showWelcome()
            } else {
                stage = .failed("Phone setup is incomplete and cannot resume without its original code. Its data has been kept. Connect again removes the retained phone data and requires a new code from your Mac.")
            }
        } catch {
            stage = .failed(error.localizedDescription)
        }
    }

    /// Remove this phone's identity and its conversations, then ask for a new code. The
    /// views call this only after the owner confirmed it.
    func connectAgain() async {
        guard !connecting else { return }
        connecting = true
        defer { connecting = false }
        // No new sync turn starts outside the chats; the running one ends first.
        stage = .starting
        while busy {
            await withCheckedContinuation { turnWaiters.append($0) }
        }
        await discard()
    }

    private func discard() async {
        do {
            try await setupDevice?.close()
            try await session.closeChecked()
            let directory = try PhoneSession.devicesDirectory()
            let legacy = try PhoneSession.legacyHome()
            let manager = FileManager.default
            if manager.fileExists(atPath: directory.path), manager.fileExists(atPath: legacy.path) {
                throw PhoneError("Both old and new phone data exist. Both and their key have been kept.")
            }
            try await session.closeAndDeleteHome()
            if manager.fileExists(atPath: directory.path) { try manager.removeItem(at: directory) }
            try PhoneSeedStore().delete()
            forget()
            firstConnect = false
            lastError = ""
            connectError = ""
            showWelcome()
        } catch {
            stage = .failed("Could not remove phone data: \(error.localizedDescription). The phone key was kept unless removal had already completed.")
        }
    }

    /// Show the conversations this phone holds, then sync. The Mac may be away: the chats
    /// say so, and what is written here waits on this phone until access is back.
    private func openChats() async {
        guard let database else {
            showWelcome()
            return
        }
        connectError = ""
        role = ((try? await session.role(database: database)) ?? nil) ?? ""
        await reload()
        stage = .ready
        await refresh(force: true)
    }

    /// What the role this phone holds now means for the screen.
    private func noteAccess() {
        guard let database else { return }
        if !role.isEmpty {
            ConnectedState.mark(database)
        }
        var waiting = false
        var offer = false
        if role == "write" {
            accessMissingSince = nil
        } else {
            let since = accessMissingSince ?? Date()
            accessMissingSince = since
            waiting = true
            offer = Date().timeIntervalSince(since) >= Self.accessWait
        }
        if waitingForMac != waiting { waitingForMac = waiting }
        if canConnectAgain != offer { canConnectAgain = offer }
    }

    /// Write the hello record when this phone may write and has not yet seen its own.
    private func ensureHello() async {
        guard let database, role == "write", !helloPresent else { return }
        if (try? await ChatStore.hello(session: session, database: database, phoneSide: side)) != nil {
            helloPresent = true
        }
    }

    /// Say once a second how much of the conversations is on this phone, and after a while why
    /// it may take longer. The caller cancels it when the step ends.
    private func noteProgress() -> Task<Void, Never> {
        let started = Date()
        return Task { [weak self] in
            while !Task.isCancelled {
                let bytes = await Task.detached { PhoneSession.storedBytes() }.value
                guard let self, !Task.isCancelled else { return }
                self.connectNote = Self.note(
                    bytes: bytes, seconds: Date().timeIntervalSince(started), error: self.lastError
                )
                try? await Task.sleep(nanoseconds: 1_000_000_000)
            }
        }
    }

    private static func note(bytes: Int64, seconds: TimeInterval, error: String) -> String {
        var lines: [String] = []
        // A new node with nothing downloaded holds less than this.
        if bytes > 100_000 {
            lines.append("\(ByteCountFormatter.string(fromByteCount: bytes, countStyle: .file)) on this phone")
        }
        if !error.isEmpty {
            lines.append("Trying again: \(error)")
        } else if seconds > 20 {
            lines.append(bytes > 100_000
                ? "This takes longer on a slow connection. Keep LastCorp open."
                : "Waiting for your Mac to give this phone access. Check that your Mac is awake and online.")
        }
        return lines.joined(separator: "\n")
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
        connectStep = .download
        connectError = ""
        let progress = noteProgress()
        defer { progress.cancel() }
        var held: String?
        var granted = false
        for _ in 1...Self.syncTurnsPerWait {
            await register()
            do {
                let trouble = try await session.syncTick(database: database).trouble
                lastError = trouble.isEmpty ? registrationError : trouble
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
            let advice = firstConnect
                ? "Your Mac did not give this phone access. On your Mac, choose Connect a phone again, then scan the new code."
                : "Your Mac did not give this phone access. Check that LastCorp is open on your Mac, then try again."
            stopConnecting(lastError.isEmpty ? advice : lastError)
            return
        }
        progress.cancel()
        await arrive()
    }

    /// This phone has access: say hello to the Mac, then open the conversations.
    private func arrive() async {
        guard let database else { return }
        ConnectedState.mark(database)
        connectNote = ""
        connectStep = .finish

        if role == "write" {
            do {
                _ = try await ChatStore.hello(session: session, database: database, phoneSide: side)
                helloPresent = true
            } catch {
                stopConnecting(error.localizedDescription)
                return
            }
        }
        if firstConnect {
            // The conversations came with the grant, so the chats open as soon as the roster
            // is here. The hello record uploads behind them.
            await reload()
            for _ in 0..<Self.downloadTurns where !chat.rosterFound {
                do {
                    let trouble = try await session.syncTick(database: database).trouble
                    lastError = trouble.isEmpty ? registrationError : trouble
                } catch {
                    lastError = error.localizedDescription
                }
                await reload()
                if chat.rosterFound { break }
                try? await Task.sleep(nanoseconds: 500_000_000)
            }
        } else {
            await reload()
        }
        stage = .ready
        let first = firstConnect
        firstConnect = false
        noteAccess()
        if first {
            Task { await self.refresh(force: true) }
        }
        await writeProofIfReady()
    }

    /// One sync turn, then read again when the turn reports a change, a read is owed or
    /// `force` is set. One turn runs at a time. A forced call waits for the running turn and
    /// then runs its own; any other call leaves while a turn runs.
    func refresh(force: Bool = false) async {
        while busy {
            guard force else { return }
            await withCheckedContinuation { turnWaiters.append($0) }
        }
        guard let database, stage == .ready else { return }
        busy = true
        defer {
            busy = false
            let waiters = turnWaiters
            turnWaiters = []
            for waiter in waiters {
                waiter.resume()
            }
        }
        await register()
        var changed = force || !chat.rosterFound || reloadOwed
        do {
            let turn = try await session.syncTick(database: database)
            changed = changed || turn.changed
            lastError = turn.trouble.isEmpty ? registrationError : turn.trouble
        } catch {
            lastError = error.localizedDescription
        }
        role = ((try? await session.role(database: database)) ?? nil) ?? ""
        noteAccess()
        await ensureHello()
        if changed {
            await reload()
            await writeProofIfReady()
        }
    }

    /// Read the roster and the thread records, then the open conversation. A read that
    /// fails is owed: the next sync turn reads again.
    private func reload() async {
        guard let database else { return }
        do {
            let read = try await ChatStore.load(session: session, database: database, phoneSide: side)
            guard self.database == database else { return }
            // Until every agent of the roster has arrived with its thread record once, what
            // is there is history and not news. After that a new agent starts with nothing shown.
            let baselineDone = ReadState.baselineDone(database: database)
            var counts: [String: Int] = [:]
            for thread in read.threads {
                if let seen = ReadState.shown(database: database, agentID: thread.id) {
                    counts[thread.id] = seen
                } else if baselineDone {
                    counts[thread.id] = 0
                } else {
                    if thread.sides[ChatKeys.agentSide] != nil {
                        ReadState.setShown(thread.agentCount, database: database, agentID: thread.id)
                    }
                    counts[thread.id] = thread.agentCount
                }
            }
            if !baselineDone, read.rosterFound,
               read.threads.allSatisfy({ $0.sides[ChatKeys.agentSide] != nil }) {
                ReadState.setBaselineDone(database: database)
            }
            // A stranded message that the read adopted was sent: its text leaves the composer.
            for (agentID, left) in stranded
            where (read.thread(agentID)?.sides[side]?.count ?? 0) >= left.n {
                stranded[agentID] = nil
                sendErrors[agentID] = nil
                if left.composer {
                    if drafts[agentID] == left.text {
                        drafts[agentID] = ""
                    }
                    if let photoID = left.photoID, photoDrafts[agentID]?.id == photoID {
                        photoDrafts[agentID] = nil
                    }
                }
            }
            if read != chat { chat = read }
            if counts != shown { shown = counts }
        } catch {
            guard self.database == database else { return }
            lastError = error.localizedDescription
            reloadOwed = true
            // Board snapshots can change even when the chat read fails.
            if let openBoardAgent { await loadBoard(openBoardAgent) }
            return
        }
        reloadOwed = false
        do {
            let index = try await FileStore.index(session: session, database: database)
            guard self.database == database else { return }
            if index != files { files = index }
        } catch {
            lastError = error.localizedDescription
            reloadOwed = true
        }
        if let openBoardAgent { await loadBoard(openBoardAgent) }
        if let openAgent, !(await loadConversation(openAgent)) {
            reloadOwed = true
        }
        guard self.database == database else { return }
        syncRevision += 1
    }

    /// Select a board and read it immediately. Sync turns refresh the selected board.
    func openBoard(_ agentID: String) async {
        boardGeneration += 1
        openBoardAgent = agentID
        boardState = .loading
        await loadBoard(agentID)
    }

    func closeBoard(_ agentID: String) {
        guard openBoardAgent == agentID else { return }
        boardGeneration += 1
        openBoardAgent = nil
        boardState = .unavailable
    }

    private func loadBoard(_ agentID: String) async {
        guard let database else { boardState = .unavailable; return }
        boardGeneration += 1
        let generation = boardGeneration
        do {
            let snapshot = try await BoardSnapshotStore.load(session: session, database: database, agentID: agentID)
            guard self.database == database, openBoardAgent == agentID, boardGeneration == generation else { return }
            boardState = snapshot.map(BoardSnapshotState.available) ?? .unavailable
        } catch {
            guard self.database == database, openBoardAgent == agentID, boardGeneration == generation else { return }
            boardState = .error(error.localizedDescription)
            reloadOwed = true
        }
    }

    /// The file on this phone: the cached copy, else fetched and checked first. One fetch
    /// runs per file; a second caller waits for the first.
    func fileURL(for entry: ChatFileEntry) async throws -> URL {
        if let cached = FileCache.cached(entry) { return cached }
        if let running = fileFetches[entry.id] {
            return try await running.value
        }
        guard let database else { throw FileError.notConnected }
        let session = session
        let fetch = Task { try await FileStore.fetch(session: session, database: database, entry: entry) }
        fileFetches[entry.id] = fetch
        defer { fileFetches[entry.id] = nil }
        return try await fetch.value
    }

    /// Returns false when the messages could not be read.
    @discardableResult
    private func loadConversation(_ agentID: String) async -> Bool {
        guard let database, let thread = chat.thread(agentID) else { return true }
        let openGeneration = openAgent == agentID ? conversationOpenGenerations[agentID] : nil
        nextConversationLoadRequestGeneration += 1
        let requestGeneration = nextConversationLoadRequestGeneration
        conversationLoadRequestGenerations[agentID] = requestGeneration
        do {
            let messages = try await ChatStore.conversation(session: session, database: database, thread: thread)
            guard self.database == database else { return true }
            // A newer request is already the required follow-up. Its completion, successful
            // or failed, owns both cache publication and retry accounting.
            guard conversationLoadRequestGenerations[agentID] == requestGeneration else { return true }
            guard chat.thread(agentID)?.sides == thread.sides else {
                reloadOwed = true
                return false
            }
            if let openGeneration {
                guard openAgent == agentID,
                      conversationOpenGenerations[agentID] == openGeneration else { return true }
            } else {
                guard openAgent != agentID else {
                    reloadOwed = true
                    return false
                }
            }
            if conversations[agentID] != messages {
                conversations[agentID] = messages
            }
            guard openGeneration != nil else { return true }
            nextConversationLoadGeneration += 1
            loadedAgentCounts[agentID] = thread.agentCount
            conversationLoadGenerations[agentID] = nextConversationLoadGeneration
            return true
        } catch {
            guard self.database == database else { return true }
            guard conversationLoadRequestGenerations[agentID] == requestGeneration else { return true }
            if let openGeneration {
                guard openAgent == agentID,
                      conversationOpenGenerations[agentID] == openGeneration else { return true }
            } else if openAgent == agentID {
                reloadOwed = true
                return false
            }
            lastError = error.localizedDescription
            reloadOwed = true
            return false
        }
    }

    /// Advance read state once the open conversation has confirmed that its latest edge is visible.
    func markConversationShown(
        _ agentID: String, loadGeneration: Int, displayedMessageIDs: [String]
    ) -> Bool {
        guard openAgent == agentID,
              conversationLoadGenerations[agentID] == loadGeneration,
              let thread = chat.thread(agentID),
              loadedAgentCounts[agentID] == thread.agentCount,
              thread.agentCount == 0 || displayedMessageIDs.contains(
                  ChatKeys.messageRange(side: ChatKeys.agentSide, n: thread.agentCount)
              ) else { return false }
        markShown(thread)
        return true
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
        message.side == side
            && (thread.delivered[side] ?? 0) >= message.n
            && !(thread.skipped[side]?.contains(message.n) ?? false)
    }

    /// True when the Mac passed over this phone's message because it was not valid mail.
    func skipped(_ message: ChatMessage, in thread: AgentThread) -> Bool {
        message.side == side
            && (thread.delivered[side] ?? 0) >= message.n
            && (thread.skipped[side]?.contains(message.n) ?? false)
    }

    func openConversation(_ agentID: String) async {
        nextConversationOpenGeneration += 1
        conversationOpenGenerations[agentID] = nextConversationOpenGeneration
        loadedAgentCounts[agentID] = nil
        conversationLoadGenerations[agentID] = nil
        openAgent = agentID
        await loadConversation(agentID)
    }

    func closeConversation(_ agentID: String) {
        if openAgent == agentID {
            openAgent = nil
            loadedAgentCounts[agentID] = nil
            conversationLoadGenerations[agentID] = nil
        }
    }

    enum MessageSendResult {
        case sent
        case failed(String)
        case uncertain(String)
    }

    func clearSendError(for agentID: String) {
        sendErrors[agentID] = nil
    }

    /// Send the composer through the same path used by report messages.
    func send(to agentID: String) async {
        let text = drafts[agentID] ?? ""
        let photo = photoDrafts[agentID]
        guard !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || photo != nil else { return }
        _ = await sendMessage(text, photo: photo, to: agentID, fromComposer: true)
    }

    func sendReportMessage(_ text: String) async -> MessageSendResult {
        let recipient = "ceo"
        guard chat.rosterFound, chat.thread(recipient) != nil else {
            return .failed("The CEO is not available in this company’s chat. Your report is still here.")
        }
        return await sendMessage(text, to: recipient, fromComposer: false)
    }

    private func sendMessage(
        _ text: String,
        photo: DraftPhoto? = nil,
        to agentID: String,
        fromComposer: Bool
    ) async -> MessageSendResult {
        guard let database else { return .failed("Chat is unavailable. Your report is still here.") }
        guard !sending.contains(agentID) else { return .failed("A message is already being sent to this conversation. Try again shortly.") }
        sending.insert(agentID)
        defer { sending.remove(agentID) }
        sendErrors[agentID] = nil
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        let messageBody: String
        let inlineFile: AttachedBytes?
        if let photo {
            _ = try? FileCache.write(photo.data, for: photo.entry)
            messageBody = trimmed.isEmpty ? photo.markdownLink : (trimmed + "\n\n" + photo.markdownLink)
            inlineFile = AttachedBytes(name: photo.name, mediaType: photo.mediaType, bytes: photo.data)
        } else {
            messageBody = text
            inlineFile = nil
        }
        let result: MessageSendResult
        do {
            let outcome = try await ChatStore.send(
                session: session,
                database: database,
                agentID: agentID,
                phoneSide: side,
                body: messageBody,
                inlineFile: inlineFile
            )
            guard self.database == database else {
                return .uncertain("The connection changed while sending. The message may still be delivered later, even if you discard the draft. Check chat before sending again.")
            }
            switch outcome {
            case .sent:
                stranded[agentID] = nil
                if fromComposer {
                    if drafts[agentID] == text {
                        drafts[agentID] = ""
                    }
                    if let photo, photoDrafts[agentID]?.id == photo.id {
                        photoDrafts[agentID] = nil
                    }
                }
                result = .sent
            case .stranded(let n, let problem):
                stranded[agentID] = (n, text, photo?.id, fromComposer)
                sendErrors[agentID] = problem
                result = .uncertain("The message may have been written, but sending did not finish: \(problem). It may still be delivered later, even if you discard the draft. Check chat before sending again.")
            }
        } catch {
            if self.database == database {
                sendErrors[agentID] = error.localizedDescription
            }
            return .uncertain("Sending could not be confirmed: \(error.localizedDescription). The message may still be delivered later, even if you discard the draft. Check chat before sending again.")
        }
        await reload()
        if openAgent != agentID {
            await loadConversation(agentID)
        }
        guard self.database == database else {
            return .uncertain("The connection changed while sending. The message may have been written to the previous company and may still be delivered later, even if you discard the draft. Check that company’s chat before sending again.")
        }
        Task { await self.refresh(force: true) }
        if case .uncertain = result, self.database == database, stranded[agentID] == nil { return .sent }
        return result
    }

    /// The report of an unattended run, written once, after the first read that found a roster.
    private func writeProofIfReady() async {
        guard Self.proofMode, !proofWritten, chat.rosterFound, let database else { return }
        proofWritten = true
        var messageWritten = false
        var messageNumber: Any = NSNull()
        if let agent = PhoneSession.environment("LASTCORP_PROOF_MESSAGE_AGENT") {
            do {
                let outcome = try await ChatStore.send(
                    session: session, database: database, agentID: agent, phoneSide: side, body: Self.proofMessage
                )
                if case .sent(let n) = outcome {
                    messageWritten = true
                    messageNumber = n
                }
                for _ in 0..<20 {
                    _ = try await session.syncTick(database: database)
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

/// What a proof run leaves behind: the node key when a node is open, the screen the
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

/// JSON values retain the publisher's board fields for the view without inventing defaults.
indirect enum BoardJSON: Decodable, Equatable {
    case object([String: BoardJSON]), array([BoardJSON]), string(String), number(Double), bool(Bool), null

    init(from decoder: Decoder) throws {
        let value = try decoder.singleValueContainer()
        if value.decodeNil() { self = .null }
        else if let v = try? value.decode(Bool.self) { self = .bool(v) }
        else if let v = try? value.decode(Double.self) { self = .number(v) }
        else if let v = try? value.decode(String.self) { self = .string(v) }
        else if let v = try? value.decode([BoardJSON].self) { self = .array(v) }
        else { self = .object(try value.decode([String: BoardJSON].self)) }
    }
}

/// One employee's board, put together from the same `Card` and `Project` records that the Mac
/// reads and writes. The phone keeps no copy of its own.
struct BoardSnapshot: Equatable {
    let board: [String: BoardJSON]
}

enum BoardSnapshotState: Equatable {
    case loading, unavailable
    case available(BoardSnapshot)
    case error(String)
}

enum BoardSnapshotStore {
    /// Finished cards and projects that a board shows, as on the Mac.
    private static let doneShown = 20
    private typealias Entry = [String: BoardJSON]

    static func load(session: PhoneSession, database: String, agentID: String) async throws -> BoardSnapshot? {
        do {
            return try await session.run { node in
                // The Mac writes this document after all cards and projects are here.
                guard try PhoneSession.fetch(
                    node, database: database, schema: "lastcorp/AgentDoc",
                    hash: "company", range: "boards-database"
                ) != nil else { return nil }
                let cards = try records(node, database: database, schema: "lastcorp/Card")
                let projects = try records(node, database: database, schema: "lastcorp/Project")
                return board(of: agentID, cards: cards, projects: projects)
            }
        } catch let error as PhoneError where error.message.hasSuffix(" is not declared in this database") {
            // The Mac runs a version from before the boards were shared.
            return nil
        }
    }

    /// Every record of a schema with a hash key, by its id. The library lists the keys and
    /// reads one record at a time; all of it is on this phone.
    private static func records(
        _ node: LastDB, database: String, schema: String
    ) throws -> [String: Entry] {
        var found: [String: Entry] = [:]
        for key in try node.listRecords(database: database, schema: schema) {
            guard let record = try PhoneSession.fetch(
                node, database: database, schema: schema, hash: key.hash, range: key.range
            ) else { continue }
            guard let data = record.json.data(using: .utf8) else {
                throw PhoneError("A board record is invalid.")
            }
            found[key.hash] = try JSONDecoder().decode(Entry.self, from: data)
        }
        return found
    }

    private static func text(_ entry: Entry, _ field: String) -> String {
        guard case .string(let value) = entry[field] else { return "" }
        return value
    }

    /// Newest move first. The times all have one fixed form, so their text sorts by time.
    private static func newest(_ entries: [Entry]) -> [Entry] {
        entries.sorted { text($0, "moved_at") > text($1, "moved_at") }
    }

    private static func board(
        of agentID: String, cards: [String: Entry], projects: [String: Entry]
    ) -> BoardSnapshot {
        let mine = newest(cards.values.filter { text($0, "board") == agentID })
        let open = mine.filter { text($0, "state") != "done" }
        let driven = newest(projects.values.filter { text($0, "driver") == agentID })
        let shownProjects = ["review", "active"].flatMap { state in
            driven.filter { text($0, "state") == state }
        } + ["complete", "dropped"].flatMap { state in
            driven.filter { text($0, "state") == state }.prefix(doneShown)
        }

        // The newest finished cards, and every finished card of an open project, also one that
        // stayed on the board of a driver who left.
        let openProjects = Set(driven.filter { ["review", "active"].contains(text($0, "state")) }
            .map { text($0, "project_id") })
        let recent = Set(mine.filter { text($0, "state") == "done" }.prefix(doneShown)
            .map { text($0, "card_id") })
        let done = newest(cards.values.filter { card in
            text(card, "state") == "done"
                && (recent.contains(text(card, "card_id")) || openProjects.contains(text(card, "project")))
        })

        // The cards and projects that a waiting card names by id. They may be on another board.
        let named = Set(open.flatMap { card in
            text(card, "waiting_on")
                .split { !($0.isASCII && ($0.isLetter || $0.isNumber || $0 == "-")) }
                .map(String.init)
        })
        func array(_ entries: [Entry]) -> BoardJSON { .array(entries.map { .object($0) }) }
        return BoardSnapshot(board: [
            "cards": array(open + done),
            "projects": array(shownProjects),
            "awaited": .object([
                "cards": array(newest(named.compactMap { cards[$0] })),
                "projects": array(newest(named.compactMap { projects[$0] })),
            ]),
        ])
    }
}
