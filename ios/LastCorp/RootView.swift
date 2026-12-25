import CoreImage
import CoreImage.CIFilterBuiltins
import SwiftUI
import UIKit

struct RootView: View {
    @EnvironmentObject private var model: AppModel
    @Environment(\.scenePhase) private var scenePhase

    var body: some View {
        Group {
            switch model.stage {
            case .starting:
                ProgressView("Opening LastDB")
            case .phrase(let words):
                PhraseView(words: words)
            case .join:
                JoinView()
            case .syncing:
                SyncingView()
            case .ready:
                CompanyView()
            case .failed(let message):
                VStack(spacing: 12) {
                    Text("LastCorp could not start").font(.headline)
                    Text(message).font(.footnote).foregroundStyle(.secondary)
                }
                .padding()
            }
        }
        .task { await model.start() }
        .onChange(of: scenePhase) { _, phase in
            if phase == .active {
                Task { await model.refresh() }
            }
        }
    }
}

private struct PhraseView: View {
    @EnvironmentObject private var model: AppModel
    let words: String

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                Text("Recovery phrase").font(.title2.bold())
                Text("This phone has its own LastDB identity. These 24 words restore it. Write them down and keep them private. They are shown once.")
                    .font(.callout)
                Text(words)
                    .font(.system(.body, design: .monospaced))
                    .padding()
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(Color(.secondarySystemBackground))
                    .clipShape(RoundedRectangle(cornerRadius: 8))
                    .privacySensitive()
                Button("I wrote it down") {
                    Task { await model.confirmPhrase() }
                }
                .buttonStyle(.borderedProminent)
            }
            .padding()
        }
    }
}

private struct NodeKeyCard: View {
    let key: String

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("This phone's key").font(.headline)
            Text("The Mac that runs LastCorp must grant this key access to the company's database.")
                .font(.footnote)
                .foregroundStyle(.secondary)
            if let image = QRCode.image(for: key) {
                Image(uiImage: image)
                    .interpolation(.none)
                    .resizable()
                    .scaledToFit()
                    .frame(maxWidth: 220)
                    .frame(maxWidth: .infinity)
                    .accessibilityLabel("This phone's key as a QR code")
            }
            Text(key)
                .font(.system(.footnote, design: .monospaced))
                .textSelection(.enabled)
            Button("Copy key") {
                UIPasteboard.general.string = key
            }
            .buttonStyle(.bordered)
        }
    }
}

private struct JoinView: View {
    @EnvironmentObject private var model: AppModel

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    NodeKeyCard(key: model.nodeKey)
                }
                Section("Share link") {
                    TextField("lastdb-read-v2.…", text: $model.link, axis: .vertical)
                        .font(.system(.footnote, design: .monospaced))
                        .lineLimit(3...6)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                    Button(model.busy ? "Joining" : "Join the company") {
                        Task { await model.join() }
                    }
                    .disabled(model.busy || model.link.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
                if !model.lastError.isEmpty {
                    Section("Last error") {
                        Text(model.lastError).font(.footnote).foregroundStyle(.red)
                    }
                }
            }
            .navigationTitle("LastCorp")
        }
    }
}

private struct SyncingView: View {
    @EnvironmentObject private var model: AppModel

    var body: some View {
        NavigationStack {
            Form {
                Section("Fetching the company") {
                    HStack {
                        ProgressView()
                        Text(model.progress.isEmpty ? "Starting" : model.progress).font(.footnote)
                    }
                    if !model.role.isEmpty {
                        LabeledContent("Access", value: model.role)
                    }
                }
                if !model.lastError.isEmpty {
                    Section("Last error") {
                        Text(model.lastError).font(.footnote).foregroundStyle(.red)
                    }
                    Section {
                        Button("Try again") {
                            Task { await model.waitForCompany() }
                        }
                    }
                }
                Section {
                    NodeKeyCard(key: model.nodeKey)
                }
            }
            .navigationTitle("LastCorp")
        }
    }
}

private struct CompanyView: View {
    @EnvironmentObject private var model: AppModel

    var body: some View {
        TabView {
            DigestTab()
                .tabItem { Label("Digest", systemImage: "newspaper") }
            AgentsTab()
                .tabItem { Label("Agents", systemImage: "person.3") }
            WorkTab()
                .tabItem { Label("Work", systemImage: "checklist") }
        }
        .task {
            // Sync while the company is on screen.
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: 15_000_000_000)
                await model.refresh()
            }
        }
    }
}

private struct StatusFooter: View {
    @EnvironmentObject private var model: AppModel

    var body: some View {
        Section {
            LabeledContent("Access", value: model.role.isEmpty ? "none" : model.role)
            if !model.lastError.isEmpty {
                Text(model.lastError).font(.footnote).foregroundStyle(.red)
            }
        }
    }
}

private struct DigestTab: View {
    @EnvironmentObject private var model: AppModel

    var body: some View {
        NavigationStack {
            List {
                if let digest = model.company.digest {
                    Section(digest.date.isEmpty ? "Latest digest" : digest.date) {
                        if !digest.headline.isEmpty {
                            Text(digest.headline).font(.headline)
                        }
                        if !digest.health.isEmpty {
                            LabeledContent("Health", value: digest.health)
                        }
                        if !digest.compiledAt.isEmpty {
                            LabeledContent("Compiled", value: digest.compiledAt)
                        }
                    }
                    if !digest.body.isEmpty {
                        Section("Briefing") {
                            Text(digest.body).font(.callout).textSelection(.enabled)
                        }
                    }
                    if !digest.waiting.isEmpty, digest.waiting != "[]" {
                        Section("Waiting on you") {
                            Text(digest.waiting).font(.footnote).textSelection(.enabled)
                        }
                    }
                    if digest.headline.isEmpty, digest.body.isEmpty {
                        Section("Record") {
                            Text(digest.raw).font(.system(.footnote, design: .monospaced))
                        }
                    }
                } else {
                    Section {
                        Text(model.company.digestError.isEmpty ? "No digest yet." : model.company.digestError)
                            .foregroundStyle(.secondary)
                    }
                }
                if !model.company.charter.isEmpty {
                    Section("Charter") {
                        Text(model.company.charter).font(.callout).textSelection(.enabled)
                    }
                }
                StatusFooter()
            }
            .navigationTitle("Digest")
            .refreshable { await model.refresh() }
        }
    }
}

private struct AgentsTab: View {
    @EnvironmentObject private var model: AppModel

    var body: some View {
        NavigationStack {
            List {
                if !model.company.agentsError.isEmpty {
                    Section("Could not list the agents") {
                        Text(model.company.agentsError).font(.footnote).foregroundStyle(.red)
                    }
                }
                Section {
                    ForEach(model.company.agents) { agent in
                        NavigationLink(value: agent) {
                            VStack(alignment: .leading, spacing: 2) {
                                HStack {
                                    Text(agent.name).font(.headline)
                                    Spacer()
                                    Text(agent.state).font(.caption).foregroundStyle(.secondary)
                                }
                                if !agent.summary.isEmpty {
                                    Text(agent.summary).font(.footnote).foregroundStyle(.secondary).lineLimit(2)
                                }
                            }
                        }
                    }
                }
                StatusFooter()
            }
            .navigationTitle("Agents")
            .navigationDestination(for: Agent.self) { agent in
                AgentDetail(agent: agent)
            }
            .refreshable { await model.refresh() }
        }
    }
}

private struct AgentDetail: View {
    @EnvironmentObject private var model: AppModel
    let agent: Agent
    @State private var draft = ""
    @State private var sending = false

    var body: some View {
        Form {
            Section {
                LabeledContent("State", value: agent.state.isEmpty ? "unknown" : agent.state)
                if !agent.parent.isEmpty {
                    LabeledContent("Started by", value: agent.parent)
                }
                if !agent.turns.isEmpty {
                    LabeledContent("Turns", value: agent.turns)
                }
                if !agent.updatedAt.isEmpty {
                    LabeledContent("Updated", value: agent.updatedAt)
                }
            }
            if !agent.summary.isEmpty {
                Section("Now") { Text(agent.summary).font(.callout) }
            }
            if !agent.lastError.isEmpty {
                Section("Last error") { Text(agent.lastError).font(.footnote).foregroundStyle(.red) }
            }
            if !agent.result.isEmpty {
                Section("Result") { Text(agent.result).font(.callout) }
            }
            Section("Write to \(agent.name)") {
                TextField("Message", text: $draft, axis: .vertical)
                    .lineLimit(3...8)
                Button(sending ? "Sending" : "Send") {
                    let text = draft
                    sending = true
                    Task {
                        if await model.send(to: agent.id, body: text) {
                            draft = ""
                        }
                        sending = false
                    }
                }
                .disabled(sending || draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                if !model.sentNote.isEmpty {
                    Text(model.sentNote).font(.footnote).foregroundStyle(.secondary)
                }
            }
            if !agent.instructions.isEmpty {
                Section("Responsibilities") { Text(agent.instructions).font(.footnote) }
            }
            Section("Record") {
                Text(agent.raw).font(.system(.caption, design: .monospaced)).textSelection(.enabled)
            }
        }
        .navigationTitle(agent.name)
        .navigationBarTitleDisplayMode(.inline)
    }
}

private struct WorkTab: View {
    @EnvironmentObject private var model: AppModel

    var body: some View {
        NavigationStack {
            List {
                if !model.company.workError.isEmpty {
                    Section("Could not list the work") {
                        Text(model.company.workError).font(.footnote).foregroundStyle(.red)
                    }
                }
                Section {
                    ForEach(model.company.work) { item in
                        NavigationLink(value: item) {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(item.title).font(.subheadline).lineLimit(2)
                                HStack {
                                    Text(item.status)
                                    if !item.owner.isEmpty { Text(item.owner) }
                                    Spacer()
                                    Text(String(item.when.prefix(10)))
                                }
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            }
                        }
                    }
                }
                StatusFooter()
            }
            .navigationTitle("Work")
            .navigationDestination(for: WorkEntry.self) { item in
                Form {
                    Section {
                        LabeledContent("Status", value: item.status)
                        if !item.owner.isEmpty { LabeledContent("Owner", value: item.owner) }
                        if !item.domain.isEmpty { LabeledContent("Domain", value: item.domain) }
                        if !item.when.isEmpty { LabeledContent("Updated", value: item.when) }
                    }
                    if !item.summary.isEmpty {
                        Section("Summary") { Text(item.summary).font(.callout) }
                    }
                    Section("Record") {
                        Text(item.raw).font(.system(.caption, design: .monospaced)).textSelection(.enabled)
                    }
                }
                .navigationTitle(item.title)
                .navigationBarTitleDisplayMode(.inline)
            }
            .refreshable { await model.refresh() }
        }
    }
}

enum QRCode {
    static func image(for text: String) -> UIImage? {
        guard !text.isEmpty else { return nil }
        let filter = CIFilter.qrCodeGenerator()
        filter.message = Data(text.utf8)
        filter.correctionLevel = "M"
        guard let output = filter.outputImage?.transformed(by: CGAffineTransform(scaleX: 8, y: 8)),
              let rendered = CIContext().createCGImage(output, from: output.extent)
        else { return nil }
        return UIImage(cgImage: rendered)
    }
}
