// 
// GeneratedStringSymbols_Localizable.swift
// Auto-Generated symbols for localized strings defined in “Localizable.xcstrings”.
// 

import Foundation

#if SWIFT_PACKAGE
private nonisolated let resourceBundle = Foundation.Bundle.module
@available(macOS 13, iOS 16, tvOS 16, watchOS 9, *)
private nonisolated let resourceBundleDescription = LocalizedStringResource.BundleDescription.atURL(resourceBundle.bundleURL)
#else

private class ResourceBundleClass {}
@available(macOS 13, iOS 16, tvOS 16, watchOS 9, *)
private nonisolated let resourceBundleDescription = LocalizedStringResource.BundleDescription.forClass(ResourceBundleClass.self)
#endif

@available(macOS 13, iOS 16, tvOS 16, watchOS 9, *)
nonisolated extension LocalizedStringResource {
    /**
     Localized string for key “CANCEL” in table “Localizable.xcstrings”.
     */
    static func cancel(countX: Int32, items: Int32) -> LocalizedStringResource {
        LocalizedStringResource("CANCEL", defaultValue: "\(countX, specifier: "%zz")\(items, specifier: "%d")", table: "Localizable", bundle: resourceBundleDescription)
    }

    /**
     Localized string for key “日本語” in table “Localizable.xcstrings”.
     */
    static func 日本語(9lives: Int32) -> LocalizedStringResource {
        LocalizedStringResource("日本語", defaultValue: "\(9lives, specifier: "%d")", table: "Localizable", bundle: resourceBundleDescription)
    }
}