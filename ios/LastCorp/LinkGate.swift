import SwiftUI

extension View {
    /// A link below this view opens nothing by itself. A web link asks first and names its
    /// host; a link of any other kind does nothing.
    func webLinkGate(askedLink: Binding<URL?>? = nil) -> some View {
        modifier(WebLinkGate(externalAskedLink: askedLink))
    }
}

private struct WebLinkGate: ViewModifier {
    /// The system's way to open an address. The content gets the stricter one.
    @Environment(\.openURL) private var openURL
    /// A web link, held until the owner says to open it.
    let externalAskedLink: Binding<URL?>?
    @State private var localAskedLink: URL?

    private var askedLink: Binding<URL?> { externalAskedLink ?? $localAskedLink }
    @State private var askedHost = ""

    init(externalAskedLink: Binding<URL?>?) {
        self.externalAskedLink = externalAskedLink
    }

    private var gate: OpenURLAction {
        OpenURLAction { url in
            let scheme = url.scheme?.lowercased() ?? ""
            if scheme == "http" || scheme == "https", let host = url.host, !host.isEmpty {
                askedHost = host
                askedLink.wrappedValue = url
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
                    get: { askedLink.wrappedValue != nil },
                    set: { if !$0 { askedLink.wrappedValue = nil } }
                ),
                presenting: askedLink.wrappedValue
            ) { url in
                Button("Open") { openURL(url) }
                Button("Cancel", role: .cancel) {}
            } message: { url in
                Text(verbatim: String(url.absoluteString.prefix(300)))
            }
    }
}
