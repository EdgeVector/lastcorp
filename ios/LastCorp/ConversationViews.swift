import ImageIO
import PhotosUI
import SwiftUI
import UIKit

/// One row of a conversation: a day separator or a message.
private enum ConversationEntry: Identifiable {
    case day(String, key: String)
    case message(ChatMessage)

    var id: String {
        switch self {
        case .day(_, let key):
            return key
        case .message(let message):
            return message.id
        }
    }
}

struct ConversationView: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.scenePhase) private var scenePhase
    @EnvironmentObject private var model: AppModel
    @EnvironmentObject private var report: ReportDraft
    let thread: AgentThread
    @Binding var draft: String
    /// Presentations owned by the chat list can cover the detail on wider screens.
    let parentCoversConversation: Bool
    /// The corner the clock takes, when the header sits beside it. Zero when it sits below.
    let clock: CGSize
    /// Set while the list is not in view.
    let onBack: (() -> Void)?
    @State private var showingAbout = false
    /// A file a message names, while it is open.
    @State private var openedFile: ChatFileEntry?
    @State private var askingToConnectAgain = false
    @State private var connectingAgain = false
    @State private var askedWebLink: URL?
    @State private var pickedPhoto: PhotosPickerItem?
    @State private var preparingPhoto = false
    @State private var photoError = ""
    @State private var photoLoadGeneration = 0

    /// True while the newest message is in view. The conversation then stays there when the
    /// phone is folded or turned, the keyboard opens or a message arrives.
    @State private var atEnd = true
    @State private var place = Place()
    /// Messages that arrived after the owner left the end of the conversation.
    @State private var unseenMessageIDs: [String] = []
    /// The scroll request whose geometry updates must not look like owner scrolling.
    @State private var programmaticScroll: ProgrammaticScroll?
    @State private var ownerIsDragging = false

    private enum ProgrammaticScroll: Equatable {
        case follow
        case jump
    }

    /// Where the messages are in the scroll view.
    private struct Place: Equatable {
        var content = CGSize.zero
        var visible = CGRect.zero
        var messageIDs: [String] = []
        var loadGeneration: Int?
        var conversationVisible = false

        var isEnd: Bool {
            loadGeneration != nil && content.height > 0 && visible.height > 0
                && visible.maxY >= content.height - 40
        }
    }

    /// What an open conversation shows before its messages are read, and when it has none.
    @ViewBuilder
    private var placeholder: some View {
        if !messages.isEmpty || !thread.statusLine.isEmpty || thread.isWorking {
            EmptyView()
        } else if model.conversations[thread.id] == nil {
            VStack(spacing: 12) {
                ProgressView()
                    .tint(Palette.ink)
                    .accessibilityHidden(true)
                Text("Opening the conversation")
                    .font(.callout)
                    .foregroundStyle(Palette.secondary)
            }
        } else {
            EmptyNotice(
                systemImage: "bubble.left.and.bubble.right",
                title: "No messages yet",
                detail: "Write the first one below."
            )
            .padding(32)
        }
    }

    private static let bottomID = "conversation-bottom"

    private var messages: [ChatMessage] {
        model.conversations[thread.id] ?? []
    }

    private var entries: [ConversationEntry] {
        let calendar = Calendar.current
        var out: [ConversationEntry] = []
        var lastDay: Date?
        for message in messages {
            if let date = message.date {
                let day = calendar.startOfDay(for: date)
                if day != lastDay {
                    lastDay = day
                    out.append(.day(ChatFormat.day(date), key: "day-" + String(Int(day.timeIntervalSince1970))))
                }
            }
            out.append(.message(message))
        }
        return out
    }

    private var sendError: String { model.sendErrors[thread.id] ?? "" }

    private var canSend: Bool {
        !model.sending.contains(thread.id)
            && !preparingPhoto
            && (!draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                || model.photoDrafts[thread.id] != nil)
    }

    private var indexedFileIDs: Set<String> {
        Set(model.files.entries.map(\.id))
    }

    private var conversationVisible: Bool {
        !parentCoversConversation && !report.showingReport && !showingAbout
            && openedFile == nil && !askingToConnectAgain && !connectingAgain
            && askedWebLink == nil && scenePhase == .active
    }

    var body: some View {
        ScrollViewReader { proxy in
            ScrollView {
                VStack(spacing: 10) {
                    ForEach(entries) { entry in
                        switch entry {
                        case .day(let label, _):
                            Text(verbatim: label.uppercased())
                                .font(.caption2.weight(.bold))
                                .tracking(0.8)
                                .foregroundStyle(Palette.secondary)
                                .padding(.vertical, 4)
                                .frame(maxWidth: .infinity)
                        case .message(let message):
                            if message.id == unseenMessageIDs.first {
                                newMessagesMarker
                            }
                            MessageBubble(
                                message: message,
                                delivered: model.delivered(message, in: thread),
                                skipped: model.skipped(message, in: thread),
                                files: model.files.references(in: message.body),
                                indexedFileIDs: indexedFileIDs,
                                viewerClosed: openedFile == nil,
                                openFile: { openedFile = $0 }
                            )
                        }
                    }
                    if !thread.statusLine.isEmpty {
                        NowCard(thread: thread)
                    } else if thread.isWorking {
                        WorkingBubble()
                    }
                    Color.clear
                        .frame(height: 1)
                        .id(Self.bottomID)
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 14)
                .onGeometryChange(for: Place.self) { geometry in
                    Place(
                        content: geometry.size,
                        visible: geometry.bounds(of: .scrollView) ?? .zero,
                        messageIDs: messages.map(\.id),
                        loadGeneration: model.conversationLoadGenerations[thread.id],
                        conversationVisible: conversationVisible
                    )
                } action: { new in
                    let old = place
                    place = new
                    let onlyPositionMoved = old.content == new.content
                        && old.visible.size == new.visible.size
                        && old.messageIDs == new.messageIDs
                        && old.loadGeneration == new.loadGeneration
                        && old.conversationVisible == new.conversationVisible
                    if new.isEnd {
                        reachedLatestEdge(new)
                        programmaticScroll = nil
                        return
                    }
                    if let programmaticScroll {
                        if !onlyPositionMoved {
                            scrollToEnd(proxy, animated: false, kind: programmaticScroll)
                        }
                    } else if onlyPositionMoved {
                        // Only the position moved: the owner scrolled.
                        atEnd = false
                    } else if atEnd {
                        scrollToEnd(proxy, animated: false, kind: .follow)
                    }
                }
            }
            .defaultScrollAnchor(.bottom)
            .webLinkGate(askedLink: $askedWebLink)
            .overlay { placeholder }
            .simultaneousGesture(
                DragGesture(minimumDistance: 1).onChanged { value in
                    guard abs(value.translation.height) > abs(value.translation.width) else { return }
                    ownerIsDragging = true
                    programmaticScroll = nil
                    atEnd = false
                }.onEnded { _ in
                    guard ownerIsDragging else { return }
                    ownerIsDragging = false
                    atEnd = place.isEnd
                    if atEnd {
                        reachedLatestEdge(place)
                    }
                }
            )
            .overlay(alignment: .bottomTrailing) {
                if !unseenMessageIDs.isEmpty {
                    jumpToLatestButton(proxy)
                        .padding(.trailing, 14)
                        .padding(.bottom, 10)
                }
            }
            .onAppear {
                scrollToEnd(proxy, animated: false, kind: .follow)
            }
            .onChange(of: messages.map(\.id)) { oldIDs, newIDs in
                messagesChanged(from: oldIDs, to: newIDs, proxy: proxy)
            }
            .onChange(of: thread.isWorking) { _, _ in
                if atEnd {
                    scrollToEnd(proxy, animated: true, kind: .follow)
                }
            }
        }
        .background(PaperBackground())
        .safeAreaInset(edge: .top, spacing: 0) {
            header
        }
        .safeAreaInset(edge: .bottom, spacing: 0) {
            composer
        }
        .sheet(isPresented: $showingAbout) {
            AboutAgentView(thread: thread)
                .reportEntry(screen: "Conversation about", fromModal: true)
        }
        .fullScreenCover(item: $openedFile) { entry in
            FileViewer(entry: entry, pushed: false)
                .reportEntry(screen: "File viewer", fromModal: true)
        }
        .connectAgainQuestion(isPresented: $askingToConnectAgain) {
            connectingAgain = true
            Task {
                await model.connectAgain()
                connectingAgain = false
            }
        }
        .onChange(of: thread.id) { _, _ in
            photoLoadGeneration += 1
            pickedPhoto = nil
            preparingPhoto = false
            photoError = ""
        }
        .onChange(of: pickedPhoto) { _, item in
            guard let item else { return }
            loadPickedPhoto(item, for: thread.id)
        }
    }

    /// "Working · 12 min", or the state and how long ago it was written.
    private var status: String {
        let state = thread.isWorking ? "Working" : ChatFormat.state(thread.state)
        return [state, ChatFormat.since(thread.updatedAt)].filter { !$0.isEmpty }.joined(separator: " · ")
    }

    private var header: some View {
        HStack(alignment: .center, spacing: 10) {
            if let onBack {
                Button(action: onBack) {
                    Image(systemName: "chevron.left")
                        .font(.title3.weight(.semibold))
                        .foregroundStyle(Palette.paper)
                        .frame(minWidth: 44, minHeight: 44)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Chats")
            }
            HStack(alignment: .center, spacing: 14) {
                Avatar(agent: thread.agent, size: 42, working: thread.isWorking, surface: Palette.charcoal)
                VStack(alignment: .leading, spacing: 1) {
                    Text(verbatim: thread.agent.displayName)
                        .font(.headline.weight(.bold))
                        .foregroundStyle(Palette.paper)
                        .lineLimit(1)
                        .accessibilityLabel(Text(verbatim: thread.agent.name))
                    if !status.isEmpty {
                        Text(verbatim: status)
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(thread.isWorking ? Palette.lime : Palette.dim)
                            .lineLimit(1)
                    }
                }
            }
            .accessibilityElement(children: .combine)
            .accessibilityAddTraits(.isHeader)
            Spacer(minLength: 0)
            Button {
                showingAbout = true
            } label: {
                Image(systemName: "info.circle")
                    .font(.title3)
                    .foregroundStyle(Palette.paper)
                    .frame(minWidth: 44, minHeight: 44)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel(Text(verbatim: "About " + thread.agent.name))
        }
        .padding(.leading, onBack == nil ? 20 : 6)
        .padding(.trailing, 10 + clock.width)
        .padding(.top, clock.height > 0 ? 26 : 14)
        .padding(.bottom, clock.height > 0 ? 12 : 14)
        .background(HeaderBackground())
    }

    private var composer: some View {
        VStack(alignment: .leading, spacing: 6) {
            if model.requiresReconnect {
                Text("This phone's saved connection predates Direct Sync and is out of date. Connect again with a new code from your Mac.")
                    .font(.footnote)
                    .foregroundStyle(Palette.secondary)
                Button("Connect again") {
                    askingToConnectAgain = true
                }
                .buttonStyle(.plain)
                .font(.footnote.weight(.semibold))
                .underline()
                .foregroundStyle(Palette.ink)
                .frame(minHeight: 44)
                .contentShape(Rectangle())
                if !model.lastError.isEmpty && sendError != model.lastError {
                    Text(verbatim: model.lastError)
                        .font(.footnote)
                        .foregroundStyle(Palette.secondary)
                }
            } else if model.waitingForMac {
                Text("Waiting for your Mac. Messages will send when it is back.")
                    .font(.footnote)
                    .foregroundStyle(Palette.secondary)
            }
            if !sendError.isEmpty {
                Text(verbatim: "Not sent: " + sendError)
                    .font(.footnote)
                    .foregroundStyle(Palette.ink)
            }
            if !photoError.isEmpty {
                Text(verbatim: photoError)
                    .font(.footnote)
                    .foregroundStyle(Palette.ink)
            }
            if preparingPhoto {
                HStack(spacing: 10) {
                    ProgressView()
                        .tint(Palette.ink)
                        .accessibilityHidden(true)
                    Text("Preparing photo")
                        .font(.footnote.weight(.semibold))
                        .foregroundStyle(Palette.secondary)
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .background(Palette.card, in: RoundedRectangle(cornerRadius: 14, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 14, style: .continuous)
                        .stroke(Palette.hairline, lineWidth: 1)
                )
            } else if let photo = model.photoDrafts[thread.id] {
                HStack(spacing: 10) {
                    Image(uiImage: photo.preview)
                        .resizable()
                        .scaledToFill()
                        .frame(width: 52, height: 52)
                        .clipShape(RoundedRectangle(cornerRadius: 12, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: 12, style: .continuous)
                                .stroke(Palette.hairline, lineWidth: 1)
                        )
                        .accessibilityHidden(true)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(verbatim: photo.name)
                            .font(.footnote.weight(.semibold))
                            .foregroundStyle(Palette.ink)
                            .lineLimit(1)
                            .truncationMode(.middle)
                        Text(verbatim: ByteCountFormatter.string(
                            fromByteCount: Int64(photo.data.count), countStyle: .file
                        ))
                        .font(.caption)
                        .foregroundStyle(Palette.secondary)
                    }
                    Button {
                        model.photoDrafts[thread.id] = nil
                        photoError = ""
                    } label: {
                        Image(systemName: "xmark.circle.fill")
                            .font(.title3)
                            .foregroundStyle(Palette.secondary)
                            .frame(width: 44, height: 44)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .disabled(model.sending.contains(thread.id))
                    .accessibilityLabel("Remove photo")
                }
                .padding(.leading, 8)
                .padding(.vertical, 6)
                .padding(.trailing, 2)
                .background(Palette.card, in: RoundedRectangle(cornerRadius: 16, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 16, style: .continuous)
                        .stroke(Palette.hairline, lineWidth: 1)
                )
            }
            HStack(alignment: .bottom, spacing: 10) {
                PhotosPicker(selection: $pickedPhoto, matching: .images) {
                    Image(systemName: "photo.on.rectangle.angled")
                        .font(.body.weight(.semibold))
                        .foregroundStyle(Palette.ink)
                        .frame(width: 46, height: 46)
                        .background(Palette.card, in: Circle())
                        .overlay(
                            Circle()
                                .stroke(Palette.hairline, lineWidth: 1)
                        )
                        .contentShape(Circle())
                }
                .buttonStyle(.plain)
                .disabled(model.sending.contains(thread.id) || preparingPhoto)
                .opacity(model.sending.contains(thread.id) || preparingPhoto ? 0.45 : 1)
                .accessibilityLabel("Add photo")
                TextField(
                    String("Message " + thread.agent.name),
                    text: $draft,
                    prompt: Text(verbatim: "Message " + thread.agent.name).foregroundStyle(Palette.secondary),
                    axis: .vertical
                )
                .lineLimit(1...5)
                .font(.subheadline)
                .foregroundStyle(Palette.ink)
                .tint(Palette.ink)
                .padding(.horizontal, 18)
                .padding(.vertical, 10)
                .frame(minHeight: 46)
                .background(Palette.card, in: RoundedRectangle(cornerRadius: 23, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 23, style: .continuous)
                        .stroke(Palette.hairline, lineWidth: 1)
                )
                Button(action: send) {
                    Image(systemName: "arrow.up")
                        .font(.body.weight(.bold))
                        .foregroundStyle(Palette.onLime)
                        .frame(width: 46, height: 46)
                        .background(Palette.lime, in: Circle())
                }
                .buttonStyle(.plain)
                .disabled(!canSend)
                .opacity(canSend ? 1 : 0.45)
                .accessibilityLabel("Send")
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
        .background(Palette.canvas, ignoresSafeAreaEdges: .bottom)
    }

    private var newMessagesMarker: some View {
        HStack(spacing: 10) {
            Rectangle()
                .fill(Palette.hairline)
                .frame(height: 1)
            Text("NEW MESSAGES")
                .font(.caption2.weight(.heavy))
                .tracking(0.8)
                .foregroundStyle(Palette.secondary)
                .fixedSize()
            Rectangle()
                .fill(Palette.hairline)
                .frame(height: 1)
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("New messages start here")
    }

    private func jumpToLatestButton(_ proxy: ScrollViewProxy) -> some View {
        Button {
            scrollToEnd(proxy, animated: true, kind: .jump)
        } label: {
            HStack(spacing: 7) {
                Image(systemName: "arrow.down")
                    .accessibilityHidden(true)
                Text(verbatim: "\(unseenMessageIDs.count) new")
            }
            .font(.subheadline.weight(.bold))
            .foregroundStyle(Palette.paper)
            .padding(.horizontal, 16)
            .frame(minHeight: 44)
            .background(Palette.charcoal, in: Capsule())
            .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .accessibilityLabel("Jump to latest")
        .accessibilityValue(newMessageCountDescription)
    }

    private var newMessageCountDescription: String {
        let count = unseenMessageIDs.count
        return count == 1 ? "1 new message" : "\(count) new messages"
    }

    private func messagesChanged(from oldIDs: [String], to newIDs: [String], proxy: ScrollViewProxy) {
        let currentIDs = Set(newIDs)
        unseenMessageIDs.removeAll { !currentIDs.contains($0) }

        let oldIDs = Set(oldIDs)
        let addedIDs = newIDs.filter { !oldIDs.contains($0) }
        let unseenIDs = Set(unseenMessageIDs)
        unseenMessageIDs = newIDs.filter { unseenIDs.contains($0) }
        guard !addedIDs.isEmpty else { return }

        if atEnd {
            scrollToEnd(proxy, animated: true, kind: .follow)
        } else {
            let unseenIDs = Set(unseenMessageIDs).union(addedIDs)
            unseenMessageIDs = newIDs.filter { unseenIDs.contains($0) }
        }
    }

    private func scrollToEnd(_ proxy: ScrollViewProxy, animated: Bool, kind: ProgrammaticScroll) {
        programmaticScroll = kind
        if animated && !reduceMotion {
            withAnimation {
                proxy.scrollTo(Self.bottomID, anchor: .bottom)
            }
        } else {
            proxy.scrollTo(Self.bottomID, anchor: .bottom)
        }
    }

    private func reachedLatestEdge(_ place: Place) {
        guard conversationVisible, place.conversationVisible,
              place.isEnd, let loadGeneration = place.loadGeneration else { return }
        atEnd = true
        guard model.markConversationShown(
            thread.id,
            loadGeneration: loadGeneration,
            displayedMessageIDs: place.messageIDs
        ) else { return }
        unseenMessageIDs = []
    }

    private func send() {
        let agentID = thread.id
        photoError = ""
        Task { await model.send(to: agentID) }
    }

    private func loadPickedPhoto(_ item: PhotosPickerItem, for agentID: String) {
        photoLoadGeneration += 1
        let generation = photoLoadGeneration
        pickedPhoto = nil
        preparingPhoto = true
        photoError = ""
        Task {
            let rawData = try? await item.loadTransferable(type: Data.self)
            let prepared: DraftPhoto?
            if let rawData, !rawData.isEmpty {
                prepared = await Task.detached(priority: .userInitiated) {
                    DraftPhoto.prepare(from: rawData)
                }.value
            } else {
                prepared = nil
            }
            guard thread.id == agentID, photoLoadGeneration == generation else { return }
            preparingPhoto = false
            if let prepared {
                model.photoDrafts[agentID] = prepared
                model.clearSendError(for: agentID)
            } else {
                photoError = "Could not load that photo. Try another image."
            }
        }
    }
}

private struct MessageBubble: View {
    let message: ChatMessage
    let delivered: Bool
    let skipped: Bool
    /// The files the message names.
    let files: [ChatFileEntry]
    let indexedFileIDs: Set<String>
    let viewerClosed: Bool
    let openFile: (ChatFileEntry) -> Void

    private var mine: Bool { !message.fromAgent }

    private var displayBody: String {
        FileIndex.cleanedMessageBody(message.body, files: files)
    }

    private var caption: String {
        let time = message.date.map(ChatFormat.clock) ?? message.sentAt
        if skipped {
            return time + " · Not delivered"
        }
        return delivered ? time + " · Delivered" : time
    }

    /// Round corners, except the one that points at the writer.
    private var shape: UnevenRoundedRectangle {
        UnevenRoundedRectangle(
            topLeadingRadius: 20,
            bottomLeadingRadius: mine ? 20 : 6,
            bottomTrailingRadius: mine ? 6 : 20,
            topTrailingRadius: 20,
            style: .continuous
        )
    }

    var body: some View {
        VStack(alignment: mine ? .trailing : .leading, spacing: 4) {
            if !displayBody.isEmpty || files.isEmpty {
                Group {
                    if mine {
                        Text(verbatim: displayBody)
                    } else {
                        Text(ChatFormat.markdown(displayBody))
                    }
                }
                .font(.subheadline)
                .foregroundStyle(mine ? Palette.paper : Palette.ink)
                .textSelection(.enabled)
                .padding(.horizontal, 14)
                .padding(.vertical, 11)
                .background(mine ? Palette.charcoal2 : Palette.card, in: shape)
                .overlay(shape.stroke(Palette.hairline, lineWidth: 1))
            }
            ForEach(files) { entry in
                if entry.kind == .image {
                    InlinePhotoView(
                        entry: entry,
                        indexed: indexedFileIDs.contains(entry.id),
                        viewerClosed: viewerClosed,
                        open: { openFile(entry) }
                    )
                } else {
                    FileChip(entry: entry) { openFile(entry) }
                }
            }
            Text(verbatim: caption)
                .font(.caption2)
                .foregroundStyle(Palette.secondary)
                .padding(.horizontal, 6)
        }
        // A line stays easy to read on a wide screen.
        .frame(maxWidth: 560, alignment: mine ? .trailing : .leading)
        .padding(mine ? .leading : .trailing, 52)
        .frame(maxWidth: .infinity, alignment: mine ? .trailing : .leading)
    }
}

/// An inline preview for an image file named in a conversation message, falling back to a
/// file chip until the image is cached or downloaded.
private struct InlinePhotoView: View {
    @EnvironmentObject private var model: AppModel
    let entry: ChatFileEntry
    let indexed: Bool
    let viewerClosed: Bool
    let open: () -> Void
    @State private var image: UIImage?

    private var loadKey: String {
        let retryTick = image == nil ? model.syncRevision : 0
        return "\(entry.id):\(indexed ? 1 : 0):\(viewerClosed ? 1 : 0):\(retryTick)"
    }

    var body: some View {
        Group {
            if let image {
                Button(action: open) {
                    Image(uiImage: image)
                        .resizable()
                        .scaledToFit()
                        .frame(maxWidth: 280, maxHeight: 240)
                        .clipShape(RoundedRectangle(cornerRadius: 16, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: 16, style: .continuous)
                                .stroke(Palette.hairline, lineWidth: 1)
                        )
                        .contentShape(RoundedRectangle(cornerRadius: 16, style: .continuous))
                }
                .buttonStyle(.plain)
                .accessibilityLabel(Text(verbatim: "Photo, " + entry.name))
                .accessibilityHint("Opens full screen")
            } else {
                FileChip(entry: entry, open: open)
            }
        }
        .task(id: loadKey) {
            guard image == nil else { return }
            let url: URL?
            if let cached = FileCache.cached(entry) {
                url = cached
            } else {
                url = try? await model.fileURL(for: entry)
            }
            guard let url, !Task.isCancelled else { return }
            let decoded = await Task.detached(priority: .userInitiated) {
                Self.decodeThumbnail(at: url, maxPixelSize: 960)
            }.value
            guard !Task.isCancelled, let decoded else { return }
            image = decoded
        }
    }

    nonisolated private static func decodeThumbnail(at url: URL, maxPixelSize: Int) -> UIImage? {
        if let source = CGImageSourceCreateWithURL(url as CFURL, nil) {
            let options: [CFString: Any] = [
                kCGImageSourceCreateThumbnailFromImageAlways: true,
                kCGImageSourceShouldCacheImmediately: true,
                kCGImageSourceCreateThumbnailWithTransform: true,
                kCGImageSourceThumbnailMaxPixelSize: maxPixelSize,
            ]
            if let cgImage = CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary) {
                return UIImage(cgImage: cgImage)
            }
        }
        return UIImage(contentsOfFile: url.path)
    }
}

/// What the agent says it is doing now, at the end of the conversation.
private struct NowCard: View {
    let thread: AgentThread

    private var caption: String {
        ["NOW", ChatFormat.nowTime(thread.updatedAt).uppercased()]
            .filter { !$0.isEmpty }
            .joined(separator: " · ")
    }

    var body: some View {
        HStack(alignment: .center, spacing: 12) {
            VStack(alignment: .leading, spacing: 3) {
                Text(verbatim: caption)
                    .font(.caption2.weight(.heavy))
                    .tracking(0.8)
                    .foregroundStyle(Palette.secondary)
                if !thread.headline.isEmpty && thread.headline != thread.summary {
                    Text(verbatim: thread.headline)
                        .font(.footnote.weight(.semibold))
                        .foregroundStyle(Palette.ink)
                }
                if !thread.summary.isEmpty {
                    Text(verbatim: thread.summary)
                        .font(.footnote)
                        .foregroundStyle(Palette.ink)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            if thread.isWorking {
                HStack(spacing: 4) {
                    ForEach([Palette.ink, Palette.secondary, Palette.hairline], id: \.self) { color in
                        Circle()
                            .fill(color)
                            .frame(width: 7, height: 7)
                    }
                }
                .accessibilityHidden(true)
            }
        }
        .padding(.vertical, 12)
        .padding(.leading, 19)
        .padding(.trailing, 14)
        .background(Palette.card)
        .overlay(alignment: .leading) {
            Palette.lime.frame(width: 5)
        }
        .clipShape(RoundedRectangle(cornerRadius: 18, style: .continuous))
        .accessibilityElement(children: .combine)
    }
}

/// Shown for a working agent that has written no summary.
private struct WorkingBubble: View {
    var body: some View {
        HStack(spacing: 8) {
            HStack(spacing: 4) {
                ForEach(0..<3, id: \.self) { _ in
                    Circle()
                        .fill(Palette.secondary)
                        .frame(width: 6, height: 6)
                }
            }
            .accessibilityHidden(true)
            Text("Working")
                .font(.subheadline)
                .foregroundStyle(Palette.secondary)
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
        .background(
            Palette.card,
            in: UnevenRoundedRectangle(
                topLeadingRadius: 20,
                bottomLeadingRadius: 6,
                bottomTrailingRadius: 20,
                topTrailingRadius: 20,
                style: .continuous
            )
        )
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

struct AboutAgentView: View {
    @Environment(\.dismiss) private var dismiss
    let thread: AgentThread
    @State private var showingFiles = false

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(spacing: 16) {
                    Avatar(agent: thread.agent, size: 96)
                        .padding(.top, 16)
                    Text(verbatim: thread.agent.name)
                        .font(.title2.weight(.bold))
                        .foregroundStyle(Palette.ink)
                        .multilineTextAlignment(.center)
                    if thread.agent.displayName != thread.agent.name {
                        Text(verbatim: thread.agent.displayName)
                            .font(.callout)
                            .foregroundStyle(Palette.secondary)
                            .multilineTextAlignment(.center)
                    }
                    VStack(spacing: 0) {
                        row("State", thread.state.isEmpty ? "Unknown" : ChatFormat.state(thread.state))
                        Rectangle()
                            .fill(Palette.hairline)
                            .frame(height: 1)
                        row("Updated", ChatFormat.dateAndTime(thread.updatedAt))
                    }
                    .background(Palette.card, in: RoundedRectangle(cornerRadius: 14, style: .continuous))
                    if !thread.summary.isEmpty {
                        VStack(alignment: .leading, spacing: 6) {
                            Text("Now")
                                .font(.footnote.weight(.semibold))
                                .foregroundStyle(Palette.secondary)
                            Text(verbatim: thread.summary)
                                .font(.callout)
                                .foregroundStyle(Palette.ink)
                                .textSelection(.enabled)
                        }
                        .padding(14)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(Palette.card, in: RoundedRectangle(cornerRadius: 14, style: .continuous))
                    }
                    filesButton
                    if let timing = ConnectTiming.last {
                        Text(verbatim: "This phone connected in " + timing)
                            .font(.footnote.monospacedDigit())
                            .foregroundStyle(Palette.secondary)
                            .multilineTextAlignment(.center)
                    }
                }
                .padding(.horizontal, 16)
                .padding(.bottom, 24)
            }
            .background(Palette.canvas)
            .navigationTitle("About")
            .navigationBarTitleDisplayMode(.inline)
            .toolbarBackground(Palette.paper, for: .navigationBar)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") { dismiss() }
                }
            }
        }
        .tint(Palette.lime)
        .preferredColorScheme(.dark)
        .fullScreenCover(isPresented: $showingFiles) {
            FilesView(agentID: thread.id)
        }
    }

    private var filesButton: some View {
        Button {
            showingFiles = true
        } label: {
            HStack(spacing: 12) {
                Image(systemName: "folder")
                    .accessibilityHidden(true)
                Text(verbatim: "Files from " + thread.agent.displayName)
                    .multilineTextAlignment(.leading)
                Spacer(minLength: 8)
                Image(systemName: "chevron.right")
                    .font(.footnote.weight(.semibold))
                    .foregroundStyle(Palette.secondary)
                    .accessibilityHidden(true)
            }
            .font(.callout.weight(.semibold))
            .foregroundStyle(Palette.ink)
            .padding(.horizontal, 14)
            .padding(.vertical, 12)
            .frame(minHeight: 44)
            .background(Palette.card, in: RoundedRectangle(cornerRadius: 14, style: .continuous))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }

    private func row(_ label: String, _ value: String) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 12) {
            Text(verbatim: label)
                .font(.callout)
                .foregroundStyle(Palette.secondary)
            Spacer(minLength: 12)
            Text(verbatim: value)
                .font(.callout)
                .foregroundStyle(Palette.ink)
                .multilineTextAlignment(.trailing)
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 12)
    }
}
