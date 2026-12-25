import SwiftUI
import UIKit

/// The app's colors. Charcoal is the dark surface and ink is the text on light surfaces.
/// Lime is a fill with ink on top, or an accent on charcoal. It is never text on paper or white.
enum Palette {
    static let charcoal = Color(hex: 0x2F3432)
    /// Cards and unselected pills on charcoal.
    static let charcoal2 = Color(hex: 0x3D4340)
    /// Inactive marks on charcoal.
    static let charcoal3 = Color(hex: 0x535A56)
    static let paper = Color(hex: 0xF1F2EF)
    static let ink = Color(hex: 0x181B19)
    /// Secondary text on paper.
    static let secondary = Color(hex: 0x586253)
    /// Secondary text on charcoal.
    static let dim = Color(hex: 0xB9BFB6)
    static let hairline = Color(hex: 0xCFD2CC)
    static let card = Color(hex: 0xFFFFFF)
    static let lime = Color(hex: 0xD3FF68)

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

    /// UIKit draws the pull-to-refresh spinner. Give it a color that shows on the list's surface.
    static func tintRefreshSpinner(onCharcoal: Bool) {
        UIRefreshControl.appearance().tintColor = UIColor(onCharcoal ? dim : secondary)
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

    /// The clock time of a record written today, else its date and time. Empty when unknown.
    static func nowTime(_ text: String) -> String {
        guard let date = ChatTime.parse(text) else { return "" }
        if Calendar.current.isDateInToday(date) { return clock(date) }
        return date.formatted(date: .abbreviated, time: .shortened)
    }

    /// How long ago a record was written: "now", "12 min", "3 h", "2 d". Empty when unknown.
    static func since(_ text: String, now: Date = Date()) -> String {
        guard let date = ChatTime.parse(text) else { return "" }
        let minutes = max(0, Int(now.timeIntervalSince(date) / 60))
        if minutes < 1 { return "now" }
        if minutes < 60 { return String(minutes) + " min" }
        if minutes < 1440 { return String(minutes / 60) + " h" }
        return String(minutes / 1440) + " d"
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

    /// The summary on one line.
    static func flat(_ summary: String) -> String {
        summary
            .split(whereSeparator: { $0.isNewline })
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty }
            .joined(separator: " ")
    }

    /// Basic markdown: bold, italic, inline code and links. Line breaks stay. Text that does
    /// not parse is shown as it is.
    static func markdown(_ text: String) -> AttributedString {
        let options = AttributedString.MarkdownParsingOptions(
            interpretedSyntax: .inlineOnlyPreservingWhitespace
        )
        return (try? AttributedString(markdown: text, options: options)) ?? AttributedString(text)
    }

    private static func words(_ name: String) -> [Substring] {
        name.split(whereSeparator: { !$0.isLetter && !$0.isNumber })
    }

    /// Two letters for an agent. They come from the words of its name that no other name of
    /// the roster has, so agents whose names start the same way still differ. When every word
    /// is shared, they come from the first words of the name.
    static func initials(_ agent: ChatAgent, roster: [String]) -> String {
        var others = roster
        if let own = others.firstIndex(of: agent.name) {
            others.remove(at: own)
        }
        var shared = Set<String>()
        for name in others {
            for word in words(name) {
                shared.insert(word.lowercased())
            }
        }
        let all = words(agent.name)
        let distinct = all.filter { !shared.contains($0.lowercased()) }
        let chosen = distinct.isEmpty ? all : distinct
        var letters = ""
        if chosen.count >= 2 {
            letters = String(chosen[0].prefix(1)) + String(chosen[1].prefix(1))
        } else if let word = chosen.first {
            letters = String(word.prefix(2))
        } else {
            letters = String(agent.id.prefix(2))
        }
        return letters.uppercased()
    }
}

/// An agent's rounded square with its initials. A working agent gets a lime ring and a lime
/// dot; `surface` is the color behind the avatar, which the dot's border repeats.
struct Avatar: View {
    @EnvironmentObject private var model: AppModel
    let agent: ChatAgent
    let size: CGFloat
    var working = false
    var surface = Palette.paper

    private static let ringGap: CGFloat = 3
    private static let ringWidth: CGFloat = 2.5

    private var radius: CGFloat { size * 0.32 }

    var body: some View {
        RoundedRectangle(cornerRadius: radius, style: .continuous)
            .fill(Palette.avatar(agent.id))
            .frame(width: size, height: size)
            .overlay(
                Text(verbatim: ChatFormat.initials(agent, roster: model.chat.threads.map(\.agent.name)))
                    .font(.system(size: size * 0.37, weight: .heavy))
                    .foregroundStyle(Palette.ink)
            )
            .overlay {
                if working {
                    let outset = Self.ringGap + Self.ringWidth / 2
                    RoundedRectangle(cornerRadius: radius + outset, style: .continuous)
                        .stroke(Palette.lime, lineWidth: Self.ringWidth)
                        .padding(-outset)
                }
            }
            .overlay(alignment: .bottomTrailing) {
                if working {
                    Circle()
                        .fill(Palette.lime)
                        .frame(width: 10, height: 10)
                        .padding(3)
                        .background(surface, in: Circle())
                        .offset(x: 4, y: 4)
                }
            }
            .accessibilityHidden(true)
    }
}

/// A zero-height strip that paints the status bar area charcoal, for a screen whose own
/// top is light. The status bar text is light while the chats are on screen.
struct StatusBarBand: View {
    var body: some View {
        Palette.charcoal
            .ignoresSafeArea(edges: .top)
            .frame(height: 0)
    }
}
