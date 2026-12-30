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

private struct ReportView: View {
    @EnvironmentObject private var report: ReportDraft
    @State private var confirmingDiscard = false
    @State private var confirmingStartNew = false
    @State private var confirmingReplaceSnapshot = false

    var body: some View {
        NavigationStack {
            Form {
                if let candidate = report.pendingSnapshot {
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
                    Section("Captured app state") {
                        if let snapshot = report.snapshot {
                            LabeledContent("Screen", value: snapshot.screen)
                            LabeledContent("Status", value: snapshot.status)
                            Button("Remove app state", role: .destructive) { report.snapshot = nil }
                        } else {
                            Text("App state removed")
                        }
                        Text("The captured app state contains no conversation or file contents. Anything you type in the report is separate.")
                            .font(.footnote)
                    }
                    Section {
                        Button("Discard draft", role: .destructive) { confirmingDiscard = true }
                    }
                    Section("Delivery unavailable") {
                        Text("Sending is unavailable until a private delivery path is ready. Your draft is kept only in memory. It is lost if the app closes or the system removes it from memory, including while it is in the background.")
                        Button("Send report") {}
                            .disabled(true)
                            .accessibilityHint("Sending is not available yet.")
                    }
                }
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
    }
}
