import Foundation
import XUtils

/// Parses Apple `.strings` files and compiles them to binary property lists on Linux and macOS.
package enum StringsCompiler {
    package static func parse(_ data: Data) throws -> [String: String] {
        let text = try decodeText(data)
        var entries: [String: String] = [:]
        var index = text.startIndex
        while true {
            skipWhitespaceAndComments(in: text, index: &index)
            if index == text.endIndex { break }
            let key = try parseStringToken(in: text, index: &index)
            skipWhitespaceAndComments(in: text, index: &index)
            guard index < text.endIndex, text[index] == "=" else {
                throw StringError("Expected '=' after key '\(key)' in .strings file.")
            }
            index = text.index(after: index)
            skipWhitespaceAndComments(in: text, index: &index)
            let value = try parseStringToken(in: text, index: &index)
            skipWhitespaceAndComments(in: text, index: &index)
            guard index < text.endIndex, text[index] == ";" else {
                throw StringError("Expected ';' after value for key '\(key)' in .strings file.")
            }
            index = text.index(after: index)
            entries[key] = value
        }
        return entries
    }

    package static func compile(
        _ data: Data,
        overrides: [String: String] = [:]
    ) throws -> Data {
        var entries = try parse(data)
        for (key, value) in overrides {
            entries[key] = value
        }
        return try PropertyListSerialization.data(
            fromPropertyList: entries,
            format: .binary,
            options: 0
        )
    }

    private static func decodeText(_ data: Data) throws -> String {
        let decoded: String
        if data.starts(with: [0xFE, 0xFF]), let utf16 = String(data: data.dropFirst(2), encoding: .utf16BigEndian) {
            decoded = utf16
        } else if data.starts(with: [0xFF, 0xFE]), let utf16 = String(data: data.dropFirst(2), encoding: .utf16LittleEndian) {
            decoded = utf16
        } else if let utf8 = String(data: data, encoding: .utf8) {
            decoded = utf8
        } else {
            throw StringError("Unable to decode .strings file as UTF-8 or UTF-16.")
        }
        return decoded.hasPrefix("\u{FEFF}") ? String(decoded.dropFirst()) : decoded
    }

    private static func skipWhitespaceAndComments(in text: String, index: inout String.Index) {
        while index < text.endIndex {
            let ch = text[index]
            if ch.isWhitespace {
                index = text.index(after: index)
                continue
            }
            let next = text.index(after: index)
            if ch == "/", next < text.endIndex, text[next] == "/" {
                index = text.index(after: next)
                while index < text.endIndex && text[index] != "\n" {
                    index = text.index(after: index)
                }
                continue
            }
            if ch == "/", next < text.endIndex, text[next] == "*" {
                index = text.index(after: next)
                while index < text.endIndex {
                    let after = text.index(after: index)
                    if text[index] == "*", after < text.endIndex, text[after] == "/" {
                        index = text.index(after: after)
                        break
                    }
                    index = after
                }
                continue
            }
            break
        }
    }

    private static func parseStringToken(in text: String, index: inout String.Index) throws -> String {
        guard index < text.endIndex else {
            throw StringError("Unexpected end of .strings file.")
        }
        if text[index] == "\"" {
            return try parseQuoted(in: text, index: &index)
        }
        let start = index
        while index < text.endIndex {
            let ch = text[index]
            if ch.isWhitespace || ch == "=" || ch == ";" { break }
            index = text.index(after: index)
        }
        guard start < index else {
            throw StringError("Invalid bare token in .strings file.")
        }
        return String(text[start..<index])
    }

    private static func parseQuoted(in text: String, index: inout String.Index) throws -> String {
        index = text.index(after: index)
        var result = ""
        while index < text.endIndex {
            let ch = text[index]
            index = text.index(after: index)
            if ch == "\"" { return result }
            if ch != "\\" {
                result.append(ch)
                continue
            }
            guard index < text.endIndex else {
                throw StringError("Unterminated escape sequence in .strings file.")
            }
            let esc = text[index]
            index = text.index(after: index)
            result.append(try decodeEscape(esc, in: text, index: &index))
        }
        throw StringError("Unterminated quoted string in .strings file.")
    }

    private static func readHex4(in text: String, index: inout String.Index) throws -> UInt32 {
        var hex = ""
        hex.reserveCapacity(4)
        for _ in 0..<4 {
            guard index < text.endIndex else {
                throw StringError("Incomplete unicode escape in .strings file.")
            }
            hex.append(text[index])
            index = text.index(after: index)
        }
        guard let value = UInt32(hex, radix: 16) else {
            throw StringError("Invalid unicode escape '\\u\(hex)' in .strings file.")
        }
        return value
    }

    private static func decodeEscape(
        _ esc: Character,
        in text: String,
        index: inout String.Index
    ) throws -> String {
        switch esc {
        case "\"": return "\""
        case "\\": return "\\"
        case "n": return "\n"
        case "r": return "\r"
        case "t": return "\t"
        case "U", "u":
            let codeUnit = try readHex4(in: text, index: &index)
            if (0xD800...0xDBFF).contains(codeUnit) {
                guard index < text.endIndex, text[index] == "\\" else {
                    throw StringError(
                        "Unpaired high surrogate '\\u\(String(codeUnit, radix: 16, uppercase: true))' in .strings file."
                    )
                }
                let afterSlash = text.index(after: index)
                guard afterSlash < text.endIndex, text[afterSlash] == "U" || text[afterSlash] == "u" else {
                    throw StringError(
                        "Unpaired high surrogate '\\u\(String(codeUnit, radix: 16, uppercase: true))' in .strings file."
                    )
                }
                index = text.index(after: afterSlash)
                let lowUnit = try readHex4(in: text, index: &index)
                guard (0xDC00...0xDFFF).contains(lowUnit) else {
                    throw StringError(
                        "Invalid low surrogate '\\u\(String(lowUnit, radix: 16, uppercase: true))' in .strings file."
                    )
                }
                let combined = 0x10000 + ((codeUnit - 0xD800) << 10) + (lowUnit - 0xDC00)
                guard let scalar = UnicodeScalar(combined) else {
                    throw StringError("Invalid UTF-16 surrogate pair in .strings file.")
                }
                return String(scalar)
            }
            guard let scalar = UnicodeScalar(codeUnit) else {
                throw StringError(
                    "Invalid unicode escape '\\u\(String(codeUnit, radix: 16, uppercase: true))' in .strings file."
                )
            }
            return String(scalar)
        case "0"..."7":
            var octal = String(esc)
            for _ in 0..<2 {
                guard index < text.endIndex, ("0"..."7").contains(text[index]) else { break }
                octal.append(text[index])
                index = text.index(after: index)
            }
            if let value = UInt32(octal, radix: 8), let scalar = UnicodeScalar(value) {
                return String(scalar)
            }
            return String(esc)
        default:
            return String(esc)
        }
    }
}
