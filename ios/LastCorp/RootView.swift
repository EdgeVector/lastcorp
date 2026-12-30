import SwiftUI

struct RootView: View {
    @EnvironmentObject private var model: AppModel
    @Environment(\.scenePhase) private var scenePhase
    @State private var timing = ConnectTiming()
    @StateObject private var report = ReportDraft()

    var body: some View {
        Group {
            switch model.stage {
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
        .sheet(isPresented: Binding(
            get: { report.showingReport && report.presenterID == nil },
            set: { report.showingReport = $0 }
        )) {
            ReportView().environmentObject(report)
        }
        .tint(Palette.ink)
        // Every screen has charcoal under the status bar, so the window prefers dark for light
        // status bar text. The light views set their own scheme.
        .preferredColorScheme(.dark)
        .task { await model.start() }
        .onChange(of: connectMoment) { _, moment in timing.note(moment) }
        .onChange(of: scenePhase) { _, phase in
            if phase == .active {
                Task { await model.refresh() }
            }
        }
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
private struct ReportSnapshot {
    let screen: String
    let status: String
}

@MainActor
private final class ReportDraft: ObservableObject {
    @Published var kind = "Problem"
    @Published var message = ""
    @Published var snapshot: ReportSnapshot?
    @Published var hasDraft = false
    @Published var showingReport = false
    @Published var presenterID: UUID?

    func startNew(screen: String, status: String, presenterID: UUID?) {
        kind = "Problem"
        message = ""
        snapshot = ReportSnapshot(screen: screen, status: status)
        hasDraft = true
        self.presenterID = presenterID
        showingReport = true
    }

    func discard() {
        showingReport = false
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
    let fromModal: Bool
    @State private var choosingDraft = false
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
                        if report.hasDraft {
                            choosingDraft = true
                        } else {
                            report.startNew(screen: screen, status: status, presenterID: fromModal ? entryID : nil)
                        }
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
            .confirmationDialog("You have a draft", isPresented: $choosingDraft, titleVisibility: .visible) {
                Button("Resume draft") {
                    report.presenterID = fromModal ? entryID : nil
                    report.showingReport = true
                }
                Button("Discard draft and start new", role: .destructive) {
                    report.startNew(screen: screen, status: status, presenterID: fromModal ? entryID : nil)
                }
                Button("Cancel", role: .cancel) {}
            } message: {
                Text("Resume your draft or discard it and capture the current screen for a new report.")
            }
            .sheet(isPresented: Binding(
                get: { fromModal && report.showingReport && report.presenterID == entryID },
                set: { if fromModal && report.presenterID == entryID { report.showingReport = $0 } }
            )) {
                ReportView()
            }
    }
}

extension View {
    func reportEntry(screen: String, fromModal: Bool = false) -> some View {
        modifier(ReportEntry(screen: screen, fromModal: fromModal))
    }
}

private struct ReportView: View {
    @Environment(\.dismiss) private var dismiss
    @EnvironmentObject private var report: ReportDraft
    @State private var confirmingDiscard = false

    var body: some View {
        NavigationStack {
            Form {
                Section("Report") {
                    Picker("Type", selection: $report.kind) {
                        Text("Problem").tag("Problem")
                        Text("Feature idea").tag("Feature idea")
                    }
                    TextField("Describe the problem or idea", text: $report.message, axis: .vertical)
                        .lineLimit(4...10)
                    Text("Do not include passwords, recovery or pairing codes, email addresses, private messages, or file contents.")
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
                    Text("Captured when this draft was started. No conversation or file contents are included.")
                        .font(.footnote)
                }
                Section {
                    Button("Discard draft", role: .destructive) { confirmingDiscard = true }
                }
                Section("Delivery unavailable") {
                    Text("Sending is unavailable until a private delivery path is ready. Closing keeps your draft in memory while the app is open so you can resume it. It is lost when the app closes.")
                    Button("Send report") {}
                        .disabled(true)
                        .accessibilityHint("Sending is not available yet.")
                }
            }
            .confirmationDialog("Discard this draft?", isPresented: $confirmingDiscard, titleVisibility: .visible) {
                Button("Discard draft", role: .destructive) { report.discard() }
                Button("Cancel", role: .cancel) {}
            } message: {
                Text("Your text and captured app state will be removed from memory.")
            }
            .navigationTitle("Report or suggest")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Close") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
            }
        }
    }
}
