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

    /// Agents take the fills in roster order, so the first seven all differ.
    static func avatar(tint: Int) -> Color {
        avatars[max(0, tint) % avatars.count]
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
}

/// An agent's rounded square with its initials. A working agent gets a lime ring and a lime
/// dot; `surface` is the color behind the avatar, which the dot's border repeats.
struct Avatar: View {
    let agent: ChatAgent
    let size: CGFloat
    var working = false
    var surface = Palette.paper

    private static let ringGap: CGFloat = 3
    private static let ringWidth: CGFloat = 2.5

    private var radius: CGFloat { size * 0.32 }

    var body: some View {
        RoundedRectangle(cornerRadius: radius, style: .continuous)
            .fill(Palette.avatar(tint: agent.tint))
            .frame(width: size, height: size)
            .overlay(
                Text(verbatim: agent.initials)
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

/// An open iPhone Duo held upright shows its clock in the top trailing corner alone and
/// keeps the whole top edge free for it.
enum ClockCorner {
    /// The size of that corner, or zero where the clock takes the whole top or none of it.
    static func size(in window: GeometryProxy) -> CGSize {
        guard #available(iOS 26.0, *) else { return .zero }
        let top = window.safeAreaInsets.top
        let corners = window.containerCornerInsets
        guard top > 0, corners.topTrailing.height >= top, corners.topLeading.height < top,
              corners.topTrailing.width < window.size.width / 2
        else { return .zero }
        return corners.topTrailing
    }
}

/// Paper for the content and charcoal beside it. A phone that opens shows its status bar at
/// the side, on the charcoal.
struct PaperBackground: View {
    var body: some View {
        ZStack {
            Palette.charcoal.ignoresSafeArea()
            Palette.paper.ignoresSafeArea(edges: .vertical)
        }
    }
}

/// The charcoal behind a header at the top of the screen. A corner is round at the edge of
/// the screen and square where more charcoal follows beside it.
struct HeaderBackground: View {
    var body: some View {
        GeometryReader { geometry in
            UnevenRoundedRectangle(
                bottomLeadingRadius: geometry.safeAreaInsets.leading > 0 ? 0 : 24,
                bottomTrailingRadius: geometry.safeAreaInsets.trailing > 0 ? 0 : 24,
                style: .continuous
            )
            .fill(Palette.charcoal)
            .ignoresSafeArea(edges: .top)
        }
    }
}

/// The small brand label shared by the first-run and recovery screens.
struct BrandLabel: View {
    var body: some View {
        Text("LASTCORP")
            .font(.caption.weight(.bold))
            .tracking(1.4)
            .foregroundStyle(Palette.lime)
            .accessibilityLabel("LastCorp")
    }
}

/// A consistent error presentation on either of the app's main surfaces.
struct ErrorNotice: View {
    let title: String
    let message: String
    var onCharcoal = false

    private var foreground: Color { onCharcoal ? Palette.paper : Palette.ink }
    private var secondary: Color { onCharcoal ? Palette.dim : Palette.secondary }

    var body: some View {
        HStack(alignment: .top, spacing: 12) {
            Image(systemName: "exclamationmark.circle.fill")
                .font(.title3)
                .foregroundStyle(onCharcoal ? Palette.lime : Palette.ink)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 4) {
                Text(verbatim: title)
                    .font(.headline)
                    .foregroundStyle(foreground)
                Text(verbatim: message)
                    .font(.callout)
                    .foregroundStyle(secondary)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(16)
        .background(
            onCharcoal ? Palette.charcoal2 : Palette.card,
            in: RoundedRectangle(cornerRadius: 16, style: .continuous)
        )
        .overlay {
            if !onCharcoal {
                RoundedRectangle(cornerRadius: 16, style: .continuous)
                    .stroke(Palette.hairline, lineWidth: 1)
            }
        }
        .accessibilityElement(children: .combine)
        .accessibilityLabel("Error. \(title). \(message)")
    }
}

/// A named empty state rather than an unexplained blank surface.
struct EmptyNotice: View {
    let systemImage: String
    let title: String
    let detail: String

    var body: some View {
        VStack(spacing: 10) {
            Image(systemName: systemImage)
                .font(.title2)
                .foregroundStyle(Palette.secondary)
                .accessibilityHidden(true)
            Text(verbatim: title)
                .font(.headline)
                .foregroundStyle(Palette.ink)
            Text(verbatim: detail)
                .font(.callout)
                .foregroundStyle(Palette.secondary)
                .multilineTextAlignment(.center)
        }
        .accessibilityElement(children: .combine)
        .accessibilityLabel("\(title). \(detail)")
    }
}
