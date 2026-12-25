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
                ChatsView()
            case .failed(let message):
                VStack(spacing: 12) {
                    Text("LastCorp could not start").font(.headline)
                    Text(message).font(.footnote).foregroundStyle(.secondary)
                }
                .padding()
            }
        }
        .tint(Palette.ink)
        .preferredColorScheme(.light)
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
            Text("The Mac that runs LastCorp must grant this key access to the chat database.")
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
                Section("Waiting for access") {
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
                            Task { await model.waitForChat() }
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
