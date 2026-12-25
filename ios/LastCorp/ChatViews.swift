import SwiftUI

/// The app's colors. Lime is only ever a fill, with ink on top.
enum Palette {
    static let paper = Color(hex: 0xF1F2EF)
    static let ink = Color(hex: 0x181B19)
    static let secondary = Color(hex: 0x586253)
    static let hairline = Color(hex: 0xCFD2CC)
    static let card = Color(hex: 0xFFFFFF)
    static let lime = Color(hex: 0xD3FF68)
    static let selected = Color(hex: 0xE2E5DF)

    private static let avatars: [Color] = [
        Color(hex: 0xD3FF68), Color(hex: 0x28DFC5), Color(hex: 0xE8B96B), Color(hex: 0xB58BF0),
        Color(hex: 0x98CDE8), Color(hex: 0xED49C5), Color(hex: 0xE77578),
    ]

    /// The same agent id always gets the same fill.
    static func avatar(_ id: String) -> Color {
        var hash: UInt32 = 5381
        for byte in id.utf8 {
            hash = hash &* 33 &+ UInt32(byte)
        }
        return avatars[Int(hash % UInt32(avatars.count))]
    }
}

extension Color {
    init(hex: UInt32) {
        self.init(
            red: Double((hex >> 16) & 0xFF) / 255,
            green: Double((hex >> 8) & 0xFF) / 255,
            blue: Double(hex & 0xFF) / 255
        )
    }
}

enum ChatFormat {
    static func clock(_ date: Date) -> String {
        date.formatted(date: .omitted, time: .shortened)
    }

    /// A time today, "Yesterday", or a short date.
    static func listTime(_ date: Date) -> String {
        let calendar = Calendar.current
        if calendar.isDateInToday(date) { return clock(date) }
        if calendar.isDateInYesterday(date) { return "Yesterday" }
        return date.formatted(date: .abbreviated, time: .omitted)
    }

    static func day(_ date: Date) -> String {
        let calendar = Calendar.current
        if calendar.isDateInToday(date) { return "Today" }
        if calendar.isDateInYesterday(date) { return "Yesterday" }
        return date.formatted(date: .long, time: .omitted)
    }

    static func dateAndTime(_ text: String) -> String {
        guard let date = ChatTime.parse(text) else { return text.isEmpty ? "Unknown" : text }
        return date.formatted(date: .abbreviated, time: .shortened)
    }

    static func state(_ state: String) -> String {
        guard let first = state.first else { return "" }
        return String(first).uppercased() + state.dropFirst()
    }

    /// "<State> · <first line of the summary>".
    static func subtitle(_ thread: AgentThread) -> String {
        let line = thread.summary
            .split(whereSeparator: { $0.isNewline })
            .first
            .map { $0.trimmingCharacters(in: .whitespaces) } ?? ""
        return [state(thread.state), line].filter { !$0.isEmpty }.joined(separator: " · ")
    }

    static func initials(_ agent: ChatAgent) -> String {
        let words = agent.name.split(whereSeparator: { !$0.isLetter && !$0.isNumber })
        var letters = ""
        if words.count >= 2 {
            letters = String(words[0].prefix(1)) + String(words[1].prefix(1))
        } else if let word = words.first {
            letters = String(word.prefix(2))
        } else {
            letters = String(agent.id.prefix(2))
        }
        return letters.uppercased()
    }
}

struct Avatar: View {
    let agent: ChatAgent
    let size: CGFloat

    var body: some View {
        Circle()
            .fill(Palette.avatar(agent.id))
            .frame(width: size, height: size)
            .overlay(
                Text(verbatim: ChatFormat.initials(agent))
                    .font(.system(size: size * 0.38, weight: .semibold))
                    .foregroundStyle(Palette.ink)
            )
            .accessibilityHidden(true)
    }
}

enum ChatFilter: String, CaseIterable, Identifiable {
    case all = "All"
    case needsYou = "Needs you"
    case working = "Working"

    var id: String { rawValue }
}

/// The chat list, with the open conversation beside it on a wide screen.
struct ChatsView: View {
    @EnvironmentObject private var model: AppModel
    @Environment(\.horizontalSizeClass) private var sizeClass
    @State private var selection: String?
    @State private var filter = ChatFilter.all
    @State private var composing = false

    var body: some View {
        NavigationSplitView {
            sidebar
        } detail: {
            detail
        }
        .task {
            // Sync while the chats are on screen.
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: 15_000_000_000)
                await model.refresh()
            }
        }
    }

    private var rows: [AgentThread] {
        let kept = model.chat.threads.filter { thread in
            switch filter {
            case .all:
                return true
            case .needsYou:
                return model.unread(thread) > 0
            case .working:
                return thread.isWorking
            }
        }
        return kept.sorted { left, right in
            switch (left.newestDate, right.newestDate) {
            case let (leftDate?, rightDate?):
                if leftDate != rightDate { return leftDate > rightDate }
            case (_?, nil):
                return true
            case (nil, _?):
                return false
            default:
                break
            }
            return left.agent.name.localizedCaseInsensitiveCompare(right.agent.name) == .orderedAscending
        }
    }

    private var emptyText: String {
        if model.chat.threads.isEmpty {
            return "No conversations yet. The Mac has not shared any."
        }
        return rows.isEmpty ? "No conversations match this filter." : ""
    }

    /// The title and the compose button. Drawn here, not by the navigation bar, so the title
    /// is the same on a phone and in the sidebar of a wide screen.
    private var header: some View {
        HStack(alignment: .center) {
            Text("Chats")
                .font(.largeTitle.weight(.bold))
                .foregroundStyle(Palette.ink)
                .accessibilityAddTraits(.isHeader)
            Spacer()
            Button {
                composing = true
            } label: {
                Image(systemName: "square.and.pencil")
                    .font(.title3)
                    .foregroundStyle(Palette.ink)
                    .frame(minWidth: 44, minHeight: 44)
            }
            .accessibilityLabel("New message")
        }
        .padding(.horizontal, 16)
        .padding(.top, 4)
    }

    private var sidebar: some View {
        List(selection: $selection) {
            ForEach(rows) { thread in
                ChatRow(thread: thread, unread: model.unread(thread))
                    .tag(thread.id)
                    .listRowInsets(EdgeInsets(top: 10, leading: 16, bottom: 10, trailing: 16))
                    .listRowSeparatorTint(Palette.hairline)
                    .listRowBackground(
                        selection == thread.id && sizeClass == .regular ? Palette.selected : Palette.paper
                    )
            }
        }
        .listStyle(.plain)
        .scrollContentBackground(.hidden)
        .background(Palette.paper)
        .overlay {
            if !emptyText.isEmpty {
                Text(emptyText)
                    .font(.callout)
                    .foregroundStyle(Palette.secondary)
                    .multilineTextAlignment(.center)
                    .padding(32)
            }
        }
        .safeAreaInset(edge: .top, spacing: 0) {
            VStack(spacing: 0) {
                header
                filterBar
            }
            .background(Palette.paper)
        }
        .refreshable { await model.refresh(force: true) }
        .navigationTitle("Chats")
        .toolbar(.hidden, for: .navigationBar)
        .sheet(isPresented: $composing) {
            AgentPicker { agentID in
                selection = agentID
            }
        }
    }

    private var filterBar: some View {
        VStack(alignment: .leading, spacing: 0) {
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 8) {
                    ForEach(ChatFilter.allCases) { item in
                        FilterPill(title: item.rawValue, selected: filter == item) {
                            filter = item
                        }
                    }
                }
                .padding(.horizontal, 16)
            }
            if !model.lastError.isEmpty {
                Text(verbatim: model.lastError)
                    .font(.footnote)
                    .foregroundStyle(Palette.secondary)
                    .padding(.horizontal, 16)
                    .padding(.bottom, 6)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Palette.paper)
    }

    @ViewBuilder
    private var detail: some View {
        if let selection, let thread = model.chat.thread(selection) {
            ConversationView(thread: thread)
                .id(thread.id)
        } else {
            Text("Select a conversation")
                .font(.callout)
                .foregroundStyle(Palette.secondary)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .background(Palette.paper)
        }
    }
}

private struct FilterPill: View {
    let title: String
    let selected: Bool
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            Text(verbatim: title)
                .font(.subheadline.weight(.medium))
                .foregroundStyle(selected ? Palette.paper : Palette.ink)
                .padding(.horizontal, 14)
                .padding(.vertical, 7)
                .background(selected ? Palette.ink : Palette.card, in: Capsule())
                .overlay(Capsule().stroke(selected ? Palette.ink : Palette.hairline, lineWidth: 1))
                .frame(minHeight: 44)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(selected ? .isSelected : [])
    }
}

private struct ChatRow: View {
    let thread: AgentThread
    let unread: Int

    var body: some View {
        HStack(alignment: .top, spacing: 12) {
            Avatar(agent: thread.agent, size: 48)
            VStack(alignment: .leading, spacing: 3) {
                HStack(alignment: .firstTextBaseline, spacing: 8) {
                    Text(verbatim: thread.agent.name)
                        .font(.body.weight(.semibold))
                        .foregroundStyle(Palette.ink)
                        .lineLimit(1)
                    Spacer(minLength: 8)
                    if let date = thread.newestDate {
                        Text(verbatim: ChatFormat.listTime(date))
                            .font(.footnote)
                            .foregroundStyle(Palette.secondary)
                            .lineLimit(1)
                    }
                }
                HStack(alignment: .top, spacing: 8) {
                    VStack(alignment: .leading, spacing: 2) {
                        if let preview = thread.newest?.lastPreview, !preview.isEmpty {
                            Text(verbatim: preview)
                                .font(.subheadline)
                                .foregroundStyle(Palette.secondary)
                                .lineLimit(2)
                        }
                        // What the agent is doing, whether or not the owner ever wrote to it.
                        if !ChatFormat.subtitle(thread).isEmpty {
                            Text(verbatim: ChatFormat.subtitle(thread))
                                .font(.footnote)
                                .foregroundStyle(Palette.secondary)
                                .lineLimit(2)
                        }
                    }
                    Spacer(minLength: 8)
                    if unread > 0 {
                        Text(verbatim: String(unread))
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(Palette.ink)
                            .padding(.horizontal, 7)
                            .padding(.vertical, 3)
                            .frame(minWidth: 24)
                            .background(Palette.lime, in: Capsule())
                            .accessibilityLabel(Text(verbatim: String(unread) + " unread"))
                    }
                }
            }
        }
        .frame(minHeight: 48)
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isButton)
    }
}

/// Every agent of the roster, to start or open a conversation.
private struct AgentPicker: View {
    @EnvironmentObject private var model: AppModel
    @Environment(\.dismiss) private var dismiss
    let pick: (String) -> Void

    private var agents: [ChatAgent] {
        model.chat.threads.map(\.agent).sorted {
            $0.name.localizedCaseInsensitiveCompare($1.name) == .orderedAscending
        }
    }

    var body: some View {
        NavigationStack {
            List {
                ForEach(agents) { agent in
                    Button {
                        pick(agent.id)
                        dismiss()
                    } label: {
                        HStack(spacing: 12) {
                            Avatar(agent: agent, size: 36)
                            Text(verbatim: agent.name)
                                .font(.body)
                                .foregroundStyle(Palette.ink)
                            Spacer(minLength: 0)
                        }
                        .frame(minHeight: 44)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .listRowBackground(Palette.paper)
                    .listRowSeparatorTint(Palette.hairline)
                }
            }
            .listStyle(.plain)
            .scrollContentBackground(.hidden)
            .background(Palette.paper)
            .overlay {
                if agents.isEmpty {
                    Text("No conversations yet. The Mac has not shared any.")
                        .font(.callout)
                        .foregroundStyle(Palette.secondary)
                        .multilineTextAlignment(.center)
                        .padding(32)
                }
            }
            .navigationTitle("New message")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                }
            }
        }
        .tint(Palette.ink)
        .preferredColorScheme(.light)
    }
}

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
    @EnvironmentObject private var model: AppModel
    let thread: AgentThread
    @State private var draft = ""
    @State private var sending = false
    @State private var sendError = ""
    @State private var showingAbout = false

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

    private var canSend: Bool {
        !sending && !draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    var body: some View {
        ScrollViewReader { proxy in
            ScrollView {
                VStack(spacing: 8) {
                    ForEach(entries) { entry in
                        switch entry {
                        case .day(let label, _):
                            Text(verbatim: label)
                                .font(.caption.weight(.medium))
                                .foregroundStyle(Palette.secondary)
                                .padding(.vertical, 6)
                                .frame(maxWidth: .infinity)
                        case .message(let message):
                            MessageBubble(
                                message: message,
                                delivered: model.delivered(message, in: thread)
                            )
                        }
                    }
                    if !thread.summary.isEmpty {
                        NowCard(thread: thread)
                    }
                    if thread.isWorking {
                        WorkingBubble()
                    }
                    Color.clear
                        .frame(height: 1)
                        .id(Self.bottomID)
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
            }
            .defaultScrollAnchor(.bottom)
            .onAppear {
                proxy.scrollTo(Self.bottomID, anchor: .bottom)
            }
            .onChange(of: messages.last?.id) { _, _ in
                withAnimation {
                    proxy.scrollTo(Self.bottomID, anchor: .bottom)
                }
            }
            .onChange(of: thread.isWorking) { _, _ in
                withAnimation {
                    proxy.scrollTo(Self.bottomID, anchor: .bottom)
                }
            }
        }
        .background(Palette.paper)
        .safeAreaInset(edge: .bottom, spacing: 0) {
            composer
        }
        .navigationBarTitleDisplayMode(.inline)
        .toolbarBackground(Palette.paper, for: .navigationBar)
        .toolbar {
            ToolbarItem(placement: .principal) {
                HStack(spacing: 8) {
                    Avatar(agent: thread.agent, size: 30)
                    VStack(alignment: .leading, spacing: 0) {
                        Text(verbatim: thread.agent.name)
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(Palette.ink)
                            .lineLimit(1)
                        if !ChatFormat.subtitle(thread).isEmpty {
                            Text(verbatim: ChatFormat.subtitle(thread))
                                .font(.caption)
                                .foregroundStyle(Palette.secondary)
                                .lineLimit(1)
                        }
                    }
                }
                .accessibilityElement(children: .combine)
            }
            ToolbarItem(placement: .topBarTrailing) {
                Button {
                    showingAbout = true
                } label: {
                    Image(systemName: "info.circle")
                        .frame(minWidth: 44, minHeight: 44)
                }
                .accessibilityLabel(Text(verbatim: "About " + thread.agent.name))
            }
        }
        .sheet(isPresented: $showingAbout) {
            AboutAgentView(thread: thread)
        }
        .task(id: thread.id) {
            await model.openConversation(thread.id)
        }
        .onDisappear {
            model.closeConversation(thread.id)
        }
    }

    private var composer: some View {
        VStack(alignment: .leading, spacing: 6) {
            if !sendError.isEmpty {
                Text(verbatim: "Not sent: " + sendError)
                    .font(.footnote)
                    .foregroundStyle(Palette.ink)
            }
            HStack(alignment: .bottom, spacing: 8) {
                TextField(String("Message " + thread.agent.name), text: $draft, axis: .vertical)
                    .lineLimit(1...5)
                    .font(.body)
                    .foregroundStyle(Palette.ink)
                    .padding(.horizontal, 14)
                    .padding(.vertical, 10)
                    .background(Palette.card, in: RoundedRectangle(cornerRadius: 22, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: 22, style: .continuous)
                            .stroke(Palette.hairline, lineWidth: 1)
                    )
                Button(action: send) {
                    Image(systemName: "arrow.up")
                        .font(.body.weight(.semibold))
                        .foregroundStyle(Palette.ink)
                        .frame(width: 44, height: 44)
                        .background(Palette.lime, in: Circle())
                }
                .buttonStyle(.plain)
                .disabled(!canSend)
                .opacity(canSend ? 1 : 0.45)
                .accessibilityLabel("Send")
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .background(Palette.paper)
    }

    private func send() {
        let text = draft
        sending = true
        sendError = ""
        Task {
            if let problem = await model.send(to: thread.id, body: text) {
                sendError = problem
            } else if draft == text {
                draft = ""
            }
            sending = false
        }
    }
}

private struct MessageBubble: View {
    let message: ChatMessage
    let delivered: Bool

    private var mine: Bool { !message.fromAgent }

    private var caption: String {
        let time = message.date.map(ChatFormat.clock) ?? message.sentAt
        return delivered ? time + " · Delivered" : time
    }

    var body: some View {
        VStack(alignment: mine ? .trailing : .leading, spacing: 3) {
            Text(verbatim: message.body)
                .font(.body)
                .foregroundStyle(mine ? Palette.paper : Palette.ink)
                .textSelection(.enabled)
                .padding(.horizontal, 14)
                .padding(.vertical, 9)
                .background(
                    mine ? Palette.ink : Palette.card,
                    in: RoundedRectangle(cornerRadius: 18, style: .continuous)
                )
            Text(verbatim: caption)
                .font(.caption2)
                .foregroundStyle(Palette.secondary)
        }
        .frame(maxWidth: .infinity, alignment: mine ? .trailing : .leading)
        .padding(mine ? .leading : .trailing, 44)
    }
}

/// What the agent says it is doing now, at the end of the conversation.
private struct NowCard: View {
    let thread: AgentThread

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(verbatim: [ChatFormat.state(thread.state), ChatFormat.dateAndTime(thread.updatedAt)]
                .filter { !$0.isEmpty }
                .joined(separator: " · "))
                .font(.caption.weight(.semibold))
                .foregroundStyle(Palette.secondary)
            Text(verbatim: thread.summary)
                .font(.footnote)
                .foregroundStyle(Palette.ink)
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .overlay(
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .stroke(Palette.hairline, lineWidth: 1)
        )
        .padding(.vertical, 4)
        .accessibilityElement(children: .combine)
    }
}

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
        .background(Palette.card, in: RoundedRectangle(cornerRadius: 18, style: .continuous))
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

struct AboutAgentView: View {
    @Environment(\.dismiss) private var dismiss
    let thread: AgentThread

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
                }
                .padding(.horizontal, 16)
                .padding(.bottom, 24)
            }
            .background(Palette.paper)
            .navigationTitle("About")
            .navigationBarTitleDisplayMode(.inline)
            .toolbarBackground(Palette.paper, for: .navigationBar)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") { dismiss() }
                }
            }
        }
        .tint(Palette.ink)
        .preferredColorScheme(.light)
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
