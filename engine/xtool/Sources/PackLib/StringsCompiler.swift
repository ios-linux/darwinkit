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
        if data.starts(with: [0xFE, 0xFF]), let utf16 = String(data: data, encoding: .utf16BigEndian) {
            return utf16
        }
        if data.starts(with: [0xFF, 0xFE]), let utf16 = String(data: data, encoding: .utf16LittleEndian) {
            return utf16
        }
        if let utf8 = String(data: data, encoding: .utf8) {
            return utf8.hasPrefix("\u{FEFF}") ? String(utf8.dropFirst()) : utf8
        }
        throw StringError("Unable to decode .strings file as UTF-8 or UTF-16.")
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
            var hex = ""
            for _ in 0..<4 {
                guard index < text.endIndex else {
                    throw StringError("Incomplete unicode escape in .strings file.")
                }
                hex.append(text[index])
                index = text.index(after: index)
            }
            guard let scalarValue = UInt32(hex, radix: 16), let scalar = UnicodeScalar(scalarValue) else {
                throw StringError("Invalid unicode escape '\\u\(hex)' in .strings file.")
            }
            return String(scalar)
        default:
            return String(esc)
        }
    }
}
