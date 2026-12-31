import SwiftUI
import UIKit

/// The app's Cool Slate + Electric Lime colors (shared with `src/ui.html`). Slate is the
/// dark surface across every screen, `ink`/`paper` are primary light text, and `onLime` is
/// dark text on Electric Lime fills and pastel agent avatars.
enum Palette {
    static let canvas = Color(hex: 0x11141A)
    static let charcoal = Color(hex: 0x171B23)
    /// Cards, user bubbles, and unselected pills on dark slate.
    static let charcoal2 = Color(hex: 0x1F242F)
    /// Inactive marks and borders on dark slate.
    static let charcoal3 = Color(hex: 0x2E3545)
    static let paper = Color(hex: 0xEEF1F6)
    static let ink = Color(hex: 0xEEF1F6)
    /// Dark text on Electric Lime and bright avatar shapes.
    static let onLime = Color(hex: 0x11141A)
    /// Secondary text on canvas.
    static let secondary = Color(hex: 0x97A1B3)
    /// Secondary text on dark slate chrome.
    static let dim = Color(hex: 0x97A1B3)
    static let hairline = Color(hex: 0x2E3545)
    static let card = Color(hex: 0x171B23)
    static let lime = Color(hex: 0xD3FF68)

    private static let avatars: [Color] = [
        Color(hex: 0xD3FF68), Color(hex: 0x28DFC5), Color(hex: 0xE8B96B), Color(hex: 0xB58BF0),
        Color(hex: 0x98CDE8), Color(hex: 0xED49C5), Color(hex: 0xE77578),
    ]

    /// Agents take the fills in roster order, so the first seven all differ. With the four
    /// shapes there are 28 different avatars.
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

/// The shapes of the agents, drawn in a square of 40 as on the Mac's page (`SHAPES` in
/// `src/ui.html`). Agents take them in roster order, so an agent has one shape on both.
enum AgentShape: Int, CaseIterable, Shape {
    case circle, triangle, star, cloud

    init(tint: Int) {
        self = Self.allCases[max(0, tint) % Self.allCases.count]
    }

    /// The point that the shape turns about.
    var anchor: UnitPoint {
        self == .triangle ? UnitPoint(x: 0.5, y: 0.6) : .center
    }

    /// How far below the center the initials sit, as a part of the size.
    var initialsDrop: CGFloat {
        switch self {
        case .circle, .star: 0
        case .triangle: 0.12
        case .cloud: 0.06
        }
    }

    func path(in rect: CGRect) -> Path {
        var path = Path()
        func arc(_ x: CGFloat, _ y: CGFloat, _ radius: CGFloat, _ from: Double, _ to: Double) {
            path.addArc(
                center: CGPoint(x: x, y: y), radius: radius,
                startAngle: .degrees(from), endAngle: .degrees(to), clockwise: false
            )
        }
        switch self {
        case .circle:
            arc(20, 20, 18, 0, 360)
        case .triangle:
            path.addLines([CGPoint(x: 20, y: 4), CGPoint(x: 37.5, y: 35), CGPoint(x: 2.5, y: 35)])
        case .star:
            path.addLines((0..<10).map { corner in
                let radius = corner.isMultiple(of: 2) ? 19.5 : 13
                let angle = Double(corner) * .pi / 5 - .pi / 2
                return CGPoint(x: 20 + radius * cos(angle), y: 20 + radius * sin(angle))
            })
        case .cloud:
            arc(10.72, 25.5, 8.5, 91.5, 257.6)
            arc(20.16, 19.98, 11.6, -166.1, -22.2)
            arc(29.04, 24.71, 9.3, -78.4, 87.1)
        }
        path.closeSubpath()
        return path.applying(
            CGAffineTransform(translationX: rect.minX, y: rect.minY)
                .scaledBy(x: rect.width / 40, y: rect.height / 40)
        )
    }
}

/// Where the shape of a working agent is at one moment. It follows the clock, so it does not
/// jump when the list is drawn again.
private struct AgentMotion {
    var turn = 0.0
    var shift: CGFloat = 0
    var scale: CGFloat = 1

    static let still = AgentMotion()

    /// A slow movement for each shape. A turning circle would show nothing, so it breathes.
    static func slow(_ shape: AgentShape, at time: TimeInterval) -> AgentMotion {
        func wave(_ seconds: Double) -> Double {
            -cos(time.truncatingRemainder(dividingBy: seconds) / seconds * 2 * .pi)
        }
        switch shape {
        case .circle: return AgentMotion(scale: 0.995 + 0.045 * wave(4))
        case .triangle: return AgentMotion(turn: 7 * wave(6))
        // A fifth of a turn brings a star back to where it was.
        case .star: return AgentMotion(turn: time.truncatingRemainder(dividingBy: 12) * 6)
        case .cloud: return AgentMotion(shift: 1.8 * wave(5))
        }
    }

    /// A short shake every 11 seconds, for each agent at its own time.
    static func shake(tint: Int, at time: TimeInterval) -> AgentMotion {
        let part = (time + Double(tint) * 2.3).truncatingRemainder(dividingBy: 11) / 11
        let marks: [(at: Double, side: Double)] = [
            (0.93, 0), (0.94, -1), (0.955, 1), (0.97, -1), (0.985, 1), (1, 0),
        ]
        guard let next = marks.firstIndex(where: { $0.at > part }), next > 0 else { return still }
        let (from, to) = (marks[next - 1], marks[next])
        let side = from.side + (to.side - from.side) * (part - from.at) / (to.at - from.at)
        return AgentMotion(turn: 5 * side, shift: 1.6 * side)
    }
}

/// An agent's shape with its initials. The shape of a working agent moves slowly and gets a
/// lime ring and a lime dot; `surface` is the color behind the avatar, which the ring's gap
/// and the dot's border repeat. The initials stay upright.
struct Avatar: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    let agent: ChatAgent
    let size: CGFloat
    var working = false
    var surface = Palette.canvas

    private var shape: AgentShape { AgentShape(tint: agent.tint) }

    var body: some View {
        Group {
            if working && !reduceMotion {
                TimelineView(.animation(minimumInterval: 1 / 30)) { timeline in
                    let time = timeline.date.timeIntervalSinceReferenceDate
                    figure
                        .modifier(Moved(by: .shake(tint: agent.tint, at: time), shape: shape, size: size))
                        .modifier(Moved(by: .slow(shape, at: time), shape: shape, size: size))
                }
            } else {
                figure
            }
        }
        .frame(width: size, height: size)
        .overlay(
            Text(verbatim: agent.initials)
                .font(.system(size: size * 0.33, weight: .heavy))
                .foregroundStyle(Palette.onLime)
                .offset(y: size * shape.initialsDrop)
        )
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

    /// The outlines lie under the fill, the widest first. The fill's own outline rounds its corners.
    private var figure: some View {
        ZStack {
            if working {
                shape.stroke(Palette.lime, style: outline(14))
                shape.stroke(surface, style: outline(9))
            }
            shape.fill(Palette.avatar(tint: agent.tint))
            shape.stroke(Palette.avatar(tint: agent.tint), style: outline(4))
        }
        .frame(width: size, height: size)
        // One layer, so a faded row does not show where the outline and the fill overlap.
        .compositingGroup()
    }

    private func outline(_ width: CGFloat) -> StrokeStyle {
        StrokeStyle(lineWidth: width * size / 40, lineJoin: .round)
    }

    private struct Moved: ViewModifier {
        let motion: AgentMotion
        let shape: AgentShape
        let size: CGFloat

        init(by motion: AgentMotion, shape: AgentShape, size: CGFloat) {
            self.motion = motion
            self.shape = shape
            self.size = size
        }

        func body(content: Content) -> some View {
            content
                .rotationEffect(.degrees(motion.turn), anchor: shape.anchor)
                .scaleEffect(motion.scale)
                .offset(x: motion.shift * size / 40)
        }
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

/// Deep Cool Slate canvas for content and slate chrome beside it.
struct PaperBackground: View {
    var body: some View {
        ZStack {
            Palette.charcoal.ignoresSafeArea()
            Palette.canvas.ignoresSafeArea(edges: .vertical)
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
