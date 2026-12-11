// 
// GeneratedStringSymbols_Settings.swift
// Auto-Generated symbols for localized strings defined in “Settings.xcstrings”.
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
    /// Namespace for strings in file “Settings.xcstrings”.
    enum Settings {
        /**
         A comment
         
         Localized string for key “back\slash” in table “Settings.xcstrings”.
         */
        static func backSlash(items: Int32, a: Int32) -> LocalizedStringResource {
            LocalizedStringResource("back\\slash", defaultValue: "\(items, specifier: "%zz")\(a, specifier: "%d")", table: "Settings", bundle: resourceBundleDescription)
        }
    }
}