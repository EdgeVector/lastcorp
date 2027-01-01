import CryptoKit
import Foundation
import LastDB
import UniformTypeIdentifiers

/// The files the agents create, as the chat files contract defines them. The Mac writes one
/// index record and one immutable record per file, with the bytes attached to it. The phone
/// reads both by exact key and fetches the attached original when a file is opened.
enum FileSchema {
    static let file = "lastcorp/ChatFile"
    static let indexHash = "company"
    static let indexRange = "index"
    static let fileHash = "file"
}

/// One file as the index lists it.
struct ChatFileEntry: Identifiable, Hashable {
    /// 64 lowercase hex characters.
    var id: String
    var name: String
    var agentID: String
    var size: Int
    var createdAt: String
    var date: Date?
    var mediaType: String

    var sizeText: String {
        ByteCountFormatter.string(fromByteCount: Int64(size), countStyle: .file)
    }

    var kind: FileKind { FileKind(name: name, mediaType: mediaType) }
}

/// How a file is labelled and which viewer shows it.
enum FileKind: Equatable {
    case markdown, plainText, code, json, csv, html, pdf, image, other

    init(name: String, mediaType: String) {
        let type = mediaType.lowercased()
        let ext = (name as NSString).pathExtension.lowercased()
        if type == "text/markdown" || ext == "md" || ext == "markdown" {
            self = .markdown
        } else if type == "text/html" || ext == "html" || ext == "htm" {
            self = .html
        } else if type == "application/pdf" || ext == "pdf" {
            self = .pdf
        } else if type.hasPrefix("image/") || Self.imageExtensions.contains(ext) {
            self = .image
        } else if type == "application/json" || ext == "json" {
            self = .json
        } else if type == "text/csv" || ext == "csv" {
            self = .csv
        } else if ext == "txt" || (type == "text/plain" && ext.isEmpty) {
            self = .plainText
        } else if type.hasPrefix("text/") || Self.codeExtensions.contains(ext) {
            self = .code
        } else {
            self = .other
        }
    }

    private static let codeExtensions: Set<String> = [
        "c", "cpp", "css", "go", "h", "java", "js", "jsonl", "log", "py", "rb", "rs", "sh",
        "sql", "swift", "toml", "ts", "tsx", "jsx", "xml", "yaml", "yml",
    ]

    static let imageExtensions: Set<String> = [
        "png", "jpg", "jpeg", "gif", "webp", "heic", "heif", "avif",
    ]

    static func imageMediaType(forName name: String) -> String? {
        switch (name as NSString).pathExtension.lowercased() {
        case "png": return "image/png"
        case "jpg", "jpeg": return "image/jpeg"
        case "gif": return "image/gif"
        case "webp": return "image/webp"
        case "heic": return "image/heic"
        case "heif": return "image/heif"
        case "avif": return "image/avif"
        default: return nil
        }
    }

    var badge: String {
        switch self {
        case .markdown: return "MD"
        case .plainText: return "TXT"
        case .code: return "CODE"
        case .json: return "JSON"
        case .csv: return "CSV"
        case .html: return "HTML"
        case .pdf: return "PDF"
        case .image: return "IMG"
        case .other: return "FILE"
        }
    }

    /// True when the app reads the file itself. Everything else goes to QuickLook.
    var isText: Bool {
        switch self {
        case .markdown, .plainText, .code, .json, .csv: return true
        case .html, .pdf, .image, .other: return false
        }
    }
}

/// The index record. An absent record is an empty index.
struct FileIndex: Equatable {
    /// Newest first.
    var entries: [ChatFileEntry] = []
    /// Every file the company holds. It may exceed the list.
    var total = 0

    /// The listed files a message names, in the order it names them. A reference is the 64
    /// hex characters of an id, with or without `lastcorp-file:` before it. Markdown image
    /// links (`![name](/files/<id>)`, or `[name](/files/<id>)` with an image extension) also
    /// resolve before the file index has arrived on the phone.
    func references(in text: String) -> [ChatFileEntry] {
        guard text.utf8.count >= 64 else { return [] }
        let links = Self.markdownFileLinks(in: text)
        guard !entries.isEmpty || !links.isEmpty else { return [] }
        var found: [ChatFileEntry] = []
        var seen = Set<String>()
        var run = ""
        func close() {
            defer { run = "" }
            guard run.utf8.count == 64 else { return }
            let id = run.lowercased()
            guard !seen.contains(id) else { return }
            if let entry = entries.first(where: { $0.id == id }) {
                seen.insert(id)
                found.append(entry)
            } else if let link = links.first(where: { $0.id == id }), link.isImage {
                let trimmed = link.label.trimmingCharacters(in: .whitespacesAndNewlines)
                let name = trimmed.isEmpty ? "photo.jpg" : trimmed
                let mediaType = FileKind.imageMediaType(forName: name) ?? "image/jpeg"
                let size = FileCache.cachedSize(id: id, name: name, mediaType: mediaType) ?? 0
                seen.insert(id)
                found.append(ChatFileEntry(
                    id: id,
                    name: name,
                    agentID: "",
                    size: size,
                    createdAt: "",
                    date: nil,
                    mediaType: mediaType
                ))
            }
        }
        for character in text {
            if character.isASCII && character.isHexDigit {
                run.append(character)
            } else if !run.isEmpty {
                close()
            }
        }
        close()
        return found
    }

    /// Removes standalone or trailing Markdown `/files/<64-hex>` image tags that are already
    /// shown as inline photo previews or chips under the message bubble.
    static func cleanedMessageBody(_ text: String, files: [ChatFileEntry]) -> String {
        let imageIDs = Set(files.filter { $0.kind == .image }.map(\.id))
        guard !imageIDs.isEmpty, text.contains("/files/") else { return text }

        let rawLines = text.split(separator: "\n", omittingEmptySubsequences: false).map(String.init)
        var keptLines: [String] = []
        keptLines.reserveCapacity(rawLines.count)

        for line in rawLines {
            let imageLinks = markdownFileLinks(in: line).filter {
                $0.isImageSyntax || imageIDs.contains($0.id)
            }
            if imageLinks.isEmpty {
                keptLines.append(line)
                continue
            }

            if sliceOutside(links: imageLinks, in: line).allSatisfy(\.isWhitespace) {
                continue
            }

            let bangLinks = imageLinks.filter(\.isImageSyntax)
            if bangLinks.isEmpty {
                keptLines.append(line)
                continue
            }

            var removed = Set<Int>()
            var trailingBound = line.endIndex
            for index in bangLinks.indices.reversed() {
                let link = bangLinks[index]
                if line[link.range.upperBound..<trailingBound].allSatisfy(\.isWhitespace) {
                    removed.insert(index)
                    trailingBound = link.range.lowerBound
                } else {
                    break
                }
            }
            var leadingBound = line.startIndex
            for index in bangLinks.indices where !removed.contains(index) {
                let link = bangLinks[index]
                if line[leadingBound..<link.range.lowerBound].allSatisfy(\.isWhitespace) {
                    removed.insert(index)
                    leadingBound = link.range.upperBound
                } else {
                    break
                }
            }

            var rebuilt = ""
            var cursor = line.startIndex
            for (index, link) in bangLinks.enumerated() {
                rebuilt.append(contentsOf: line[cursor..<link.range.lowerBound])
                if !removed.contains(index) {
                    rebuilt.append(link.label.trimmingCharacters(in: .whitespacesAndNewlines))
                }
                cursor = link.range.upperBound
            }
            rebuilt.append(contentsOf: line[cursor..<line.endIndex])
            if removed.contains(bangLinks.count - 1) {
                while rebuilt.last?.isWhitespace == true {
                    rebuilt.removeLast()
                }
            }
            if removed.contains(0) {
                while rebuilt.first?.isWhitespace == true {
                    rebuilt.removeFirst()
                }
            }
            keptLines.append(rebuilt)
        }

        while let first = keptLines.first, first.allSatisfy(\.isWhitespace) {
            keptLines.removeFirst()
        }
        while let last = keptLines.last, last.allSatisfy(\.isWhitespace) {
            keptLines.removeLast()
        }
        var collapsed: [String] = []
        var previousBlank = false
        for line in keptLines {
            let blank = line.allSatisfy(\.isWhitespace)
            if blank && previousBlank { continue }
            collapsed.append(blank ? "" : line)
            previousBlank = blank
        }
        return collapsed.joined(separator: "\n")
    }

    /// Formats a 140-character thread `last_preview` so Markdown `/files/` image links show
    /// cleanly in the conversation list instead of raw 64-hex paths.
    static func previewText(_ text: String) -> String {
        guard text.contains("](/files/") else { return text }
        let links = markdownFileLinks(in: text).filter(\.isImage)
        let imageEntries: [ChatFileEntry] = links.map { link in
            let label = link.label.trimmingCharacters(in: .whitespacesAndNewlines)
            let name = label.isEmpty ? "photo.jpg" : label
            return ChatFileEntry(
                id: link.id,
                name: name,
                agentID: "",
                size: 0,
                createdAt: "",
                date: nil,
                mediaType: FileKind.imageMediaType(forName: name) ?? "image/jpeg"
            )
        }
        var working = imageEntries.isEmpty ? text : cleanedMessageBody(text, files: imageEntries)
        var truncatedLabel: String?
        if let bangRange = working.range(of: "![", options: .backwards),
           let marker = working.range(of: "](/files/", range: bangRange.upperBound..<working.endIndex),
           !working[bangRange.upperBound..<marker.lowerBound].contains("\n") {
            let suffix = working[marker.upperBound...]
            if suffix.allSatisfy({ $0.isASCII && $0.isHexDigit }) {
                let rawLabel = working[bangRange.upperBound..<marker.lowerBound]
                    .trimmingCharacters(in: .whitespacesAndNewlines)
                truncatedLabel = rawLabel.isEmpty ? "photo.jpg" : rawLabel
                working = String(working[..<bangRange.lowerBound])
                    .trimmingCharacters(in: .whitespacesAndNewlines)
            }
        }
        if !working.isEmpty {
            return working
        }
        if let name = imageEntries.first?.name ?? truncatedLabel {
            return "Photo · " + name
        }
        return text
    }

    private struct MarkdownFileLink {
        var range: Range<String.Index>
        var isImageSyntax: Bool
        var label: String
        var id: String

        var isImage: Bool {
            isImageSyntax || FileKind.imageMediaType(forName: label) != nil
        }
    }

    private static func sliceOutside(links: [MarkdownFileLink], in text: String) -> String {
        var out = ""
        var cursor = text.startIndex
        for link in links {
            out.append(contentsOf: text[cursor..<link.range.lowerBound])
            cursor = link.range.upperBound
        }
        out.append(contentsOf: text[cursor..<text.endIndex])
        return out
    }

    private static func markdownFileLinks(in text: String) -> [MarkdownFileLink] {
        guard text.utf8.count >= 74, text.contains("/files/") else { return [] }
        var found: [MarkdownFileLink] = []
        var cursor = text.startIndex
        while cursor < text.endIndex {
            let ch = text[cursor]
            if ch == "!" {
                let next = text.index(after: cursor)
                if next < text.endIndex, text[next] == "[",
                   let match = parseMarkdownFileLink(
                       in: text, from: cursor, openBracket: next, isImageSyntax: true
                   ) {
                    found.append(match)
                    cursor = match.range.upperBound
                    continue
                }
            } else if ch == "[",
                      let match = parseMarkdownFileLink(
                          in: text, from: cursor, openBracket: cursor, isImageSyntax: false
                      ) {
                found.append(match)
                cursor = match.range.upperBound
                continue
            }
            cursor = text.index(after: cursor)
        }
        return found
    }

    private static func parseMarkdownFileLink(
        in text: String,
        from start: String.Index,
        openBracket: String.Index,
        isImageSyntax: Bool
    ) -> MarkdownFileLink? {
        var scan = text.index(after: openBracket)
        var closeBracket: String.Index?
        while scan < text.endIndex {
            let ch = text[scan]
            if ch == "\n" || ch == "\r" || ch == "[" {
                return nil
            }
            if ch == "]" {
                closeBracket = scan
                break
            }
            scan = text.index(after: scan)
        }
        guard let closeBracket else { return nil }
        let openParen = text.index(after: closeBracket)
        guard openParen < text.endIndex, text[openParen] == "(" else { return nil }
        let targetStart = text.index(after: openParen)
        guard text[targetStart...].hasPrefix("/files/") else { return nil }
        let idStart = text.index(targetStart, offsetBy: 7)
        var idEnd = idStart
        var digits = 0
        while digits < 64, idEnd < text.endIndex, text[idEnd].isASCII, text[idEnd].isHexDigit {
            idEnd = text.index(after: idEnd)
            digits += 1
        }
        guard digits == 64, idEnd < text.endIndex, text[idEnd] == ")" else { return nil }
        let id = String(text[idStart..<idEnd]).lowercased()
        guard FileStore.isFileID(id) else { return nil }
        let label = String(text[text.index(after: openBracket)..<closeBracket])
        return MarkdownFileLink(
            range: start..<text.index(after: idEnd),
            isImageSyntax: isImageSyntax,
            label: label,
            id: id
        )
    }
}

/// Why a file cannot be shown, in words for the owner.
enum FileError: Error, LocalizedError, Sendable {
    case notConnected
    case notArrived
    case notFetched
    case mismatch
    case notSaved

    var errorDescription: String? {
        switch self {
        case .notConnected:
            return "This phone is not connected."
        case .notArrived:
            return "This file has not arrived on this phone yet. Try again in a moment."
        case .notFetched:
            return "This file could not be downloaded. Check your connection, then try again."
        case .mismatch:
            return "This file did not match what your Mac saved, so it is not shown."
        case .notSaved:
            return "This file could not be saved on this phone. Check the free space, then try again."
        }
    }
}

enum FileStore {
    static func index(session: PhoneSession, database: String) async throws -> FileIndex {
        try await session.run { node in
            guard let record = try PhoneSession.fetch(
                node,
                database: database,
                schema: FileSchema.file,
                hash: FileSchema.indexHash,
                range: FileSchema.indexRange
            ) else { return FileIndex() }
            let fields = Fields(json: record.json)
            var index = FileIndex()
            var seen = Set<String>()
            for value in (fields.nested("files_json") as? [Any]) ?? [] {
                guard let item = value as? [String: Any],
                      let id = item["id"] as? String, isFileID(id), !seen.contains(id)
                else { continue }
                seen.insert(id)
                let name = (item["name"] as? String) ?? ""
                let createdAt = (item["created_at"] as? String) ?? ""
                index.entries.append(ChatFileEntry(
                    id: id,
                    name: name.isEmpty ? "file" : name,
                    agentID: (item["agent_id"] as? String) ?? "",
                    size: byteCount(item["size"]) ?? 0,
                    createdAt: createdAt,
                    date: ChatTime.parse(createdAt),
                    mediaType: (item["media_type"] as? String) ?? ""
                ))
            }
            index.total = max(byteCount(fields.object["total"]) ?? 0, index.entries.count)
            return index
        }
    }

    /// Fetch a file's original, check it against its file record and cache it. Bytes that
    /// fail the check are never written. It all runs in one visit to the core thread, so a
    /// phone that is discarded meanwhile removes the cached copy afterwards.
    static func fetch(session: PhoneSession, database: String, entry: ChatFileEntry) async throws -> URL {
        try await session.run { node in
            let found: PhoneRecord?
            do {
                found = try PhoneSession.fetch(
                    node, database: database, schema: FileSchema.file, hash: FileSchema.fileHash, range: entry.id
                )
            } catch {
                throw PhoneError(FileError.notFetched.localizedDescription)
            }
            guard let found else { throw PhoneError(FileError.notArrived.localizedDescription) }
            let fields = Fields(json: found.json)
            let data: Data
            do {
                data = try node.readOriginal(
                    database: database, schema: FileSchema.file, hash: FileSchema.fileHash, range: entry.id
                )
            } catch {
                throw PhoneError(FileError.notFetched.localizedDescription)
            }
            let digest = SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
            guard byteCount(fields.object["size"]) == data.count, fields.string("sha256").lowercased() == digest else {
                throw PhoneError(FileError.mismatch.localizedDescription)
            }
            do {
                return try FileCache.write(data, for: entry)
            } catch {
                throw PhoneError(FileError.notSaved.localizedDescription)
            }
        }
    }

    /// Maximum byte length of an inline file attached to a record (`MAX_INLINE_FILE_BYTES`).
    static let maxInlineBytes = 64 * 1024

    /// The deterministic company file id (`Document::id` in `src/files/mod.rs`) for a file
    /// saved under `"owner"`.
    static func ownerFileID(name: String, bytes: Data) -> String {
        let contentDigest = SHA256.hash(data: bytes).map { String(format: "%02x", $0) }.joined()
        var hasher = SHA256()
        hasher.update(data: Data("owner".utf8))
        hasher.update(data: Data([0]))
        hasher.update(data: Data(name.utf8))
        hasher.update(data: Data([0]))
        hasher.update(data: Data(contentDigest.utf8))
        return hasher.finalize().map { String(format: "%02x", $0) }.joined()
    }

    static func isFileID(_ id: String) -> Bool {
        id.utf8.count == 64 && id.utf8.allSatisfy { (48...57).contains($0) || (97...102).contains($0) }
    }

    /// A decimal string or a JSON number that is not negative.
    private static func byteCount(_ value: Any?) -> Int? {
        let number: Int?
        switch value {
        case let text as String:
            number = Int(text.trimmingCharacters(in: .whitespacesAndNewlines))
        case let real as NSNumber:
            number = Int(exactly: real.doubleValue)
        default:
            number = nil
        }
        guard let number, number >= 0 else { return nil }
        return number
    }
}

/// Fetched files, in `Caches/files/<id>/<name>`. The system may empty it at any time.
enum FileCache {
    private static func root() throws -> URL {
        try FileManager.default
            .url(for: .cachesDirectory, in: .userDomainMask, appropriateFor: nil, create: true)
            .appendingPathComponent("files", isDirectory: true)
    }

    private static func location(for entry: ChatFileEntry) throws -> URL {
        guard FileStore.isFileID(entry.id) else { throw FileError.notSaved }
        return try root()
            .appendingPathComponent(entry.id, isDirectory: true)
            .appendingPathComponent(safeName(entry.name, mediaType: entry.mediaType), isDirectory: false)
    }

    private static func existingFile(in directory: URL) -> (url: URL, size: Int)? {
        guard let items = try? FileManager.default.contentsOfDirectory(
            at: directory,
            includingPropertiesForKeys: [.fileSizeKey, .isRegularFileKey],
            options: [.skipsHiddenFiles]
        ) else { return nil }
        for url in items {
            if let values = try? url.resourceValues(forKeys: [.fileSizeKey, .isRegularFileKey]),
               values.isRegularFile == true,
               let size = values.fileSize, size > 0 {
                return (url, size)
            }
        }
        return nil
    }

    static func cachedSize(id: String, name: String, mediaType: String) -> Int? {
        guard FileStore.isFileID(id), let root = try? root() else { return nil }
        let dir = root.appendingPathComponent(id, isDirectory: true)
        let preferred = dir.appendingPathComponent(safeName(name, mediaType: mediaType), isDirectory: false)
        if let values = try? preferred.resourceValues(forKeys: [.fileSizeKey, .isRegularFileKey]),
           values.isRegularFile == true,
           let size = values.fileSize, size > 0 {
            return size
        }
        return existingFile(in: dir)?.size
    }

    /// The cached copy, when it is there with the listed size, or any non-empty cached copy
    /// under the immutable id when its index entry has not arrived yet.
    static func cached(_ entry: ChatFileEntry) -> URL? {
        if let url = try? location(for: entry),
           let values = try? url.resourceValues(forKeys: [.fileSizeKey, .isRegularFileKey]),
           values.isRegularFile == true,
           let size = values.fileSize,
           entry.size > 0 ? size == entry.size : (entry.createdAt.isEmpty ? size > 0 : size == 0) {
            return url
        }
        if entry.size == 0, entry.createdAt.isEmpty,
           FileStore.isFileID(entry.id),
           let dir = try? root().appendingPathComponent(entry.id, isDirectory: true),
           let found = existingFile(in: dir) {
            return found.url
        }
        return nil
    }

    static func write(_ data: Data, for entry: ChatFileEntry) throws -> URL {
        let url = try location(for: entry)
        try FileManager.default.createDirectory(
            at: url.deletingLastPathComponent(), withIntermediateDirectories: true
        )
        try data.write(to: url, options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
        return url
    }

    static func removeAll() {
        if let root = try? root() {
            try? FileManager.default.removeItem(at: root)
        }
    }

    /// A file name that is one path component: no separators, no control characters, no
    /// leading dots, and short enough for the file system. A name without an extension gets
    /// the one of its media type, which tells QuickLook what it is.
    static func safeName(_ name: String, mediaType: String) -> String {
        var scalars = String.UnicodeScalarView()
        for scalar in name.unicodeScalars {
            if scalar == "/" || scalar == "\\" || scalar == ":" {
                scalars.append("-")
            } else if !CharacterSet.controlCharacters.contains(scalar) {
                scalars.append(scalar)
            }
        }
        var clean = String(scalars)
        while let first = clean.first, first == "." || first.isWhitespace {
            clean.removeFirst()
        }
        while clean.last?.isWhitespace == true {
            clean.removeLast()
        }
        if clean.isEmpty {
            clean = "file"
        }
        var ext = (clean as NSString).pathExtension
        var stem = (clean as NSString).deletingPathExtension
        if ext.utf8.count > 20 {
            stem = clean
            ext = ""
        }
        if ext.isEmpty {
            ext = mediaType == "text/markdown"
                ? "md"
                : UTType(mimeType: mediaType)?.preferredFilenameExtension ?? ""
            if mediaType == "application/octet-stream" { ext = "" }
        }
        while stem.utf8.count > 180 {
            stem.removeLast()
        }
        return ext.isEmpty ? stem : stem + "." + ext
    }
}
