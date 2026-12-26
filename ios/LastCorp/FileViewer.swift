import QuickLook
import SwiftUI

/// One file: fetched when it is not on the phone yet, then read by the app or by QuickLook.
struct FileViewer: View {
    @EnvironmentObject private var model: AppModel
    @Environment(\.dismiss) private var dismiss
    let entry: ChatFileEntry
    /// True when the viewer was pushed over the file list.
    let pushed: Bool

    private enum Phase {
        case loading
        case failed(String)
        case text(URL, TextContent)
        case preview(URL)

        var url: URL? {
            switch self {
            case .text(let url, _), .preview(let url): return url
            case .loading, .failed: return nil
            }
        }
    }

    @State private var phase = Phase.loading
    @State private var attempt = 0

    var body: some View {
        VStack(spacing: 0) {
            header
            content
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .webLinkGate()
        }
        .background(Palette.paper.ignoresSafeArea())
        .environment(\.colorScheme, .light)
        .toolbar(.hidden, for: .navigationBar)
        .task(id: attempt) { await load() }
    }

    private var header: some View {
        HStack(alignment: .center, spacing: 8) {
            Button {
                dismiss()
            } label: {
                Image(systemName: pushed ? "chevron.left" : "xmark")
                    .font(.title3.weight(.semibold))
                    .foregroundStyle(Palette.paper)
                    .frame(minWidth: 44, minHeight: 44)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel(pushed ? "Files" : "Close")
            Text(verbatim: entry.name)
                .font(.headline.weight(.bold))
                .foregroundStyle(Palette.paper)
                .lineLimit(2)
                .truncationMode(.middle)
                .frame(maxWidth: .infinity, alignment: .leading)
                .accessibilityAddTraits(.isHeader)
            if let url = phase.url {
                ShareLink(item: url) {
                    Image(systemName: "square.and.arrow.up")
                        .font(.title3)
                        .foregroundStyle(Palette.paper)
                        .frame(minWidth: 44, minHeight: 44)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Share or save")
            }
        }
        .padding(.horizontal, 6)
        .padding(.top, 8)
        .padding(.bottom, 12)
        .background(
            UnevenRoundedRectangle(bottomLeadingRadius: 24, bottomTrailingRadius: 24, style: .continuous)
                .fill(Palette.charcoal)
                .ignoresSafeArea(edges: .top)
        )
    }

    @ViewBuilder
    private var content: some View {
        switch phase {
        case .loading:
            VStack(spacing: 12) {
                ProgressView()
                    .tint(Palette.ink)
                Text(verbatim: "Opening " + entry.name)
                    .font(.callout)
                    .foregroundStyle(Palette.ink)
                    .lineLimit(3)
                    .truncationMode(.middle)
                    .multilineTextAlignment(.center)
                Text(verbatim: entry.sizeText)
                    .font(.footnote)
                    .foregroundStyle(Palette.secondary)
            }
            .padding(32)
        case .failed(let message):
            VStack(spacing: 14) {
                Text(verbatim: message)
                    .font(.callout)
                    .foregroundStyle(Palette.ink)
                    .multilineTextAlignment(.center)
                Button {
                    phase = .loading
                    attempt += 1
                } label: {
                    Text("Try again")
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(Palette.ink)
                        .padding(.horizontal, 22)
                        .frame(minHeight: 44)
                        .background(Palette.lime, in: Capsule())
                }
                .buttonStyle(.plain)
            }
            .padding(32)
        case .text(_, let text):
            TextReader(content: text)
        case .preview(let url):
            QuickLookPreview(url: url)
                .ignoresSafeArea(edges: .bottom)
        }
    }

    private func load() async {
        if phase.url != nil { return }
        do {
            let url = try await model.fileURL(for: entry)
            let kind = entry.kind
            if kind.isText, let text = await TextContent.read(url, kind: kind) {
                phase = .text(url, text)
            } else {
                phase = .preview(url)
            }
        } catch {
            phase = .failed(error.localizedDescription)
        }
    }
}

/// A text file prepared for the screen, off the main thread.
struct TextContent: Sendable {
    enum Body: Sendable {
        case markdown([MarkdownBlock])
        case prose([String])
        case fixed([String])
    }

    var body: Body
    /// True when only the start of the file is shown.
    var cut: Bool

    private static let limit = 300_000
    private static let longestLine = 2_000

    /// Nil when the file is not UTF-8 text. QuickLook shows it then.
    static func read(_ url: URL, kind: FileKind) async -> TextContent? {
        await Task.detached(priority: .userInitiated) { () -> TextContent? in
            // Only the start of a large file is read. The bytes may stop inside a character,
            // so up to three trailing bytes are dropped until the rest decodes.
            guard let handle = try? FileHandle(forReadingFrom: url) else { return nil }
            defer { try? handle.close() }
            guard var data = try? handle.read(upToCount: limit + 1) else { return nil }
            let cut = data.count > limit
            if cut { data.removeLast() }
            var decoded = String(data: data, encoding: .utf8)
            var dropped = 0
            while decoded == nil, cut, dropped < 3, !data.isEmpty {
                data.removeLast()
                dropped += 1
                decoded = String(data: data, encoding: .utf8)
            }
            guard let text = decoded else { return nil }
            switch kind {
            case .markdown:
                return TextContent(body: .markdown(MarkdownParser.parse(text)), cut: cut)
            case .plainText:
                return TextContent(body: .prose(chunks(text)), cut: cut)
            default:
                return TextContent(body: .fixed(chunks(text)), cut: cut)
            }
        }.value
    }

    /// The text in pieces of some lines each, with very long lines broken: one very large
    /// text view does not draw.
    static func chunks(_ text: String) -> [String] {
        var lines: [Substring] = []
        let unix = text.replacingOccurrences(of: "\r\n", with: "\n")
        for line in unix.split(separator: "\n", omittingEmptySubsequences: false) {
            var rest = line
            repeat {
                lines.append(rest.prefix(longestLine))
                rest = rest.dropFirst(longestLine)
            } while !rest.isEmpty
        }
        return stride(from: 0, to: lines.count, by: 100).map { start in
            lines[start..<min(start + 100, lines.count)].joined(separator: "\n")
        }
    }
}

private struct TextReader: View {
    let content: TextContent

    private var cutNote: some View {
        Text("This is the start of the file. Share it to read the rest.")
            .font(.footnote)
            .foregroundStyle(Palette.secondary)
    }

    var body: some View {
        switch content.body {
        case .markdown(let blocks):
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 12) {
                    ForEach(blocks.indices, id: \.self) { index in
                        MarkdownBlockView(block: blocks[index])
                    }
                    if content.cut { cutNote }
                }
                .padding(18)
            }
        case .prose(let pieces):
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 0) {
                    ForEach(pieces.indices, id: \.self) { index in
                        Text(verbatim: pieces[index])
                            .font(.body)
                            .foregroundStyle(Palette.ink)
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    if content.cut { cutNote }
                }
                .padding(18)
            }
        case .fixed(let pieces):
            GeometryReader { geometry in
                ScrollView([.vertical, .horizontal]) {
                    VStack(alignment: .leading, spacing: 0) {
                        ForEach(pieces.indices, id: \.self) { index in
                            Text(verbatim: pieces[index])
                                .font(.system(.footnote, design: .monospaced))
                                .foregroundStyle(Palette.ink)
                                .textSelection(.enabled)
                                .fixedSize(horizontal: true, vertical: true)
                        }
                        if content.cut { cutNote.padding(.top, 12) }
                    }
                    .padding(14)
                    .frame(
                        minWidth: geometry.size.width, minHeight: geometry.size.height, alignment: .topLeading
                    )
                }
            }
        }
    }
}

/// QuickLook on one cached file. A link inside it goes through the app's link question.
private struct QuickLookPreview: UIViewControllerRepresentable {
    let url: URL

    func makeCoordinator() -> Coordinator {
        Coordinator(url: url)
    }

    func makeUIViewController(context: Context) -> QLPreviewController {
        context.coordinator.openURL = context.environment.openURL
        let controller = QLPreviewController()
        controller.overrideUserInterfaceStyle = .light
        controller.dataSource = context.coordinator
        controller.delegate = context.coordinator
        return controller
    }

    func updateUIViewController(_ controller: QLPreviewController, context: Context) {
        context.coordinator.openURL = context.environment.openURL
    }

    final class Coordinator: NSObject, QLPreviewControllerDataSource, QLPreviewControllerDelegate {
        let url: URL
        var openURL: OpenURLAction?

        init(url: URL) {
            self.url = url
        }

        func numberOfPreviewItems(in controller: QLPreviewController) -> Int { 1 }

        func previewController(_ controller: QLPreviewController, previewItemAt index: Int) -> QLPreviewItem {
            url as NSURL
        }

        func previewController(_ controller: QLPreviewController, shouldOpen url: URL, for item: QLPreviewItem) -> Bool {
            openURL?(url)
            return false
        }
    }
}
