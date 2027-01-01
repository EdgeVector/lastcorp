import SwiftUI

/// The files the agents created, newest first, for one agent or for all.
struct FilesView: View {
    @EnvironmentObject private var model: AppModel
    @Environment(\.dismiss) private var dismiss
    /// Set to list one agent's files only.
    var agentID: String?
    @State private var search = ""
    @State private var reportHostID = UUID()

    private var rows: [ChatFileEntry] {
        let term = search.trimmingCharacters(in: .whitespacesAndNewlines)
        return model.files.entries.filter { entry in
            (agentID == nil || entry.agentID == agentID)
                && (term.isEmpty || entry.name.localizedCaseInsensitiveContains(term))
        }
    }

    private func agentName(_ id: String) -> String {
        model.chat.thread(id)?.agent.displayName ?? id
    }

    private var isSearching: Bool {
        !search.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    var body: some View {
        NavigationStack {
            VStack(spacing: 0) {
                header
                list
                    .background(
                        UnevenRoundedRectangle(topLeadingRadius: 28, topTrailingRadius: 28, style: .continuous)
                            .fill(Palette.canvas)
                            .ignoresSafeArea(edges: .bottom)
                    )
            }
            .reportEntry(screen: "Files", fromModal: true, hostID: reportHostID)
            .background(Palette.charcoal.ignoresSafeArea())
            .toolbar(.hidden, for: .navigationBar)
            .navigationDestination(for: ChatFileEntry.self) { entry in
                FileViewer(entry: entry, pushed: true)
                    .reportEntry(screen: "File viewer", fromModal: true, hostID: reportHostID)
            }
        }
        .reportHost(id: reportHostID)
        .environment(\.colorScheme, .dark)
    }

    private var header: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(alignment: .bottom) {
                VStack(alignment: .leading, spacing: 2) {
                    if let agentID {
                        Text(verbatim: "From " + agentName(agentID))
                            .font(.caption.weight(.bold))
                            .foregroundStyle(Palette.lime)
                            .lineLimit(1)
                    }
                    Text("Files")
                        .font(.system(.largeTitle, design: .default, weight: .heavy))
                        .tracking(-1.2)
                        .foregroundStyle(Palette.paper)
                        .accessibilityAddTraits(.isHeader)
                }
                Spacer(minLength: 12)
                Button {
                    dismiss()
                } label: {
                    Image(systemName: "xmark")
                        .font(.body.weight(.bold))
                        .foregroundStyle(Palette.paper)
                        .frame(width: 46, height: 46)
                        .background(Palette.charcoal2, in: Circle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Close")
            }
            TextField(
                "Search by name",
                text: $search,
                prompt: Text("Search by name").foregroundStyle(Palette.dim)
            )
            .font(.subheadline)
            .foregroundStyle(Palette.paper)
            .tint(Palette.lime)
            .autocorrectionDisabled()
            .textInputAutocapitalization(.never)
            .submitLabel(.search)
            .padding(.horizontal, 16)
            .frame(minHeight: 44)
            .background(Palette.charcoal2, in: Capsule())
        }
        .padding(.horizontal, 20)
        .padding(.top, 14)
        .padding(.bottom, 18)
    }

    private var list: some View {
        ScrollView {
            LazyVStack(spacing: 0) {
                ForEach(rows) { entry in
                    NavigationLink(value: entry) {
                        FileRow(entry: entry, agent: agentName(entry.agentID))
                    }
                    .buttonStyle(.plain)
                }
                if model.files.total > model.files.entries.count {
                    Text(verbatim: "Showing the newest \(model.files.entries.count) of \(model.files.total)")
                        .font(.footnote)
                        .foregroundStyle(Palette.secondary)
                        .padding(.vertical, 16)
                }
            }
            .padding(.vertical, 10)
        }
        .scrollDismissesKeyboard(.immediately)
        .overlay {
            if rows.isEmpty {
                EmptyNotice(
                    systemImage: isSearching ? "magnifyingglass" : "folder",
                    title: isSearching ? "No matching files" : "No files yet",
                    detail: isSearching
                        ? "Try another name."
                        : "Files your agents create will show up here."
                )
                .padding(32)
            }
        }
        .refreshable { await model.refresh(force: true) }
        .onAppear { Palette.tintRefreshSpinner(onCharcoal: false) }
    }
}

/// The small label that says what kind of file it is.
struct FileBadge: View {
    let kind: FileKind
    @ScaledMetric(relativeTo: .caption2) private var side: CGFloat = 42

    var body: some View {
        Text(verbatim: kind.badge)
            .font(.caption2.weight(.heavy))
            .foregroundStyle(Palette.paper)
            .lineLimit(1)
            .minimumScaleFactor(0.6)
            .padding(.horizontal, 3)
            .frame(width: side, height: side)
            .background(Palette.charcoal, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
    }
}

private struct FileRow: View {
    let entry: ChatFileEntry
    let agent: String

    private var details: String {
        [agent, entry.sizeText, entry.date.map(ChatFormat.listTime) ?? ""]
            .filter { !$0.isEmpty }
            .joined(separator: " · ")
    }

    var body: some View {
        HStack(alignment: .center, spacing: 12) {
            FileBadge(kind: entry.kind)
            VStack(alignment: .leading, spacing: 2) {
                Text(verbatim: entry.name)
                    .font(.callout.weight(.semibold))
                    .foregroundStyle(Palette.ink)
                    .lineLimit(2)
                    .truncationMode(.middle)
                    .multilineTextAlignment(.leading)
                Text(verbatim: details)
                    .font(.footnote)
                    .foregroundStyle(Palette.secondary)
                    .lineLimit(2)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(.horizontal, 20)
        .padding(.vertical, 10)
        .frame(minHeight: 56)
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
    }
}

/// A file a message names, under its bubble.
struct FileChip: View {
    let entry: ChatFileEntry
    let open: () -> Void

    var body: some View {
        Button(action: open) {
            HStack(spacing: 10) {
                FileBadge(kind: entry.kind)
                VStack(alignment: .leading, spacing: 1) {
                    Text(verbatim: entry.name)
                        .font(.footnote.weight(.semibold))
                        .foregroundStyle(Palette.ink)
                        .lineLimit(2)
                        .truncationMode(.middle)
                        .multilineTextAlignment(.leading)
                    if entry.size > 0 || !entry.createdAt.isEmpty {
                        Text(verbatim: entry.sizeText)
                            .font(.caption)
                            .foregroundStyle(Palette.secondary)
                    }
                }
            }
            .padding(8)
            .padding(.trailing, 6)
            .background(Palette.card, in: RoundedRectangle(cornerRadius: 16, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: 16, style: .continuous)
                    .stroke(Palette.hairline, lineWidth: 1)
            )
            .contentShape(RoundedRectangle(cornerRadius: 16, style: .continuous))
        }
        .buttonStyle(.plain)
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isButton)
    }
}
