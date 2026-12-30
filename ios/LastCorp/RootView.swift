import SwiftUI

struct RootView: View {
    @EnvironmentObject private var model: AppModel
    @Environment(\.scenePhase) private var scenePhase
    @State private var timing = ConnectTiming()

    var body: some View {
        Group {
            switch model.stage {
            case .starting:
                OpeningView()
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
