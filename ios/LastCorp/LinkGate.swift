import SwiftUI

extension View {
    /// A link below this view opens nothing by itself. A web link asks first and names its
    /// host; a link of any other kind does nothing.
    func webLinkGate() -> some View {
        modifier(WebLinkGate())
    }
}

private struct WebLinkGate: ViewModifier {
    /// The system's way to open an address. The content gets the stricter one.
    @Environment(\.openURL) private var openURL
    /// A web link, held until the owner says to open it.
    @State private var askedLink: URL?
    @State private var askedHost = ""

    private var gate: OpenURLAction {
        OpenURLAction { url in
            let scheme = url.scheme?.lowercased() ?? ""
            if scheme == "http" || scheme == "https", let host = url.host, !host.isEmpty {
                askedHost = host
                askedLink = url
            }
            return .handled
        }
    }

    func body(content: Content) -> some View {
        content
            .environment(\.openURL, gate)
            .alert(
                Text(verbatim: "Open " + askedHost + "?"),
                isPresented: Binding(
                    get: { askedLink != nil },
                    set: { if !$0 { askedLink = nil } }
                ),
                presenting: askedLink
            ) { url in
                Button("Open") { openURL(url) }
                Button("Cancel", role: .cancel) {}
            } message: { url in
                Text(verbatim: String(url.absoluteString.prefix(300)))
            }
    }
}
