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
        } else if type.hasPrefix("image/") {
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
    /// hex characters of an id, with or without `lastcorp-file:` before it.
    func references(in text: String) -> [ChatFileEntry] {
        guard !entries.isEmpty, text.utf8.count >= 64 else { return [] }
        var found: [ChatFileEntry] = []
        var seen = Set<String>()
        var run = ""
        func close() {
            defer { run = "" }
            guard run.utf8.count == 64 else { return }
            let id = run.lowercased()
            guard !seen.contains(id), let entry = entries.first(where: { $0.id == id }) else { return }
            seen.insert(id)
            found.append(entry)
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

    /// The cached copy, when it is there with the listed size.
    static func cached(_ entry: ChatFileEntry) -> URL? {
        guard let url = try? location(for: entry),
              let values = try? url.resourceValues(forKeys: [.fileSizeKey, .isRegularFileKey]),
              values.isRegularFile == true, values.fileSize == entry.size
        else { return nil }
        return url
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
