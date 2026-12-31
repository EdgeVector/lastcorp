import SwiftUI

private enum EmployeeTab: String, CaseIterable, Identifiable {
    case chat = "Chat"
    case board = "Board"

    var id: String { rawValue }
}

private struct ChatTarget: Hashable {
    let agentID: String?
    let tab: EmployeeTab
}

enum ChatFilter: String, CaseIterable, Identifiable {
    case all = "All"
    case needsYou = "Needs you"
    case working = "Working"

    var id: String { rawValue }
}

/// The chat list and the open conversation. The system's split view shows both side by side
/// where there is room, and one of them where there is not. It also keeps the columns clear
/// of the fold of a phone that opens. One split view serves every size, so a conversation,
/// a sheet or a file that is open stays open when the phone is folded or opened.
struct ChatsView: View {
    @EnvironmentObject private var model: AppModel
    @Environment(\.horizontalSizeClass) private var sizeClass
    @Environment(\.verticalSizeClass) private var heightClass
    @State private var selection: String?
    @State private var employeeTab: EmployeeTab = .chat
    @AppStorage("employeeLastTab") private var rememberedTab = EmployeeTab.chat.rawValue
    /// The conversation opened last. A narrow screen keeps it drawn while it slides away.
    @State private var lastOpen: String?
    @State private var filter = ChatFilter.all
    @State private var composing = false
    /// Whether the list is shown where it opens and closes.
    @State private var listShown = true
    /// The window is taller than it is wide, so there is little room for a list beside a conversation.
    @State private var isTall = false
    /// The corner the clock takes, where the rest of the top is free. Zero anywhere else.
    @State private var clock = CGSize.zero
    @State private var reportHostID = UUID()
    @State private var showingFiles = false
    @State private var askingToConnectAgain = false
    @State private var connectingAgain = false

    var body: some View {
        NavigationSplitView(columnVisibility: columns, preferredCompactColumn: narrowColumn) {
            sidebar
                .reportEntry(screen: "Chats", hostID: reportHostID)
                .toolbar(.hidden, for: .navigationBar)
                .toolbar(removing: .sidebarToggle)
                .navigationSplitViewColumnWidth(min: 280, ideal: 360, max: 520)
        } detail: {
            detail
                .reportEntry(screen: reportDetailScreen, hostID: reportHostID)
                .toolbar(.hidden, for: .navigationBar)
        }
        .navigationSplitViewStyle(.balanced)
        .reportHost(id: reportHostID)
        .onGeometryChange(for: Bool.self) { $0.size.height > $0.size.width } action: { isTall = $0 }
        .onGeometryChange(for: CGSize.self) { ClockCorner.size(in: $0) } action: { clock = $0 }
        // The window prefers dark for a light status bar; the views themselves stay light.
        .environment(\.colorScheme, .light)
        .sheet(isPresented: $composing) {
            AgentPicker { agentID in
                selectAgent(agentID)
            }
            .reportEntry(screen: "Choose an agent", fromModal: true)
        }
        .fullScreenCover(isPresented: $showingFiles) {
            FilesView()
        }
        .onChange(of: selection) { old, new in
            if let old {
                model.closeConversation(old)
                model.closeBoard(old)
            }
            if let new {
                lastOpen = new
                listShown = false
            }
        }
        .onChange(of: employeeTab) { _, tab in
            guard let agentID = selection else { return }
            if tab == .board { model.closeConversation(agentID) }
            else { model.closeBoard(agentID) }
        }
        .task(id: ChatTarget(agentID: selection, tab: employeeTab)) {
            guard let agentID = selection else { return }
            if employeeTab == .chat { await model.openConversation(agentID) }
            else { await model.openBoard(agentID) }
        }
        .connectAgainQuestion(isPresented: $askingToConnectAgain) {
            connectingAgain = true
            Task {
                await model.connectAgain()
                connectingAgain = false
            }
        }
        .task {
            // Sync while the chats are on screen, more often during the first wait for the Mac.
            // A permanent Direct Sync saved-link refusal cannot recover by polling faster.
            while !Task.isCancelled {
                let seconds: UInt64 = !model.requiresReconnect && model.waitingForMac && !model.canConnectAgain ? 5 : 15
                try? await Task.sleep(nanoseconds: seconds * 1_000_000_000)
                await model.refresh()
            }
        }
    }

    private var reportDetailScreen: String {
        guard let agentID = selection ?? (isWide ? nil : lastOpen),
              model.chat.thread(agentID) != nil else { return "Select a conversation" }
        guard employeeTab == .board else { return "Conversation" }
        switch model.boardState {
        case .loading: return "Employee board: loading"
        case .unavailable: return "Employee board: unavailable"
        case .error: return "Employee board: could not load"
        case .available: return "Employee board"
        }
    }

    private func selectAgent(_ agentID: String) {
        let unread = model.chat.thread(agentID).map { model.unread($0) > 0 } ?? false
        let isEmployee = model.chat.thread(agentID)?.agent.isEmployee == true
        let tab: EmployeeTab = unread || !isEmployee ? .chat : (EmployeeTab(rawValue: rememberedTab) ?? .chat)
        if selection == agentID {
            employeeTab = tab
            listShown = false
        } else {
            // Close the old chat before changing tabs so an unread message is never marked
            // as shown merely because another employee was selected.
            if let old = selection {
                model.closeConversation(old)
                model.closeBoard(old)
            }
            selection = nil
            employeeTab = tab
            selection = agentID
        }
    }

    private var isWide: Bool { sizeClass == .regular }

    /// An open phone held upright: the list opens and closes.
    private var listCloses: Bool { isWide && isTall }

    /// The list stays beside the conversation, except where there is little room for both.
    private var columns: Binding<NavigationSplitViewVisibility> {
        Binding(
            get: { listCloses && !listShown ? .detailOnly : .all },
            set: { listShown = $0 != .detailOnly }
        )
    }

    /// Leads back to the list. Nil while the list is in view.
    private var showList: (() -> Void)? {
        if !isWide { return { selection = nil } }
        return listCloses && !listShown ? { withAnimation { listShown = true } } : nil
    }

    /// Little height, such as a phone on its side: the header gives its room to the list.
    private var isShort: Bool { heightClass == .compact }

    /// The column a narrow screen shows. Going back to the list closes the conversation.
    private var narrowColumn: Binding<NavigationSplitViewColumn> {
        Binding(
            get: { selection == nil ? .sidebar : .detail },
            set: { column in
                if column != .detail, !isWide { selection = nil }
            }
        )
    }

    private var threads: [AgentThread] { model.chat.threads }

    private var workingCount: Int { threads.filter(\.isWorking).count }

    private var needsYouCount: Int { threads.filter { model.unread($0) > 0 }.count }

    /// In the roster's order, as on the Mac: the CEO first, then the others as they were hired.
    private var rows: [AgentThread] {
        threads.filter { thread in
            switch filter {
            case .all:
                return true
            case .needsYou:
                return model.unread(thread) > 0
            case .working:
                return thread.isWorking
            }
        }
    }

    /// The working agent whose status is the newest.
    private var pinned: AgentThread? {
        threads.filter(\.isWorking).max { left, right in
            let leftDate = ChatTime.parse(left.updatedAt) ?? .distantPast
            let rightDate = ChatTime.parse(right.updatedAt) ?? .distantPast
            if leftDate != rightDate { return leftDate < rightDate }
            return left.agent.name.localizedCaseInsensitiveCompare(right.agent.name) == .orderedDescending
        }
    }

    private var emptyText: String {
        if threads.isEmpty {
            return "No conversations yet. The Mac has not shared any."
        }
        return rows.isEmpty ? "No conversations match this filter." : ""
    }

    /// The lines of the "Today" section under the rows. Empty when the section is not shown.
    private var todayLines: [String] {
        guard filter == .all, !threads.isEmpty else { return [] }
        var lines: [String] = []
        if needsYouCount > 0 {
            lines.append(needsYouCount == 1
                ? "1 conversation needs you"
                : String(needsYouCount) + " conversations need you")
        }
        if workingCount > 0 {
            lines.append(workingCount == 1
                ? "1 agent is working"
                : String(workingCount) + " agents are working")
        }
        return lines.isEmpty ? ["Nothing is waiting for you."] : lines
    }

    private func title(_ item: ChatFilter) -> String {
        let count: Int
        switch item {
        case .all:
            count = 0
        case .needsYou:
            count = needsYouCount
        case .working:
            count = workingCount
        }
        return count > 0 ? item.rawValue + " · " + String(count) : item.rawValue
    }

    private func draft(_ agentID: String) -> Binding<String> {
        Binding(
            get: { model.drafts[agentID] ?? "" },
            set: { model.drafts[agentID] = $0 }
        )
    }

    @ViewBuilder
    private var sidebar: some View {
        if isWide {
            besideDetail
        } else {
            alone
        }
    }

    private var header: some View {
        ChatsHeader(
            working: workingCount,
            total: threads.count,
            lastActivity: model.chat.lastActivity,
            short: isShort,
            files: { showingFiles = true }
        ) {
            composing = true
        }
    }

    /// The list with the whole screen to itself.
    private var alone: some View {
        VStack(spacing: 0) {
            VStack(alignment: .leading, spacing: 14) {
                header
                if let pinned, !isShort {
                    WorkingCard(thread: pinned) {
                        selectAgent(pinned.id)
                    }
                }
            }
            .padding(.horizontal, 20)
            .padding(.top, isShort ? 8 : 14)
            .padding(.bottom, isShort ? 10 : 18)
            VStack(spacing: 0) {
                filterBar(onCharcoal: false, inset: 20)
                    .padding(.top, isShort ? 4 : 10)
                ChatList(
                    rows: rows,
                    selection: nil,
                    onCharcoal: false,
                    emptyText: emptyText,
                    today: todayLines
                ) { agentID in
                    selectAgent(agentID)
                }
            }
            .background(
                UnevenRoundedRectangle(topLeadingRadius: 28, topTrailingRadius: 28, style: .continuous)
                    .fill(Palette.paper)
                    .ignoresSafeArea(edges: .bottom)
            )
        }
        .background(Palette.charcoal.ignoresSafeArea())
    }

    /// The list as a sidebar next to the open conversation.
    private var besideDetail: some View {
        VStack(alignment: .leading, spacing: 0) {
            header
                .padding(.horizontal, 20)
                .padding(.top, clock.height > 0 ? 28 : 14)
                .padding(.bottom, 10)
            filterBar(onCharcoal: true, inset: 20)
            ChatList(
                rows: rows,
                selection: selection,
                onCharcoal: true,
                emptyText: emptyText,
                today: todayLines
            ) { agentID in
                selectAgent(agentID)
            }
        }
        .ignoresSafeArea(edges: clock.height > 0 ? .top : [])
        .background(Palette.charcoal.ignoresSafeArea())
    }

    private func filterBar(onCharcoal: Bool, inset: CGFloat) -> some View {
        VStack(alignment: .leading, spacing: 0) {
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 8) {
                    ForEach(ChatFilter.allCases) { item in
                        FilterPill(title: title(item), selected: filter == item, onCharcoal: onCharcoal) {
                            filter = item
                        }
                    }
                }
                .padding(.horizontal, inset)
            }
            if model.requiresReconnect {
                VStack(alignment: .leading, spacing: 0) {
                    Text("This phone's saved connection predates Direct Sync and is out of date. Connect again with a new code from your Mac.")
                        .font(.footnote)
                        .foregroundStyle(onCharcoal ? Palette.dim : Palette.secondary)
                    Button("Connect again") {
                        askingToConnectAgain = true
                    }
                    .buttonStyle(.plain)
                    .font(.footnote.weight(.semibold))
                    .underline()
                    .foregroundStyle(onCharcoal ? Palette.paper : Palette.ink)
                    .frame(minHeight: 44)
                    .contentShape(Rectangle())
                }
                .padding(.horizontal, inset)
                .padding(.bottom, 6)
            } else if model.waitingForMac {
                VStack(alignment: .leading, spacing: 0) {
                    Text("Waiting for your Mac. Messages will send when it is back.")
                        .font(.footnote)
                        .foregroundStyle(onCharcoal ? Palette.dim : Palette.secondary)
                    if model.canConnectAgain {
                        Button("Connect again") {
                            askingToConnectAgain = true
                        }
                        .buttonStyle(.plain)
                        .font(.footnote.weight(.semibold))
                        .underline()
                        .foregroundStyle(onCharcoal ? Palette.paper : Palette.ink)
                        .frame(minHeight: 44)
                        .contentShape(Rectangle())
                    }
                }
                .padding(.horizontal, inset)
                .padding(.bottom, 6)
            }
            if !model.lastError.isEmpty {
                Text(verbatim: model.lastError)
                    .font(.footnote)
                    .foregroundStyle(onCharcoal ? Palette.dim : Palette.secondary)
                    .padding(.horizontal, inset)
                    .padding(.bottom, 6)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    @ViewBuilder
    private var detail: some View {
        if let agentID = selection ?? (isWide ? nil : lastOpen) {
            if let thread = model.chat.thread(agentID) {
                VStack(spacing: 0) {
                    if thread.agent.isEmployee == true {
                        Picker("Employee view", selection: Binding(
                            get: { employeeTab },
                            set: { tab in
                                rememberedTab = tab.rawValue
                                employeeTab = tab
                            }
                        )) {
                            ForEach(EmployeeTab.allCases) { tab in
                                Text(tab.rawValue).tag(tab)
                            }
                        }
                        .pickerStyle(.segmented)
                        .padding(.horizontal, 20)
                        .padding(.vertical, 8)
                        .background(Palette.paper)
                    }
                    if employeeTab == .chat {
                        ConversationView(
                            thread: thread,
                            draft: draft(agentID),
                            parentCoversConversation: showingFiles || composing
                                || askingToConnectAgain || connectingAgain,
                            clock: clock,
                            onBack: showList
                        )
                    } else {
                        employeeBoard(thread: thread)
                    }
                }
                .ignoresSafeArea(edges: clock.height > 0 && thread.agent.isEmployee != true ? .top : [])
                .id(thread.id)
            } else {
                // The agent left the roster: go back to the list.
                noConversation
                    .onAppear { selection = nil }
            }
        } else {
            noConversation
        }
    }

    private func employeeBoard(thread: AgentThread) -> some View {
        VStack(spacing: 0) {
            HStack(spacing: 10) {
                if let showList {
                    Button(action: showList) {
                        Image(systemName: "chevron.left")
                            .frame(minWidth: 44, minHeight: 44)
                    }
                    .accessibilityLabel("Chats")
                }
                Text(verbatim: thread.agent.name)
                    .font(.headline)
                    .accessibilityAddTraits(.isHeader)
                Spacer(minLength: 0)
            }
            .foregroundStyle(Palette.paper)
            .padding(.horizontal, 16)
            .padding(.top, clock.height > 0 ? 26 : 14)
            .padding(.trailing, clock.width)
            .padding(.bottom, 14)
            .background(HeaderBackground())
            boardContent
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
        .background(PaperBackground())
    }

    @ViewBuilder
    private var boardContent: some View {
        switch model.boardState {
        case .loading:
            ProgressView("Loading board")
        case .unavailable:
            EmptyNotice(systemImage: "rectangle.stack", title: "Board unavailable",
                        detail: "This board has not been shared with the phone yet.")
        case .error(let message):
            VStack(spacing: 12) {
                EmptyNotice(systemImage: "exclamationmark.triangle", title: "Could not load board",
                            detail: message)
                Button("Try again") {
                    if let selection { Task { await model.openBoard(selection) } }
                }
                .frame(minHeight: 44)
            }
        case .available(let snapshot):
            EmployeeBoardSnapshot(snapshot: snapshot)
        }
    }

    private var noConversation: some View {
        VStack(spacing: 0) {
            StatusBarBand()
            VStack(spacing: 8) {
                EmptyNotice(
                    systemImage: "bubble.left.and.bubble.right",
                    title: "Select a conversation",
                    detail: "Choose an agent from the list to read and reply."
                )
                if isWide, let showList {
                    Button("Show chats", action: showList)
                        .buttonStyle(.plain)
                        .font(.callout.weight(.semibold))
                        .underline()
                        .foregroundStyle(Palette.ink)
                        .frame(minHeight: 44)
                        .contentShape(Rectangle())
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
        .background(PaperBackground())
    }
}

/// Read-only published work, grouped by its written status rather than color.
private struct EmployeeBoardSnapshot: View {
    let snapshot: BoardSnapshot

    private func objects(_ value: BoardJSON?) -> [[String: BoardJSON]] {
        guard case .array(let values) = value else { return [] }
        return values.compactMap { if case .object(let object) = $0 { return object }; return nil }
    }

    private func string(_ object: [String: BoardJSON], _ key: String) -> String {
        guard case .string(let value) = object[key] else { return "" }
        return value
    }

    private var cards: [[String: BoardJSON]] { objects(snapshot.board["cards"]) }
    private var projects: [[String: BoardJSON]] { objects(snapshot.board["projects"]) }
    private var awaited: [String: BoardJSON] {
        guard case .object(let value) = snapshot.board["awaited"] else { return [:] }
        return value
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 24) {
                Text("Board")
                    .font(.largeTitle.weight(.bold))
                    .accessibilityAddTraits(.isHeader)
                Text("Read only · Updated " + (ChatTime.parse(snapshot.updatedAt).map { $0.formatted(date: .abbreviated, time: .shortened) } ?? snapshot.updatedAt))
                    .font(.footnote)
                    .foregroundStyle(Palette.secondary)
                if cards.isEmpty && projects.isEmpty && objects(awaited["cards"]).isEmpty && objects(awaited["projects"]).isEmpty {
                    Text("No work on this board yet.")
                        .font(.body)
                } else {
                    section("Projects", items: projects)
                    ForEach(["doing", "waiting", "next", "done"], id: \.self) { state in
                        section(state.capitalized, items: cards.filter { string($0, "state") == state })
                    }
                    section("Card dependencies", items: objects(awaited["cards"]))
                    section("Project dependencies", items: objects(awaited["projects"]))
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(20)
        }
    }

    @ViewBuilder
    private func section(_ title: String, items: [[String: BoardJSON]]) -> some View {
        if !items.isEmpty {
            VStack(alignment: .leading, spacing: 12) {
                Text(title).font(.title2.weight(.bold)).accessibilityAddTraits(.isHeader)
                ForEach(Array(items.enumerated()), id: \.offset) { _, item in
                    VStack(alignment: .leading, spacing: 6) {
                        Text(verbatim: string(item, "title")).font(.headline)
                        if !string(item, "state").isEmpty {
                            Text(verbatim: string(item, "state").capitalized).font(.subheadline.weight(.semibold))
                        }
                        if !string(item, "waiting_on").isEmpty {
                            Text("Waiting for: " + string(item, "waiting_on")).font(.subheadline)
                        }
                        if case .bool(true) = item["nobody_ends_wait"] {
                            Text("No recognized end in the records read").font(.subheadline.weight(.semibold))
                        }
                        if !string(item, "done_when").isEmpty {
                            Text("Done when: " + string(item, "done_when")).font(.subheadline)
                        }
                        if !string(item, "result").isEmpty {
                            Text("Result: " + string(item, "result")).font(.subheadline)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(16)
                    .background(Palette.card, in: RoundedRectangle(cornerRadius: 14))
                    .accessibilityElement(children: .combine)
                }
            }
        }
    }
}

/// The label, the title, the files and compose buttons and the company pulse. It sits on charcoal.
private struct ChatsHeader: View {
    let working: Int
    let total: Int
    let lastActivity: Date?
    /// Little height: a small title and no pulse.
    let short: Bool
    let files: () -> Void
    let compose: () -> Void

    private var pulseLabel: AttributedString {
        var lead = AttributedString(String(working) + " working")
        lead.swiftUI.foregroundColor = Palette.lime
        var rest = AttributedString("  ·  " + String(max(0, total - working)) + " resting")
        rest.swiftUI.foregroundColor = Palette.dim
        return lead + rest
    }

    private var restingLine: String {
        guard let lastActivity else { return "Everyone is resting" }
        let time = Calendar.current.isDateInYesterday(lastActivity)
            ? "yesterday"
            : ChatFormat.listTime(lastActivity)
        return "Everyone is resting · last activity " + time
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack(alignment: short ? .center : .bottom) {
                VStack(alignment: .leading, spacing: 2) {
                    if !short {
                        Text("LASTCORP")
                            .font(.caption.weight(.bold))
                            .tracking(1.4)
                            .foregroundStyle(Palette.lime)
                    }
                    Text("Chats")
                        .font(.system(size: short ? 26 : 38, weight: .heavy))
                        .tracking(-1.2)
                        .foregroundStyle(Palette.paper)
                        .accessibilityAddTraits(.isHeader)
                }
                Spacer(minLength: 12)
                Button(action: files) {
                    Image(systemName: "folder")
                        .font(.system(size: 19, weight: .semibold))
                        .foregroundStyle(Palette.paper)
                        .frame(width: 46, height: 46)
                        .background(Palette.charcoal2, in: Circle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Files")
                Button(action: compose) {
                    Image(systemName: "square.and.pencil")
                        .font(.system(size: 19, weight: .semibold))
                        .foregroundStyle(Palette.ink)
                        .frame(width: 46, height: 46)
                        .background(Palette.lime, in: Circle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel("New message")
            }
            if short {
                EmptyView()
            } else if total > 0 && working == 0 {
                Text(verbatim: restingLine)
                    .font(.footnote)
                    .foregroundStyle(Palette.dim)
            } else if total > 0 {
                VStack(alignment: .leading, spacing: 8) {
                    // One segment per agent, the working ones first.
                    HStack(spacing: total > 40 ? 1 : 4) {
                        ForEach(0..<total, id: \.self) { index in
                            Capsule()
                                .fill(index < working ? Palette.lime : Palette.charcoal3)
                                .frame(height: 6)
                        }
                    }
                    .accessibilityHidden(true)
                    Text(pulseLabel)
                        .font(.footnote.weight(.semibold))
                }
            }
        }
    }
}

/// The working agent pinned under the pulse.
private struct WorkingCard: View {
    let thread: AgentThread
    let open: () -> Void

    var body: some View {
        Button(action: open) {
            HStack(alignment: .center, spacing: 14) {
                Avatar(agent: thread.agent, size: 44, working: true, surface: Palette.charcoal2)
                VStack(alignment: .leading, spacing: 3) {
                    HStack(alignment: .firstTextBaseline, spacing: 8) {
                        Text(verbatim: thread.agent.displayName)
                            .font(.subheadline.weight(.bold))
                            .foregroundStyle(Palette.paper)
                            .lineLimit(1)
                            .accessibilityLabel(Text(verbatim: thread.agent.name))
                        Spacer(minLength: 8)
                        Text("working")
                            .font(.caption.weight(.bold))
                            .foregroundStyle(Palette.lime)
                            .lineLimit(1)
                    }
                    if !thread.currentSummary.isEmpty {
                        Text(verbatim: ChatFormat.flat(thread.currentSummary))
                            .font(.footnote)
                            .foregroundStyle(Palette.dim)
                            .lineLimit(2)
                            .multilineTextAlignment(.leading)
                    }
                }
            }
            .padding(14)
            .frame(maxWidth: .infinity, minHeight: 44, alignment: .leading)
            .background(Palette.charcoal2, in: RoundedRectangle(cornerRadius: 20, style: .continuous))
            .contentShape(RoundedRectangle(cornerRadius: 20, style: .continuous))
        }
        .buttonStyle(.plain)
    }
}

private struct FilterPill: View {
    let title: String
    let selected: Bool
    let onCharcoal: Bool
    let action: () -> Void

    private var fill: Color {
        if onCharcoal { return selected ? Palette.lime : Palette.charcoal2 }
        return selected ? Palette.charcoal : Palette.card
    }

    private var text: Color {
        if onCharcoal { return selected ? Palette.ink : Palette.paper }
        return selected ? Palette.paper : Palette.ink
    }

    var body: some View {
        Button(action: action) {
            Text(verbatim: title)
                .font(.subheadline.weight(.semibold))
                .foregroundStyle(text)
                .padding(.horizontal, 14)
                .frame(minHeight: 36)
                .background(fill, in: Capsule())
                .frame(minHeight: 44)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(selected ? .isSelected : [])
    }
}

/// The rows, on paper or on charcoal, with pull to refresh.
private struct ChatList: View {
    @EnvironmentObject private var model: AppModel
    let rows: [AgentThread]
    let selection: String?
    let onCharcoal: Bool
    let emptyText: String
    let today: [String]
    let open: (String) -> Void

    init(
        rows: [AgentThread],
        selection: String?,
        onCharcoal: Bool,
        emptyText: String,
        today: [String],
        open: @escaping (String) -> Void
    ) {
        self.rows = rows
        self.selection = selection
        self.onCharcoal = onCharcoal
        self.emptyText = emptyText
        self.today = today
        self.open = open
        Palette.tintRefreshSpinner(onCharcoal: onCharcoal)
    }

    var body: some View {
        ScrollView {
            // Not lazy: with rows whose height changes above the visible part, a lazy stack can
            // place its rows again and again without end, and the app freezes. There is one row for
            // each agent, so there is little to save.
            VStack(spacing: onCharcoal ? 2 : 0) {
                ForEach(rows) { thread in
                    Button {
                        open(thread.id)
                    } label: {
                        ChatRow(
                            thread: thread,
                            unread: model.unread(thread),
                            onCharcoal: onCharcoal,
                            selected: selection == thread.id
                        )
                    }
                    .buttonStyle(.plain)
                    .accessibilityAddTraits(selection == thread.id ? .isSelected : [])
                }
                if !today.isEmpty {
                    TodaySection(lines: today, onCharcoal: onCharcoal)
                }
            }
            .padding(.horizontal, onCharcoal ? 12 : 0)
            .padding(.top, 4)
            .padding(.bottom, 12)
        }
        .overlay {
            if !emptyText.isEmpty {
                Text(emptyText)
                    .font(.callout)
                    .foregroundStyle(onCharcoal ? Palette.dim : Palette.secondary)
                    .multilineTextAlignment(.center)
                    .padding(32)
            }
        }
        .refreshable { await model.refresh(force: true) }
    }
}

/// A short summary under the last row. It is text only.
private struct TodaySection: View {
    let lines: [String]
    let onCharcoal: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text("Today")
                .font(.footnote.weight(.semibold))
                .foregroundStyle(onCharcoal ? Palette.paper : Palette.ink)
            ForEach(lines, id: \.self) { line in
                Text(verbatim: line)
                    .font(.footnote)
                    .foregroundStyle(onCharcoal ? Palette.dim : Palette.secondary)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.horizontal, onCharcoal ? 12 : 20)
        .padding(.top, 22)
        .accessibilityElement(children: .combine)
    }
}

private struct ChatRow: View {
    let thread: AgentThread
    let unread: Int
    let onCharcoal: Bool
    let selected: Bool

    private var surface: Color {
        if onCharcoal { return selected ? Palette.charcoal2 : Palette.charcoal }
        return Palette.paper
    }

    private var primary: Color { onCharcoal ? Palette.paper : Palette.ink }

    private var quiet: Color { onCharcoal ? Palette.dim : Palette.secondary }

    /// A working agent's current summary. Otherwise the newer of its status and message.
    private var line: AttributedString {
        let preview = thread.newest?.lastPreview ?? ""
        let now = ChatFormat.flat(thread.currentSummary)
        let status = thread.isWorking
            ? now
            : [ChatFormat.state(thread.state), now].filter { !$0.isEmpty }.joined(separator: " · ")
        let statusIsNewer = thread.activeDate.map { active in
            thread.newestDate.map { active > $0 } ?? true
        } ?? false
        let text = thread.isWorking || preview.isEmpty || (!status.isEmpty && statusIsNewer)
            ? status
            : preview
        var out = AttributedString()
        if thread.isWorking {
            var lead = AttributedString(text.isEmpty ? "Working" : "Working · ")
            lead.inlinePresentationIntent = .stronglyEmphasized
            lead.swiftUI.foregroundColor = onCharcoal ? Palette.lime : Palette.ink
            out += lead
        }
        var rest = AttributedString(text)
        rest.swiftUI.foregroundColor = unread > 0 ? primary : quiet
        out += rest
        return out
    }

    var body: some View {
        HStack(alignment: .center, spacing: 12) {
            Avatar(agent: thread.agent, size: 46, working: thread.isWorking, surface: surface)
            VStack(alignment: .leading, spacing: 2) {
                HStack(alignment: .firstTextBaseline, spacing: 8) {
                    Text(verbatim: thread.agent.displayName)
                        .font(.callout.weight(unread > 0 || thread.isWorking ? .bold : .semibold))
                        .foregroundStyle(primary)
                        .lineLimit(1)
                        .accessibilityLabel(Text(verbatim: thread.agent.name))
                    Spacer(minLength: 8)
                    if let date = thread.listDate {
                        Text(verbatim: ChatFormat.listTime(date))
                            .font(.caption)
                            .foregroundStyle(quiet)
                            .lineLimit(1)
                    }
                }
                HStack(alignment: .center, spacing: 8) {
                    Text(line)
                        .font(.footnote)
                        .lineLimit(2)
                        .multilineTextAlignment(.leading)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    if unread > 0 {
                        Text(verbatim: String(unread))
                            .font(.caption.weight(.heavy))
                            .foregroundStyle(Palette.ink)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 3)
                            .frame(minWidth: 22)
                            .background(Palette.lime, in: Capsule())
                            .accessibilityLabel(Text(verbatim: String(unread) + " unread"))
                    }
                }
            }
        }
        .padding(.vertical, onCharcoal ? 11 : 8)
        .padding(.horizontal, onCharcoal ? 12 : 20)
        .frame(minHeight: 48)
        .background(surface, in: RoundedRectangle(cornerRadius: onCharcoal ? 16 : 0, style: .continuous))
        .contentShape(Rectangle())
        .opacity(thread.isWorking || unread > 0 ? 1 : 0.86)
    }
}

/// Every agent of the roster, to start or open a conversation.
private struct AgentPicker: View {
    @EnvironmentObject private var model: AppModel
    @Environment(\.dismiss) private var dismiss
    let pick: (String) -> Void

    private var agents: [ChatAgent] {
        model.chat.threads.map(\.agent)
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

extension AppModel {
    /// True when the saved share link is a permanent Direct Sync refusal. A new code from
    /// the Mac is the way forward. Transient network, offline, and cloud errors stay false.
    var requiresReconnect: Bool {
        let error = lastError.lowercased()
        guard !error.isEmpty else { return false }
        return error.contains("missing an owner locator")
            || error.contains("direct r2 share link")
            || error.contains("direct r2 owner_locator")
            || error.contains("direct r2 owner key")
            || error.contains("direct r2 requires a received share link")
            || error.contains("stored share link")
    }
}
