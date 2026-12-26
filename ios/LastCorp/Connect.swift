import Foundation
import LastDB
import Security

/// The code the Mac shows: `lastcorp-connect-v1.` and the base64url (no padding) of a JSON
/// object with the node seed and the share link of the chat database. It is a secret. It
/// is never logged, and no error message here repeats any part of it.
struct ConnectCode {
    static let family = "lastcorp-connect-"
    static let prefix = "lastcorp-connect-v1."

    /// The 32 bytes this phone's node key is made from.
    var seed: Data
    var link: String

    /// True when the text looks like a connect code of any version.
    static func matches(_ text: String) -> Bool {
        text.trimmingCharacters(in: .whitespacesAndNewlines).hasPrefix(family)
    }

    static func decode(_ text: String) throws -> ConnectCode {
        let code = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard code.hasPrefix(prefix) else {
            if code.hasPrefix(family) {
                throw PhoneError("This code is from a different version of LastCorp. Update LastCorp on this phone and on your Mac, then try again.")
            }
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
              let seed = bytes(hex: seedHex), seed.count == 32,
              let link = object["link"] as? String, !link.isEmpty
        else {
            throw PhoneError("The code could not be read. On your Mac, choose Connect a phone again and scan the new code.")
        }
        return ConnectCode(seed: seed, link: link)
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
///
/// Service, account and accessibility match every previous LastCorp install, so existing
/// phones keep their node key across the LastDB Swift SDK migration. Do not switch to the
/// SDK's default `KeychainSeedStore` (different service/account and unlock policy).
struct PhoneSeedStore: LastDB.SeedStore {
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
        guard seed.count == 32 else {
            throw PhoneError("The Keychain did not store this phone's key (invalid length).")
        }
        SecItemDelete(query as CFDictionary)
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

/// Static helpers kept for call sites that opened and discarded the phone before the SDK.
enum SeedStore {
    private static let store = PhoneSeedStore()

    static func load() throws -> Data? { try store.load() }
    static func save(_ seed: Data) throws { try store.save(seed) }
    static func delete() { try? store.delete() }
}
