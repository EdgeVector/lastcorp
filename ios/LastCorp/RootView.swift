import SwiftUI

struct RootView: View {
    @EnvironmentObject private var model: AppModel
    @Environment(\.scenePhase) private var scenePhase

    var body: some View {
        Group {
            switch model.stage {
            case .starting:
                ProgressView("Opening LastDB")
            case .welcome:
                WelcomeView()
            case .connecting:
                ConnectingView()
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
        // The chats have charcoal under the status bar and no navigation bar to color it, so
        // the window prefers dark there for light status bar text. ChatsView keeps its views light.
        .preferredColorScheme(model.stage == .ready ? .dark : .light)
        .task { await model.start() }
        .onChange(of: scenePhase) { _, phase in
            if phase == .active {
                Task { await model.refresh() }
            }
        }
    }
}
