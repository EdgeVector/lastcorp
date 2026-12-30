import Foundation
import LastDB
import LastDBDevices
import OSLog
import Security

/// The code the Mac shows. It is a secret: it is never logged, and no error message here
/// repeats any part of it. There are two forms, and both are read:
/// - `lastdb-device-v1.`, a code of the Devices app.
/// - `lastcorp-connect-v1.` and the base64url (no padding) of a JSON object with the node
///   seed as hex and the share link of the chat database.
enum ConnectCode {
    static let family = "lastcorp-connect-"
    static let prefix = "lastcorp-connect-v1."

    /// True when the text looks like a connect code of any version.
    static func matches(_ text: String) -> Bool {
        text.trimmingCharacters(in: .whitespacesAndNewlines).hasPrefix(family) || DeviceCode.matches(text)
    }

    static func decode(_ text: String) throws -> DeviceCode {
        let otherVersion = PhoneError("This code is from a different version of LastCorp. Update LastCorp on this phone and on your Mac, then try again.")
        let unreadable = PhoneError("The code could not be read. On your Mac, choose Connect a phone again and scan the new code.")
        let code = text.trimmingCharacters(in: .whitespacesAndNewlines)
        if DeviceCode.matches(code) {
            do {
                return try DeviceCode(code)
            } catch DeviceCode.Problem.tooNew {
                throw otherVersion
            } catch {
                throw unreadable
            }
        }
        guard code.hasPrefix(prefix) else {
            if code.hasPrefix(family) { throw otherVersion }
            throw PhoneError("This is not a LastCorp code. On your Mac, open LastCorp and choose Connect a phone.")
        }
        var encoded = String(code.dropFirst(prefix.count))
            .replacingOccurrences(of: "-", with: "+")
            .replacingOccurrences(of: "_", with: "/")
        while encoded.count % 4 != 0 {
            encoded.append("=")
        }
        guard let data = Data(base64Encoded: encoded),
              let object = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any],
              let seedHex = object["seed"] as? String,
              let seed = bytes(hex: seedHex),
              let link = object["link"] as? String,
              let device = try? DeviceCode(name: "iPhone", seed: seed, database: PhoneSession.databaseName, link: link)
        else { throw unreadable }
        return device
    }

    /// Lowercase hex to bytes, or nil.
    private static func bytes(hex: String) -> Data? {
        let digits = Array(hex.utf8)
        guard digits.count % 2 == 0 else { return nil }
        var data = Data(capacity: digits.count / 2)
        var index = 0
        while index < digits.count {
            guard let high = nibble(digits[index]), let low = nibble(digits[index + 1]) else { return nil }
            data.append(high << 4 | low)
            index += 2
        }
        return data
    }

    private static func nibble(_ digit: UInt8) -> UInt8? {
        switch digit {
        case UInt8(ascii: "0")...UInt8(ascii: "9"):
            return digit - UInt8(ascii: "0")
        case UInt8(ascii: "a")...UInt8(ascii: "f"):
            return digit - UInt8(ascii: "a") + 10
        default:
            return nil
        }
    }
}

/// The node seed in the Keychain: this device only, never synced, readable after the
/// first unlock. It is the only place the seed is kept.
struct PhoneSeedStore: SeedStore {
    private var query: [String: Any] {
        [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: (Bundle.main.bundleIdentifier ?? "LastCorp") + ".node",
            kSecAttrAccount as String: "seed",
            kSecAttrSynchronizable as String: false,
        ]
    }

    /// The stored seed, or nil when this phone has none.
    func load() throws -> Data? {
        var find = query
        find[kSecReturnData as String] = true
        find[kSecMatchLimit as String] = kSecMatchLimitOne
        var found: CFTypeRef?
        let status = SecItemCopyMatching(find as CFDictionary, &found)
        if status == errSecItemNotFound {
            return nil
        }
        guard status == errSecSuccess, let seed = found as? Data, seed.count == 32 else {
            throw PhoneError("The Keychain did not return this phone's key (status \(status)).")
        }
        return seed
    }

    /// Replace the stored seed.
    func save(_ seed: Data) throws {
        let updated = SecItemUpdate(query as CFDictionary, [kSecValueData as String: seed] as CFDictionary)
        if updated == errSecSuccess { return }
        guard updated == errSecItemNotFound else {
            throw PhoneError("The Keychain did not update this phone's key (status \(updated)).")
        }
        var item = query
        item[kSecValueData as String] = seed
        item[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        let status = SecItemAdd(item as CFDictionary, nil)
        guard status == errSecSuccess else {
            throw PhoneError("The Keychain did not store this phone's key (status \(status)).")
        }
    }

    func delete() throws {
        let status = SecItemDelete(query as CFDictionary)
        guard status == errSecSuccess || status == errSecItemNotFound else {
            throw PhoneError("The Keychain did not remove this phone's key (status \(status)).")
        }
    }
}

/// How long a scan took, step by step. The last one is kept on this phone and holds only
/// seconds. A connect that stops, or that goes on after a restart, is not measured.
struct ConnectTiming {
    /// What the app shows while it connects.
    struct Moment: Equatable {
        let stage: AppModel.Stage
        let step: AppModel.ConnectStep
        let stopped: Bool
    }

    private static let key = "lastcorp.connect.timing"
    private static let log = Logger(subsystem: Bundle.main.bundleIdentifier ?? "LastCorp", category: "connect")

    /// The last measured connect as one line, or nil.
    static var last: String? {
        UserDefaults.standard.string(forKey: key)
    }

    private var starts: [(step: AppModel.ConnectStep, at: ContinuousClock.Instant)] = []

    mutating func note(_ moment: Moment) {
        let now = ContinuousClock.now
        if moment.stage == .ready, let first = starts.first {
            let ends = starts.dropFirst().map(\.at) + [now]
            let steps = zip(starts, ends).map { start, end in
                "\(Self.name(start.step)) \(Self.seconds(start.at.duration(to: end)))"
            }
            let line = "\(Self.seconds(first.at.duration(to: now))) (\(steps.joined(separator: ", ")))"
            UserDefaults.standard.set(line, forKey: Self.key)
            Self.log.notice("Connected in \(line, privacy: .public)")
        }
        guard moment.stage == .connecting, !moment.stopped else {
            starts = []
            return
        }
        if let current = starts.last {
            if current.step != moment.step { starts.append((moment.step, now)) }
        } else if moment.step == .found {
            starts.append((moment.step, now))
        }
    }

    private static func name(_ step: AppModel.ConnectStep) -> String {
        switch step {
        case .found: return "start"
        case .download: return "download"
        case .finish: return "finish"
        }
    }

    private static func seconds(_ duration: Duration) -> String {
        duration.formatted(.units(allowed: [.seconds], width: .narrow, fractionalPart: .show(length: 1)))
    }
}
