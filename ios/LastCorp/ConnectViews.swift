import AVFoundation
import SwiftUI
import UIKit

/// The charcoal screens of the first run. The navigation bar is empty and charcoal, which
/// also gives the status bar light text.
private struct InkScreen<Content: View>: View {
    @ViewBuilder var content: Content

    var body: some View {
        NavigationStack {
            content
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .background(Palette.charcoal.ignoresSafeArea())
                .navigationBarTitleDisplayMode(.inline)
                .toolbarBackground(Palette.charcoal, for: .navigationBar)
                .toolbarBackground(.visible, for: .navigationBar)
                .toolbarColorScheme(.dark, for: .navigationBar)
        }
    }
}

private struct LimeButtonStyle: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.headline)
            .foregroundStyle(Palette.ink)
            .frame(maxWidth: .infinity, minHeight: 52)
            .background(Palette.lime, in: RoundedRectangle(cornerRadius: 14, style: .continuous))
            .opacity(configuration.isPressed ? 0.8 : 1)
    }
}

private struct PlainInkButtonStyle: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.body.weight(.medium))
            .foregroundStyle(Palette.paper)
            .frame(maxWidth: .infinity, minHeight: 44)
            .opacity(configuration.isPressed ? 0.6 : 1)
    }
}

extension View {
    /// The question before this phone's identity and conversations are removed.
    func connectAgainQuestion(isPresented: Binding<Bool>, confirm: @escaping () -> Void) -> some View {
        alert("Connect again?", isPresented: isPresented) {
            Button("Remove and connect again", role: .destructive, action: confirm)
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("The conversations on this phone will be removed, and messages that have not been sent will be lost. Copy those first. You will need a new code from your Mac.")
        }
    }
}

/// True when the app runs on Apple Vision Pro, as the iPad app. An app there gets no view
/// of the room, so it cannot read the code on the Mac's screen.
private let onVisionPro: Bool = {
    if #available(iOS 26.1, *) {
        return ProcessInfo.processInfo.isiOSAppOnVision
    }
    return NSClassFromString("UIWindowSceneGeometryPreferencesVision") != nil
}()

/// The first screen of a phone that is not connected: what the app is, and the two ways
/// to give it the Mac's code. On Apple Vision Pro there is one way: paste.
struct WelcomeView: View {
    @EnvironmentObject private var model: AppModel
    @EnvironmentObject private var report: ReportDraft
    @State private var scanning = false
    @State private var pasting = false

    var body: some View {
        InkScreen {
            if scanning {
                ScanView(
                    onCode: { code in
                        guard !report.showingReport else { return false }
                        submit(code)
                        return true
                    },
                    onPaste: { pasting = true },
                    onClose: { scanning = false }
                )
            } else {
                intro
            }
        }
        .reportEntry(screen: scanning ? "Scan pairing code" : "Welcome")
        .sheet(isPresented: $pasting) {
            PasteView { code in
                pasting = false
                submit(code)
            }
            .reportEntry(screen: "Paste pairing code", fromModal: true)
        }
    }

    private func submit(_ code: String) {
        Task { await model.connect(code: code) }
    }

    private var intro: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 20) {
                BrandLabel()
                Text("Talk to your company.")
                    .font(.largeTitle.weight(.bold))
                    .foregroundStyle(Palette.paper)
                    .accessibilityAddTraits(.isHeader)
                Text("Your agents run on your Mac. This phone connects to it and keeps a private copy of your conversations.")
                    .font(.body)
                    .foregroundStyle(Palette.dim)
                VStack(alignment: .leading, spacing: 18) {
                    WelcomeStep(
                        number: 1,
                        title: "Open LastCorp on your Mac",
                        detail: "Choose Connect a phone."
                    )
                    if onVisionPro {
                        WelcomeStep(
                            number: 2,
                            title: "Paste the code",
                            detail: "Choose Copy code on your Mac, then paste it here."
                        )
                    } else {
                        WelcomeStep(
                            number: 2,
                            title: "Scan the code",
                            detail: "Point this phone at the screen."
                        )
                    }
                }
                .padding(.top, 12)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.horizontal, 24)
            .padding(.top, 24)
            .padding(.bottom, 16)
        }
        .safeAreaInset(edge: .bottom, spacing: 0) {
            VStack(spacing: 6) {
                if onVisionPro {
                    Button("Paste a code") { pasting = true }
                        .buttonStyle(LimeButtonStyle())
                } else {
                    Button("Scan the code") { scanning = true }
                        .buttonStyle(LimeButtonStyle())
                    Button("Paste a code instead") { pasting = true }
                        .buttonStyle(PlainInkButtonStyle())
                }
            }
            .padding(.horizontal, 24)
            .padding(.vertical, 12)
            .background(Palette.charcoal)
        }
    }
}

private struct WelcomeStep: View {
    let number: Int
    let title: String
    let detail: String

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 14) {
            Text(String(number))
                .font(.subheadline.weight(.bold).monospacedDigit())
                .foregroundStyle(Palette.ink)
                .frame(minWidth: 28, minHeight: 28)
                .background(Palette.lime, in: Circle())
            VStack(alignment: .leading, spacing: 2) {
                Text(title)
                    .font(.headline)
                    .foregroundStyle(Palette.paper)
                Text(detail)
                    .font(.subheadline)
                    .foregroundStyle(Palette.dim)
            }
        }
        .accessibilityElement(children: .combine)
    }
}

/// The camera, the brackets and the hint. Without a camera, or without permission to use
/// it, it explains and offers the paste path.
private struct ScanView: View {
    enum Camera {
        case asking
        case allowed
        case denied
        case missing
    }

    let onCode: (String) -> Bool
    let onPaste: () -> Void
    let onClose: () -> Void
    @State private var camera = Camera.asking
    @State private var wrongCode = false

    var body: some View {
        VStack(spacing: 20) {
            switch camera {
            case .asking:
                Spacer()
                ProgressView()
                    .tint(Palette.lime)
                    .accessibilityLabel("Checking camera access")
                Spacer()
            case .allowed:
                ZStack {
                    ScannerView { text in
                        if ConnectCode.matches(text) {
                            return onCode(text)
                        }
                        wrongCode = true
                        return false
                    }
                    ScanBrackets()
                        .stroke(Palette.lime, style: StrokeStyle(lineWidth: 4, lineCap: .round, lineJoin: .round))
                        .aspectRatio(1, contentMode: .fit)
                        .padding(44)
                        .accessibilityHidden(true)
                }
                .clipShape(RoundedRectangle(cornerRadius: 20, style: .continuous))
                .padding(.horizontal, 16)
                Text(wrongCode
                    ? "That code is not from LastCorp. On your Mac: LastCorp, then Connect a phone."
                    : "On your Mac: LastCorp, then Connect a phone.")
                    .font(.callout)
                    .foregroundStyle(Palette.paper)
                    .multilineTextAlignment(.center)
                    .padding(.horizontal, 24)
            case .denied:
                explanation(
                    "The camera is off for LastCorp",
                    "Allow the camera for LastCorp in Settings, or paste the code."
                )
            case .missing:
                explanation("No camera on this device", "Paste the code your Mac shows.")
            }
            Button("Paste a code instead", action: onPaste)
                .buttonStyle(PlainInkButtonStyle())
                .padding(.horizontal, 24)
                .padding(.bottom, 12)
        }
        .toolbar {
            ToolbarItem(placement: .topBarLeading) {
                Button(action: onClose) {
                    Image(systemName: "xmark")
                        .font(.body.weight(.semibold))
                        .foregroundStyle(Palette.paper)
                        .frame(minWidth: 44, minHeight: 44)
                }
                .accessibilityLabel("Close the scanner")
            }
        }
        .task { await askForCamera() }
    }

    private func explanation(_ title: String, _ text: String) -> some View {
        VStack(spacing: 12) {
            Spacer()
            Image(systemName: "camera.fill")
                .font(.title2)
                .foregroundStyle(Palette.lime)
                .frame(width: 64, height: 64)
                .background(Palette.charcoal2, in: Circle())
                .padding(.bottom, 4)
                .accessibilityHidden(true)
            Text(title)
                .font(.title3.weight(.bold))
                .foregroundStyle(Palette.paper)
            Text(text)
                .font(.body)
                .foregroundStyle(Palette.dim)
            Spacer()
        }
        .multilineTextAlignment(.center)
        .padding(.horizontal, 32)
        .accessibilityElement(children: .combine)
    }

    private func askForCamera() async {
        guard AVCaptureDevice.default(for: .video) != nil else {
            camera = .missing
            return
        }
        switch AVCaptureDevice.authorizationStatus(for: .video) {
        case .authorized:
            camera = .allowed
        case .notDetermined:
            camera = await AVCaptureDevice.requestAccess(for: .video) ? .allowed : .denied
        default:
            camera = .denied
        }
    }
}

/// Four corner brackets of a square.
private struct ScanBrackets: Shape {
    func path(in rect: CGRect) -> Path {
        let arm = min(rect.width, rect.height) * 0.16
        var path = Path()
        path.move(to: CGPoint(x: rect.minX, y: rect.minY + arm))
        path.addLine(to: CGPoint(x: rect.minX, y: rect.minY))
        path.addLine(to: CGPoint(x: rect.minX + arm, y: rect.minY))
        path.move(to: CGPoint(x: rect.maxX - arm, y: rect.minY))
        path.addLine(to: CGPoint(x: rect.maxX, y: rect.minY))
        path.addLine(to: CGPoint(x: rect.maxX, y: rect.minY + arm))
        path.move(to: CGPoint(x: rect.maxX, y: rect.maxY - arm))
        path.addLine(to: CGPoint(x: rect.maxX, y: rect.maxY))
        path.addLine(to: CGPoint(x: rect.maxX - arm, y: rect.maxY))
        path.move(to: CGPoint(x: rect.minX + arm, y: rect.maxY))
        path.addLine(to: CGPoint(x: rect.minX, y: rect.maxY))
        path.addLine(to: CGPoint(x: rect.minX, y: rect.maxY - arm))
        return path
    }
}

/// The camera preview. `onText` gets the text of each QR code in view and returns true
/// when it took the code; the camera then stops.
private struct ScannerView: UIViewControllerRepresentable {
    let onText: (String) -> Bool

    func makeUIViewController(context: Context) -> ScannerController {
        let controller = ScannerController()
        controller.onText = onText
        return controller
    }

    func updateUIViewController(_ controller: ScannerController, context: Context) {
        controller.onText = onText
    }
}

final class ScannerController: UIViewController, AVCaptureMetadataOutputObjectsDelegate {
    var onText: ((String) -> Bool)?
    private let capture = AVCaptureSession()
    private let captureQueue = DispatchQueue(label: "lastcorp.scanner")
    private var preview: AVCaptureVideoPreviewLayer?
    private var taken = false
    /// Follows the phone, and the camera in use, so the preview stays upright on each screen.
    private var rotation: AVCaptureDevice.RotationCoordinator?
    private var rotationWatch: NSKeyValueObservation?

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = UIColor(Palette.charcoal2)
        guard let device = AVCaptureDevice.default(for: .video),
              let input = try? AVCaptureDeviceInput(device: device),
              capture.canAddInput(input)
        else { return }
        capture.addInput(input)
        let output = AVCaptureMetadataOutput()
        guard capture.canAddOutput(output) else { return }
        capture.addOutput(output)
        guard output.availableMetadataObjectTypes.contains(.qr) else { return }
        output.metadataObjectTypes = [.qr]
        output.setMetadataObjectsDelegate(self, queue: .main)

        let layer = AVCaptureVideoPreviewLayer(session: capture)
        layer.videoGravity = .resizeAspectFill
        layer.frame = view.bounds
        view.layer.addSublayer(layer)
        preview = layer

        let rotation = AVCaptureDevice.RotationCoordinator(device: device, previewLayer: layer)
        self.rotation = rotation
        rotationWatch = rotation.observe(
            \.videoRotationAngleForHorizonLevelPreview, options: [.initial, .new]
        ) { [weak layer] coordinator, _ in
            let angle = coordinator.videoRotationAngleForHorizonLevelPreview
            DispatchQueue.main.async {
                guard let connection = layer?.connection,
                      connection.isVideoRotationAngleSupported(angle)
                else { return }
                connection.videoRotationAngle = angle
            }
        }
    }

    override func viewDidLayoutSubviews() {
        super.viewDidLayoutSubviews()
        preview?.frame = view.bounds
    }

    override func viewWillAppear(_ animated: Bool) {
        super.viewWillAppear(animated)
        let capture = capture
        captureQueue.async {
            if !capture.isRunning { capture.startRunning() }
        }
    }

    override func viewWillDisappear(_ animated: Bool) {
        super.viewWillDisappear(animated)
        stop()
    }

    private func stop() {
        let capture = capture
        captureQueue.async {
            if capture.isRunning { capture.stopRunning() }
        }
    }

    func metadataOutput(
        _ output: AVCaptureMetadataOutput,
        didOutput metadataObjects: [AVMetadataObject],
        from connection: AVCaptureConnection
    ) {
        guard !taken else { return }
        for object in metadataObjects {
            guard let code = object as? AVMetadataMachineReadableCodeObject,
                  code.type == .qr,
                  let text = code.stringValue
            else { continue }
            if onText?(text) == true {
                taken = true
                stop()
                return
            }
        }
    }
}

/// A sheet with one field for the code. The field is emptied as soon as the code is taken.
private struct PasteView: View {
    let onCode: (String) -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var text = ""
    @FocusState private var focused: Bool

    private var entered: String {
        text.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    var body: some View {
        NavigationStack {
            VStack(alignment: .leading, spacing: 16) {
                Text("On your Mac, open LastCorp and choose Connect a phone. Paste the code it shows here.")
                    .font(.callout)
                    .foregroundStyle(Palette.secondary)
                TextField("Code", text: $text, axis: .vertical)
                    .font(.system(.footnote, design: .monospaced))
                    .foregroundStyle(Palette.ink)
                    .lineLimit(3...6)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                    .keyboardType(.asciiCapable)
                    .privacySensitive()
                    .focused($focused)
                    .padding(12)
                    .background(Palette.card, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: 12, style: .continuous)
                            .stroke(Palette.hairline, lineWidth: 1)
                    )
                    .accessibilityLabel("Code from your Mac")
                Button("Connect") {
                    let code = entered
                    text = ""
                    onCode(code)
                }
                .buttonStyle(LimeButtonStyle())
                .disabled(entered.isEmpty)
                .opacity(entered.isEmpty ? 0.5 : 1)
                Spacer()
            }
            .padding(20)
            .background(Palette.paper)
            .navigationTitle("Paste a code")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") {
                        text = ""
                        dismiss()
                    }
                }
            }
            .onAppear { focused = true }
            .onDisappear { text = "" }
        }
        .tint(Palette.ink)
        .preferredColorScheme(.light)
    }
}

/// The app could not open what it keeps on this phone. It can start once more, or the
/// owner can choose to connect again.
struct FailedView: View {
    @EnvironmentObject private var model: AppModel
    let message: String
    @State private var askingToConnectAgain = false

    var body: some View {
        InkScreen {
            ScrollView {
                VStack(alignment: .leading, spacing: 20) {
                    BrandLabel()
                    Text("LastCorp could not start")
                        .font(.largeTitle.weight(.bold))
                        .foregroundStyle(Palette.paper)
                        .accessibilityAddTraits(.isHeader)
                    ErrorNotice(
                        title: "Could not open LastCorp",
                        message: message,
                        onCharcoal: true
                    )
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, 24)
                .padding(.top, 24)
                .padding(.bottom, 16)
            }
            .safeAreaInset(edge: .bottom, spacing: 0) {
                VStack(spacing: 6) {
                    Button("Try again") {
                        Task { await model.retryStart() }
                    }
                    .buttonStyle(LimeButtonStyle())
                    Button("Connect again") { askingToConnectAgain = true }
                        .buttonStyle(PlainInkButtonStyle())
                }
                .padding(.horizontal, 24)
                .padding(.vertical, 12)
                .background(Palette.charcoal)
            }
        }
        .connectAgainQuestion(isPresented: $askingToConnectAgain) {
            Task { await model.connectAgain() }
        }
    }
}

/// The three steps of connecting, or why it stopped.
struct ConnectingView: View {
    @EnvironmentObject private var model: AppModel
    @State private var askingToConnectAgain = false

    var body: some View {
        InkScreen {
            ScrollView {
                VStack(alignment: .leading, spacing: 20) {
                    BrandLabel()
                    Text(model.connectError.isEmpty ? "Connecting" : "Could not connect")
                        .font(.largeTitle.weight(.bold))
                        .foregroundStyle(Palette.paper)
                        .accessibilityAddTraits(.isHeader)
                    VStack(alignment: .leading, spacing: 16) {
                        ForEach(AppModel.ConnectStep.allCases, id: \.rawValue) { step in
                            ConnectStepRow(
                                title: step.title,
                                state: state(of: step),
                                note: step == model.connectStep && model.connectError.isEmpty ? model.connectNote : ""
                            )
                        }
                    }
                    .padding(.top, 8)
                    if !model.connectError.isEmpty {
                        ErrorNotice(
                            title: "Connection stopped",
                            message: model.connectError,
                            onCharcoal: true
                        )
                        .padding(.top, 8)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, 24)
                .padding(.top, 24)
                .padding(.bottom, 16)
            }
            .safeAreaInset(edge: .bottom, spacing: 0) {
                if !model.connectError.isEmpty {
                    VStack(spacing: 6) {
                        Button("Try again") {
                            Task { await model.tryAgain() }
                        }
                        .buttonStyle(LimeButtonStyle())
                        // A phone scanned just now holds nothing: "Try again" starts it over.
                        if model.keepsDataOnTryAgain {
                            Button("Connect again") { askingToConnectAgain = true }
                                .buttonStyle(PlainInkButtonStyle())
                        }
                    }
                    .padding(.horizontal, 24)
                    .padding(.vertical, 12)
                    .background(Palette.charcoal)
                }
            }
        }
        .connectAgainQuestion(isPresented: $askingToConnectAgain) {
            Task { await model.connectAgain() }
        }
        // iOS suspends the app when the screen locks, and the download stops with it.
        // A screen that says why connecting stopped may lock.
        .onChange(of: model.connectError.isEmpty, initial: true) { _, running in
            UIApplication.shared.isIdleTimerDisabled = running
        }
        .onDisappear { UIApplication.shared.isIdleTimerDisabled = false }
    }

    private func state(of step: AppModel.ConnectStep) -> ConnectStepRow.State {
        if step.rawValue < model.connectStep.rawValue { return .done }
        if step != model.connectStep { return .pending }
        return model.connectError.isEmpty ? .active : .stopped
    }
}

private struct ConnectStepRow: View {
    enum State: String {
        case pending = "not started"
        case active = "in progress"
        case done = "done"
        case stopped = "stopped"
    }

    let title: String
    let state: State
    let note: String

    var body: some View {
        HStack(alignment: .top, spacing: 14) {
            Group {
                switch state {
                case .pending:
                    Image(systemName: "circle").foregroundStyle(Palette.charcoal3)
                case .active:
                    ProgressView().tint(Palette.lime)
                case .done:
                    Image(systemName: "checkmark.circle.fill").foregroundStyle(Palette.lime)
                case .stopped:
                    Image(systemName: "exclamationmark.circle").foregroundStyle(Palette.paper)
                }
            }
            .font(.title3)
            .frame(width: 28, height: 28)
            VStack(alignment: .leading, spacing: 4) {
                Text(title)
                    .font(.body.weight(state == .pending ? .regular : .medium))
                    .foregroundStyle(state == .pending ? Palette.dim : Palette.paper)
                if !note.isEmpty {
                    Text(verbatim: note)
                        .font(.footnote.monospacedDigit())
                        .foregroundStyle(Palette.dim)
                }
            }
            .padding(.top, 3)
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(title)
        .accessibilityValue(note.isEmpty ? state.rawValue : "\(state.rawValue). \(note)")
    }
}
