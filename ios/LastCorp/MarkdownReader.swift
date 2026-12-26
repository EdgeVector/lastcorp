import SwiftUI

/// One item of a list, with its nesting depth.
struct MarkdownItem: Sendable {
    var depth: Int
    /// The number as written, such as `3.`, or nil for a bullet.
    var number: String?
    /// Set for a task item: whether its box is ticked.
    var checked: Bool?
    var text: String
}

enum MarkdownBlock: Sendable {
    case heading(level: Int, text: String)
    case paragraph(String)
    case list([MarkdownItem])
    case code(String)
    case quote([MarkdownBlock])
    case rule
    case table(header: [String], rows: [[String]])
}

/// A small block parser for the reader. Inline styles and links are left to
/// `AttributedString` when a block is drawn.
enum MarkdownParser {
    static func parse(_ text: String) -> [MarkdownBlock] {
        var lines = text
            .replacingOccurrences(of: "\r\n", with: "\n")
            .replacingOccurrences(of: "\t", with: "    ")
            .split(separator: "\n", omittingEmptySubsequences: false)
            .map(String.init)
        var blocks: [MarkdownBlock] = []
        // Front matter is shown as it is written.
        if lines.first == "---", let end = lines.dropFirst().firstIndex(of: "---") {
            blocks.append(.code(lines[1..<end].joined(separator: "\n")))
            lines.removeSubrange(0...end)
        }
        return blocks + parse(lines: lines, quoteDepth: 0)
    }

    private static func parse(lines: [String], quoteDepth: Int) -> [MarkdownBlock] {
        var blocks: [MarkdownBlock] = []
        var paragraph: [String] = []
        var index = 0

        func flush() {
            if !paragraph.isEmpty {
                blocks.append(.paragraph(join(paragraph)))
                paragraph = []
            }
        }

        while index < lines.count {
            let line = lines[index]
            let trimmed = line.trimmingCharacters(in: .whitespaces)

            if trimmed.isEmpty {
                flush()
                index += 1
            } else if let fence = fenceStart(line) {
                flush()
                var code: [String] = []
                index += 1
                while index < lines.count, !closes(lines[index], fence: fence) {
                    var content = Substring(lines[index])
                    var strip = fence.indent
                    while strip > 0, content.first == " " {
                        content = content.dropFirst()
                        strip -= 1
                    }
                    code.append(String(content))
                    index += 1
                }
                index += 1
                blocks.append(.code(code.joined(separator: "\n")))
            } else if paragraph.isEmpty, indent(line) >= 4 {
                var code: [String] = []
                while index < lines.count,
                      indent(lines[index]) >= 4 || lines[index].trimmingCharacters(in: .whitespaces).isEmpty {
                    code.append(String(lines[index].dropFirst(4)))
                    index += 1
                }
                while code.last?.isEmpty == true {
                    code.removeLast()
                }
                blocks.append(.code(code.joined(separator: "\n")))
            } else if paragraph.isEmpty, trimmed.hasPrefix("<!--") {
                while index < lines.count, !lines[index].contains("-->") {
                    index += 1
                }
                index += 1
            } else if let heading = heading(trimmed) {
                flush()
                blocks.append(.heading(level: heading.level, text: heading.text))
                index += 1
            } else if !paragraph.isEmpty, trimmed.allSatisfy({ $0 == "=" }) || trimmed.allSatisfy({ $0 == "-" }) {
                // An underline turns the paragraph above into a heading.
                blocks.append(.heading(level: trimmed.first == "=" ? 1 : 2, text: join(paragraph)))
                paragraph = []
                index += 1
            } else if isRule(trimmed) {
                flush()
                blocks.append(.rule)
                index += 1
            } else if trimmed.hasPrefix(">") {
                flush()
                var quoted: [String] = []
                while index < lines.count {
                    var inner = Substring(lines[index].trimmingCharacters(in: .whitespaces))
                    guard inner.hasPrefix(">") else { break }
                    inner = inner.dropFirst()
                    if inner.hasPrefix(" ") { inner = inner.dropFirst() }
                    quoted.append(String(inner))
                    index += 1
                }
                if quoteDepth < 6 {
                    blocks.append(.quote(parse(lines: quoted, quoteDepth: quoteDepth + 1)))
                } else {
                    blocks.append(.quote([.paragraph(join(quoted))]))
                }
            } else if line.contains("|"), index + 1 < lines.count, isDelimiterRow(lines[index + 1]) {
                flush()
                let header = cells(line)
                var rows: [[String]] = []
                index += 2
                while index < lines.count, lines[index].contains("|") {
                    rows.append(cells(lines[index]))
                    index += 1
                }
                blocks.append(.table(header: header, rows: rows))
            } else if listItem(line) != nil {
                flush()
                blocks.append(.list(list(lines, from: &index)))
            } else {
                paragraph.append(line)
                index += 1
            }
        }
        flush()
        return blocks
    }

    /// Source lines of one paragraph run on, unless a line ends with a hard break.
    private static func join(_ lines: [String]) -> String {
        var out = ""
        var hardBreak = false
        for line in lines {
            var part = line.trimmingCharacters(in: .whitespaces)
            if !out.isEmpty {
                out += hardBreak ? "\n" : " "
            }
            hardBreak = line.hasSuffix("  ") || part.hasSuffix("\\")
            if part.hasSuffix("\\") { part.removeLast() }
            out += part
        }
        return out
    }

    private static func indent(_ line: String) -> Int {
        line.prefix { $0 == " " }.count
    }

    private static func fenceStart(_ line: String) -> (mark: Character, length: Int, indent: Int)? {
        let body = line.drop { $0 == " " }
        guard let mark = body.first, mark == "`" || mark == "~" else { return nil }
        let length = body.prefix { $0 == mark }.count
        guard length >= 3, mark == "~" || !body.dropFirst(length).contains("`") else { return nil }
        return (mark, length, indent(line))
    }

    private static func closes(_ line: String, fence: (mark: Character, length: Int, indent: Int)) -> Bool {
        let trimmed = line.trimmingCharacters(in: .whitespaces)
        return trimmed.count >= fence.length && trimmed.allSatisfy { $0 == fence.mark }
    }

    private static func heading(_ trimmed: String) -> (level: Int, text: String)? {
        let level = trimmed.prefix { $0 == "#" }.count
        guard (1...6).contains(level) else { return nil }
        let rest = trimmed.dropFirst(level)
        guard rest.isEmpty || rest.hasPrefix(" ") else { return nil }
        var text = rest.trimmingCharacters(in: .whitespaces)
        // A closing run of # is decoration when a space comes before it.
        let withoutMarks = String(text.reversed().drop { $0 == "#" }.reversed())
        if withoutMarks.isEmpty || withoutMarks.hasSuffix(" ") {
            text = withoutMarks.trimmingCharacters(in: .whitespaces)
        }
        return (level, text)
    }

    private static func isRule(_ trimmed: String) -> Bool {
        let marks = trimmed.filter { $0 != " " }
        guard marks.count >= 3, let first = marks.first, "-*_".contains(first) else { return false }
        return marks.allSatisfy { $0 == first }
    }

    private static func isDelimiterRow(_ line: String) -> Bool {
        let trimmed = line.trimmingCharacters(in: .whitespaces)
        guard trimmed.contains("|"), trimmed.contains("-") else { return false }
        return trimmed.allSatisfy { "|-: ".contains($0) }
    }

    private static func cells(_ line: String) -> [String] {
        var text = Substring(line.trimmingCharacters(in: .whitespaces))
        if text.hasPrefix("|") { text = text.dropFirst() }
        if text.hasSuffix("|"), !text.hasSuffix("\\|") { text = text.dropLast() }
        var out: [String] = []
        var cell = ""
        var escaped = false
        for character in text {
            if character == "|" {
                if escaped {
                    cell.removeLast()
                    cell.append("|")
                } else {
                    out.append(cell)
                    cell = ""
                }
            } else {
                cell.append(character)
            }
            escaped = character == "\\" && !escaped
        }
        out.append(cell)
        return out.map { $0.trimmingCharacters(in: .whitespaces) }
    }

    private static func listItem(_ line: String) -> (indent: Int, number: String?, text: String)? {
        let spaces = indent(line)
        let body = line.dropFirst(spaces)
        var number: String?
        var rest: Substring
        if let first = body.first, "-*+".contains(first) {
            rest = body.dropFirst()
        } else {
            let digits = body.prefix { $0.isASCII && $0.isNumber }
            guard !digits.isEmpty, digits.count <= 9 else { return nil }
            rest = body.dropFirst(digits.count)
            guard rest.first == "." || rest.first == ")" else { return nil }
            number = String(digits) + "."
            rest = rest.dropFirst()
        }
        guard rest.isEmpty || rest.hasPrefix(" ") else { return nil }
        return (spaces, number, rest.trimmingCharacters(in: .whitespaces))
    }

    /// The items from `index` on. An indented line continues the item above it, and a blank
    /// line ends the list unless an item or an indented line follows.
    private static func list(_ lines: [String], from index: inout Int) -> [MarkdownItem] {
        var items: [MarkdownItem] = []
        var indents: [Int] = []
        var blank = false
        while index < lines.count {
            let line = lines[index]
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if trimmed.isEmpty {
                blank = true
                index += 1
            } else if let found = listItem(line), !isRule(trimmed) {
                while let last = indents.last, found.indent < last {
                    indents.removeLast()
                }
                if indents.last.map({ found.indent >= $0 + 2 }) ?? true {
                    indents.append(found.indent)
                }
                var item = MarkdownItem(depth: indents.count - 1, number: found.number, text: found.text)
                for (mark, ticked) in [("[ ]", false), ("[x]", true), ("[X]", true)] where item.text.hasPrefix(mark) {
                    item.checked = ticked
                    item.text = item.text.dropFirst(mark.count).trimmingCharacters(in: .whitespaces)
                }
                items.append(item)
                blank = false
                index += 1
            } else if indent(line) >= 2, fenceStart(line) == nil, !items.isEmpty {
                items[items.count - 1].text += (blank ? "\n\n" : " ") + trimmed
                blank = false
                index += 1
            } else if !blank, fenceStart(line) == nil, heading(trimmed) == nil,
                      !trimmed.hasPrefix(">"), !trimmed.hasPrefix("|"), !isRule(trimmed), !items.isEmpty {
                items[items.count - 1].text += " " + trimmed
                index += 1
            } else {
                break
            }
        }
        return items
    }
}

/// Draws one block.
struct MarkdownBlockView: View {
    let block: MarkdownBlock
    @ScaledMetric(relativeTo: .body) private var unit: CGFloat = 1

    var body: some View {
        switch block {
        case .heading(let level, let text):
            Text(ChatFormat.markdown(text))
                .font(headingFont(level))
                .foregroundStyle(Palette.ink)
                .textSelection(.enabled)
                .padding(.top, level < 3 ? 8 : 4)
                .frame(maxWidth: .infinity, alignment: .leading)
                .accessibilityAddTraits(.isHeader)
        case .paragraph(let text):
            inline(text)
                .frame(maxWidth: .infinity, alignment: .leading)
        case .list(let items):
            VStack(alignment: .leading, spacing: 6) {
                ForEach(items.indices, id: \.self) { index in
                    row(items[index])
                }
            }
        case .code(let text):
            let pieces = TextContent.chunks(text)
            ScrollView(.horizontal) {
                VStack(alignment: .leading, spacing: 0) {
                    ForEach(pieces.indices, id: \.self) { index in
                        Text(verbatim: pieces[index])
                            .font(.system(.footnote, design: .monospaced))
                            .foregroundStyle(Palette.ink)
                            .textSelection(.enabled)
                            .fixedSize(horizontal: true, vertical: true)
                    }
                }
                .padding(12)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Palette.card, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
        case .quote(let blocks):
            VStack(alignment: .leading, spacing: 10) {
                ForEach(blocks.indices, id: \.self) { index in
                    MarkdownBlockView(block: blocks[index])
                }
            }
            .padding(.leading, 14)
            .overlay(alignment: .leading) {
                Palette.hairline.frame(width: 4)
            }
        case .rule:
            Rectangle()
                .fill(Palette.hairline)
                .frame(height: 1)
                .padding(.vertical, 4)
        case .table(let header, let rows):
            table(header: header, rows: rows)
        }
    }

    private func inline(_ text: String) -> some View {
        Text(ChatFormat.markdown(text))
            .font(.body)
            .foregroundStyle(Palette.ink)
            .textSelection(.enabled)
    }

    private func headingFont(_ level: Int) -> Font {
        switch level {
        case 1: return .title.weight(.heavy)
        case 2: return .title2.weight(.bold)
        case 3: return .title3.weight(.bold)
        case 4: return .headline
        default: return .subheadline.weight(.bold)
        }
    }

    private func row(_ item: MarkdownItem) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Group {
                if let checked = item.checked {
                    Image(systemName: checked ? "checkmark.square" : "square")
                        .accessibilityLabel(checked ? "Done" : "Not done")
                } else if let number = item.number {
                    Text(verbatim: number)
                        .monospacedDigit()
                } else {
                    Text(verbatim: item.depth % 2 == 0 ? "\u{2022}" : "\u{2013}")
                        .accessibilityHidden(true)
                }
            }
            .font(.body)
            .foregroundStyle(Palette.secondary)
            .frame(minWidth: 16 * unit, alignment: .trailing)
            inline(item.text)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(.leading, CGFloat(min(item.depth, 5)) * 20)
    }

    /// Columns as wide as their longest cell, within limits; longer cells wrap.
    private func table(header: [String], rows: [[String]]) -> some View {
        let columns = max(1, header.count)
        let widths: [CGFloat] = (0..<columns).map { column in
            let longest = ([header] + rows)
                .map { column < $0.count ? $0[column].count : 0 }
                .max() ?? 0
            return min(240, max(48, CGFloat(longest) * 8)) * unit
        }
        return ScrollView(.horizontal) {
            VStack(alignment: .leading, spacing: 0) {
                tableRow(header, widths: widths, bold: true)
                ForEach(rows.indices, id: \.self) { index in
                    Palette.hairline.frame(height: 1)
                    tableRow(rows[index], widths: widths, bold: false)
                }
            }
            .fixedSize(horizontal: true, vertical: false)
            .background(Palette.card, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
        }
    }

    private func tableRow(_ cells: [String], widths: [CGFloat], bold: Bool) -> some View {
        HStack(alignment: .top, spacing: 0) {
            ForEach(widths.indices, id: \.self) { column in
                Text(ChatFormat.markdown(column < cells.count ? cells[column] : ""))
                    .font(.footnote.weight(bold ? .bold : .regular))
                    .foregroundStyle(Palette.ink)
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
                    .frame(width: widths[column], alignment: .topLeading)
                    .padding(.horizontal, 10)
                    .padding(.vertical, 8)
            }
        }
    }
}
