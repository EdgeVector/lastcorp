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
        .preferredColorScheme(.light)
        .task { await model.start() }
        .onChange(of: scenePhase) { _, phase in
            if phase == .active {
                Task { await model.refresh() }
            }
        }
    }
}
