import SwiftUI

struct RootView: View {
    @EnvironmentObject private var model: AppModel
    @Environment(\.scenePhase) private var scenePhase
    @State private var timing = ConnectTiming()
    @StateObject private var report = ReportDraft()

    var body: some View {
        Group {
            // Keep the presenting screen alive until the report is closed, including any
            // sheet that hosts it. Startup and connection can finish while someone writes.
            switch report.showingReport ? (report.stageAtOpen ?? model.stage) : model.stage {
            case .starting:
                OpeningView().reportEntry(screen: "Opening")
            case .welcome:
                WelcomeView()
            case .connecting:
                ConnectingView().reportEntry(screen: "Connecting")
            case .ready:
                ChatsView()
            case .failed(let message):
                FailedView(message: message).reportEntry(screen: "Startup failed")
            }
        }
        .environmentObject(report)
        .tint(Palette.ink)
        // Every screen has charcoal under the status bar, so the window prefers dark for light
        // status bar text. The light views set their own scheme.
        .preferredColorScheme(.dark)
        .task { await model.start() }
        .onChange(of: connectMoment) { _, moment in timing.note(moment) }
        // Keep downloads running only while a connection is actually in progress.
        .onChange(of: connectionIsRunning, initial: true) { _, running in
            UIApplication.shared.isIdleTimerDisabled = running
        }
        .onDisappear { UIApplication.shared.isIdleTimerDisabled = false }
        .onChange(of: scenePhase) { _, phase in
            if phase == .active {
                Task { await model.refresh() }
            }
        }
    }

    private var connectionIsRunning: Bool {
        model.stage == .connecting && model.connectError.isEmpty
    }

    private var connectMoment: ConnectTiming.Moment {
        ConnectTiming.Moment(stage: model.stage, step: model.connectStep, stopped: !model.connectError.isEmpty)
    }
}

/// The launch screen with a line under the logo. The logo has the size and the place it has on
/// the launch screen (`LastCorp-Info.plist`), so nothing jumps when this view takes over.
private struct OpeningView: View {
    var body: some View {
        ZStack {
            Palette.charcoal
            Image("Logo")
                .overlay(alignment: .top) {
                    VStack(spacing: 14) {
                        Text("Opening your company")
                            .font(.headline)
                            .foregroundStyle(Palette.paper)
                        ProgressView()
                            .tint(Palette.lime)
                    }
                    .frame(width: 280)
                    .offset(y: 132)
                }
        }
        .ignoresSafeArea()
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("Opening your company")
    }
}


/// A bounded, allowlisted snapshot captured synchronously when the report opens.
struct ReportSnapshot {
    let screen: String
    let status: String
}

/// Serialize only known context values; unknown future labels must not escape into an export.
private enum ReportExport {
    static let screens: Set<String> = [
        "Opening", "Connecting", "Startup failed", "Welcome", "Scan pairing code",
        "Paste pairing code", "Chats", "Choose an agent", "Select a conversation",
        "Conversation", "Conversation about", "Employee board: loading",
        "Employee board: unavailable", "Employee board: could not load", "Employee board",
        "Files", "File viewer"
    ]
    static let statuses: Set<String> = [
        "Starting", "Not connected", "Connecting", "Connection stopped", "Startup failed",
        "Connection needs renewal", "Waiting for Mac", "No connection warning"
    ]

    static func make(kind: String, snapshot: ReportSnapshot?) -> String? {
        guard ["Problem", "Feature idea"].contains(kind) else { return nil }
        var fields = ["format": "lastcorp-local-context-v1", "category": kind]
        if let snapshot {
            guard screens.contains(snapshot.screen), statuses.contains(snapshot.status) else { return nil }
            fields["screen"] = snapshot.screen
            fields["status"] = snapshot.status
        }
        guard let data = try? JSONSerialization.data(withJSONObject: fields, options: [.prettyPrinted, .sortedKeys]),
              data.count <= 1024, let text = String(data: data, encoding: .utf8) else { return nil }
        return text
    }
}

@MainActor
final class ReportDraft: ObservableObject {
    @Published var kind = "Problem"
    @Published var message = ""
    @Published var snapshot: ReportSnapshot?
    @Published var hasDraft = false
    @Published var showingReport = false
    @Published var presenterID: UUID?
    @Published var pendingSnapshot: ReportSnapshot?
    @Published var stageAtOpen: AppModel.Stage?
    @Published var sendingReport = false
    @Published var sendResult: AppModel.MessageSendResult?

    func send(_ body: String, using model: AppModel) async {
        guard !sendingReport, sendResult == nil else { return }
        sendingReport = true
        sendResult = await model.sendReportMessage(body)
        sendingReport = false
    }

    func open(screen: String, status: String, stage: AppModel.Stage, presenterID: UUID) {
        guard !showingReport else { return }
        let candidate = ReportSnapshot(screen: screen, status: status)
        self.presenterID = presenterID
        stageAtOpen = stage
        if hasDraft {
            pendingSnapshot = candidate
        } else {
            startNew(snapshot: candidate)
        }
        showingReport = true
    }

    func startNew(snapshot: ReportSnapshot) {
        kind = "Problem"
        message = ""
        self.snapshot = snapshot
        pendingSnapshot = nil
        hasDraft = true
    }

    func close() {
        showingReport = false
        presenterID = nil
        pendingSnapshot = nil
        stageAtOpen = nil
    }

    func discard() {
        close()
        kind = "Problem"
        message = ""
        snapshot = nil
        hasDraft = false
    }
}

private struct ReportEntry: ViewModifier {
    @EnvironmentObject private var model: AppModel
    @EnvironmentObject private var report: ReportDraft
    let screen: String
    let hostID: UUID?
    @State private var entryID = UUID()

    private var status: String {
        switch model.stage {
        case .starting: return "Starting"
        case .welcome: return "Not connected"
        case .connecting: return model.connectError.isEmpty ? "Connecting" : "Connection stopped"
        case .failed: return "Startup failed"
        case .ready:
            if model.requiresReconnect { return "Connection needs renewal" }
            if model.waitingForMac { return "Waiting for Mac" }
            return "No connection warning"
        }
    }

    func body(content: Content) -> some View {
        content
            .safeAreaInset(edge: .bottom, spacing: 0) {
                HStack {
                    Spacer()
                    Button {
                        report.open(screen: screen, status: status, stage: model.stage, presenterID: hostID ?? entryID)
                    } label: {
                        Label("Report or suggest", systemImage: "exclamationmark.bubble")
                            .font(.footnote.weight(.semibold))
                            .padding(.horizontal, 14)
                            .frame(minHeight: 44)
                            .foregroundStyle(Palette.paper)
                            .background(Palette.charcoal2, in: Capsule())
                    }
                    .buttonStyle(.plain)
                    .accessibilityHint("Start a report or resume your draft. A new report captures limited app state.")
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 4)
            }
            .modifier(ReportHost(id: entryID, enabled: hostID == nil))
    }
}

private struct ReportHost: ViewModifier {
    @EnvironmentObject private var report: ReportDraft
    let id: UUID
    var enabled = true

    private var presenting: Bool { enabled && report.showingReport && report.presenterID == id }

    func body(content: Content) -> some View {
        content
            .disabled(presenting)
            .accessibilityHidden(presenting)
            .overlay {
                if presenting {
                    ReportView()
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                        .background(Palette.charcoal.ignoresSafeArea())
                        .accessibilityAddTraits(.isModal)
                }
            }
            .interactiveDismissDisabled(presenting)
            .onDisappear {
                if presenting { report.close() }
            }
    }
}

extension View {
    func reportEntry(screen: String, fromModal: Bool = false, hostID: UUID? = nil) -> some View {
        modifier(ReportEntry(screen: screen, hostID: hostID))
    }

    func reportHost(id: UUID) -> some View {
        modifier(ReportHost(id: id))
    }
}

private struct ReportReview: Identifiable {
    let id = UUID()
    let kind: String
    let message: String
    let snapshot: ReportSnapshot?

    var body: String {
        var parts = ["Report type: \(kind)", "Description:\n\(message.trimmingCharacters(in: .whitespacesAndNewlines))"]
        if let snapshot {
            parts.append("App state:\nScreen: \(snapshot.screen)\nStatus: \(snapshot.status)")
        }
        return parts.joined(separator: "\n\n").trimmingCharacters(in: .whitespacesAndNewlines)
    }
}

private struct ReportView: View {
    @EnvironmentObject private var model: AppModel
    @EnvironmentObject private var report: ReportDraft
    @State private var confirmingDiscard = false
    @State private var confirmingStartNew = false
    @State private var confirmingReplaceSnapshot = false
    @State private var exportPreview: String?
    @State private var showingExport = false
    @State private var exportUnavailable = false
    @State private var review: ReportReview?
    var body: some View {
        NavigationStack {
            Form {
                if report.sendingReport || report.sendResult != nil {
                    Section("Message delivery") {
                        if report.sendingReport {
                            Text("Sending your message. Please wait for the result.")
                        } else if let result = report.sendResult {
                            switch result {
                            case .sent:
                                Text("The message was written to the phone conversation. Delivery to the agent is shown in chat.")
                                Button("OK") { report.sendResult = nil; report.discard() }
                            case .failed(let message), .uncertain(let message):
                                Text(message)
                                Button("OK") { report.sendResult = nil }
                            }
                        }
                    }
                } else if let candidate = report.pendingSnapshot {
                    Section("You have a draft") {
                        Text("Choose which app state to attach when you resume. Your draft text and report type will stay the same.")
                        if let snapshot = report.snapshot {
                            LabeledContent("Currently attached screen", value: snapshot.screen)
                            LabeledContent("Currently attached status", value: snapshot.status)
                        } else {
                            Text("No app state is currently attached.")
                        }
                        LabeledContent("Screen captured just now", value: candidate.screen)
                        LabeledContent("Status captured just now", value: candidate.status)
                        Button("Resume with current attachment") { report.pendingSnapshot = nil }
                        Button("Resume with state captured just now") {
                            confirmingReplaceSnapshot = true
                        }
                        Text("Or discard the entire draft and start a new report with the state captured just now.")
                        Button("Discard draft and start new", role: .destructive) {
                            confirmingStartNew = true
                        }
                    }
                } else {
                    Section("Report") {
                        Picker("Type", selection: $report.kind) {
                            Text("Problem").tag("Problem")
                            Text("Feature idea").tag("Feature idea")
                        }
                        TextField("Describe the problem or idea", text: $report.message, axis: .vertical)
                            .lineLimit(4...10)
                        Text("Do not include passwords, tokens, API keys, recovery or pairing codes, home paths, email addresses, private messages, or file contents.")
                            .font(.footnote)
                    }
                    Section("Optional app state") {
                        if let snapshot = report.snapshot {
                            Label("Attached", systemImage: "checkmark.circle.fill")
                                .foregroundStyle(.green)
                            LabeledContent("Screen", value: snapshot.screen)
                            LabeledContent("Status", value: snapshot.status)
                            Button("Remove app state", role: .destructive) { report.snapshot = nil }
                        } else {
                            Label("Not attached", systemImage: "circle")
                        }
                        Text("This optional context contains only the screen and connection status shown above. No screenshot, conversation, or file contents are captured. Your description is separate and is not automatically sanitized.")
                            .font(.footnote)
                    }
                    Section("Local context export") {
                        Text("This exports the selected category and any attached app state as context. Your description is not included. Nothing has been sent.")
                        Button("Preview export") {
                            exportPreview = ReportExport.make(kind: report.kind, snapshot: report.snapshot)
                            if exportPreview == nil { exportUnavailable = true }
                            else { showingExport = true }
                        }
                    }
                    Section("Delivery") {
                        Text("Review the message before sending it to the CEO in ordinary chat. Close keeps your draft while the app remains in memory; it is lost if the app closes or the system removes it from memory.")
                        Button("Discard draft", role: .destructive) { confirmingDiscard = true }
                        Button {
                            review = ReportReview(kind: report.kind, message: report.message, snapshot: report.snapshot)
                        } label: {
                            Label("Review report", systemImage: "doc.text.magnifyingglass")
                                .frame(maxWidth: .infinity)
                        }
                        .buttonStyle(.borderedProminent)
                        .accessibilityHint("Review the message before sending. This does not send it.")
                    }
                }
            }
            .sheet(item: $review) { captured in
                NavigationStack {
                    Form {
                        Section("Message to CEO") {
                            Text(captured.body).textSelection(.enabled)
                        }
                        Section {
                            Text("This is an ordinary chat message with the same readers and delivery behavior as other phone messages. Check the message for private information before sending. If sending is interrupted, the message may be delivered later even if you discard the draft.")
                                .font(.footnote)
                            if captured.body.utf8.count > 60_000 {
                                Text("This message exceeds the chat limit of 60,000 UTF-8 bytes. Close this preview and shorten the description.")
                                    .foregroundStyle(.red)
                            }
                            if report.sendingReport {
                                Text("Sending your message. Please wait for the result.")
                            } else if let result = report.sendResult {
                                switch result {
                                case .sent:
                                    Text("The message was written to the phone conversation. Delivery to the agent is shown in chat.")
                                    Button("OK") { report.sendResult = nil; review = nil; report.discard() }
                                case .failed(let message), .uncertain(let message):
                                    Text(message)
                                    Button("OK") { report.sendResult = nil; review = nil }
                                }
                            } else {
                                Button {
                                    Task { await report.send(captured.body, using: model) }
                                } label: {
                                    Label("Send report to CEO", systemImage: "paperplane.fill")
                                        .frame(maxWidth: .infinity)
                                }
                                .buttonStyle(.borderedProminent)
                                .disabled(captured.body.utf8.count > 60_000)
                            }
                        }
                    }
                    .navigationTitle("Review report")
                    .navigationBarTitleDisplayMode(.inline)
                    .toolbar {
                        ToolbarItem(placement: .cancellationAction) {
                            Button("Close") { review = nil }.disabled(report.sendingReport || report.sendResult != nil)
                        }
                    }
                }
                .interactiveDismissDisabled(report.sendingReport || report.sendResult != nil)
                .tint(Palette.ink)
                .preferredColorScheme(.light)
            }
            .sheet(isPresented: $showingExport, onDismiss: { exportPreview = nil }) {
                NavigationStack {
                    Form {
                        Section("Exact contents to copy") {
                            if let exportPreview {
                                Text(exportPreview)
                                    .font(.system(.body, design: .monospaced))
                            }
                        }
                        Section {
                            Text("Nothing has been sent. Your description is not included. Clipboard contents, another app, a saved file, cloud sync or backups may retain or expose this context. You control and must delete copies at their destinations.")
                            Text("The clipboard item is not shared to other devices through Handoff. The system is asked to remove it after 5 minutes. Other apps or copies you make may retain it.")
                                .font(.footnote)
                            Button("Copy context") {
                                if let exportPreview {
                                    UIPasteboard.general.setItems(
                                        [["public.utf8-plain-text": exportPreview]],
                                        options: [.localOnly: true, .expirationDate: Date().addingTimeInterval(5 * 60)]
                                    )
                                    showingExport = false
                                }
                            }
                        }
                    }
                    .navigationTitle("Preview export")
                    .navigationBarTitleDisplayMode(.inline)
                    .toolbar {
                        ToolbarItem(placement: .cancellationAction) {
                            Button("Cancel") { showingExport = false }
                        }
                    }
                }
                .tint(Palette.ink)
                .preferredColorScheme(.light)
            }
            .alert("Export unavailable", isPresented: $exportUnavailable) {
                Button("OK", role: .cancel) {}
            } message: {
                Text("This app state cannot be exported. Remove the app state to export the category alone.")
            }
            .confirmationDialog("Discard this draft?", isPresented: $confirmingDiscard, titleVisibility: .visible) {
                Button("Discard draft", role: .destructive) { report.discard() }
                Button("Cancel", role: .cancel) {}
            } message: {
                Text("Your draft and its captured app state will be cleared from the app.")
            }
            .confirmationDialog("Replace the attached app state?", isPresented: $confirmingReplaceSnapshot, titleVisibility: .visible) {
                Button("Replace app state and resume", role: .destructive) {
                    if let candidate = report.pendingSnapshot {
                        report.snapshot = candidate
                        report.pendingSnapshot = nil
                    }
                }
                Button("Cancel", role: .cancel) {}
            } message: {
                Text("The previously attached app state will be replaced. Your draft text and report type will stay the same.")
            }
            .confirmationDialog("Discard this draft and start a new report?", isPresented: $confirmingStartNew, titleVisibility: .visible) {
                Button("Discard draft and start new", role: .destructive) {
                    if let candidate = report.pendingSnapshot {
                        report.startNew(snapshot: candidate)
                    }
                }
                Button("Cancel", role: .cancel) {}
            } message: {
                Text("Your draft text and its captured app state will be cleared.")
            }
            .interactiveDismissDisabled()
            .navigationTitle("Report or suggest")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Close") { report.close() }
                        .keyboardShortcut(.cancelAction)
                }
            }
        }
        // The report can overlay dark startup screens as well as light content screens.
        .environment(\.colorScheme, .light)
        .tint(Palette.ink)
    }
}
