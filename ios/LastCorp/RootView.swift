import SwiftUI

struct RootView: View {
    @EnvironmentObject private var model: AppModel
    @Environment(\.scenePhase) private var scenePhase

    var body: some View {
        Group {
            switch model.stage {
            case .starting:
                ZStack {
                    Palette.charcoal.ignoresSafeArea()
                    VStack(spacing: 12) {
                        ProgressView()
                            .tint(Palette.lime)
                            .accessibilityHidden(true)
                        Text("Opening LastDB")
                            .font(.headline)
                            .foregroundStyle(Palette.paper)
                        Text("Getting your company ready")
                            .font(.callout)
                            .foregroundStyle(Palette.dim)
                    }
                    .accessibilityElement(children: .combine)
                    .accessibilityLabel("Opening LastDB. Getting your company ready.")
                }
            case .welcome:
                WelcomeView()
            case .connecting:
                ConnectingView()
            case .ready:
                ChatsView()
            case .failed(let message):
                FailedView(message: message)
            }
        }
        .tint(Palette.ink)
        // The opening screen and chats have charcoal under the status bar and no navigation bar
        // to color it, so the window prefers dark there for light status bar text.
        .preferredColorScheme(
            model.stage == .starting || model.stage == .ready ? .dark : .light
        )
        .task { await model.start() }
        .onChange(of: scenePhase) { _, phase in
            if phase == .active {
                Task { await model.refresh() }
            }
        }
    }
}
