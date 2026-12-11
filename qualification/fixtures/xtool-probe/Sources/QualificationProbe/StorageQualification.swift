#if QUALIFICATION_STORAGE
import CryptoKit
import Foundation
import Security
import SQLite3
#if QUALIFICATION_CORE_DATA
import CoreData
#endif

@MainActor
enum StorageQualification {
    private static let payload = Data("abc".utf8)
    private static var recorded = false

    static func record(in documents: URL, phase: String) throws {
        guard !recorded else { return }
        recorded = true
        let defaults = UserDefaults.standard
        let priorLaunches = defaults.integer(forKey: "qualification-storage-launches")
        defaults.set(priorLaunches + 1, forKey: "qualification-storage-launches")

        let file = documents.appendingPathComponent("qualification-payload.txt")
        let priorFileMatches = (try? Data(contentsOf: file)) == payload
        let fileStatus = Result {
            try payload.write(to: file, options: .atomic)
            return try Data(contentsOf: file) == payload
        }

        var summary: [String: Any] = [
            "phase": phase,
            "defaults_before": priorLaunches,
            "defaults_after": defaults.integer(forKey: "qualification-storage-launches"),
            "file_before_matches": priorFileMatches,
            "sha256": SHA256.hash(data: payload).map { String(format: "%02x", $0) }.joined()
        ]
        switch fileStatus {
        case .success(let matched):
            summary["file_round_trip"] = matched
        case .failure(let error):
            summary["file_round_trip"] = false
            summary["file_error_code"] = (error as NSError).code
        }
        summary["sqlite"] = sqliteCounts(at: documents.appendingPathComponent("qualification.sqlite"))
        summary["keychain"] = keychainStatuses(insert: phase == "first")
        #if QUALIFICATION_CORE_DATA
        summary["process_id"] = ProcessInfo.processInfo.processIdentifier
        do {
            summary["core_data"] = try coreDataRoundTrip(at: documents.appendingPathComponent("qualification-core-data.sqlite"))
        } catch {
            let diagnostic = error as NSError
            summary["core_data"] = ["domain": diagnostic.domain, "code": diagnostic.code]
        }
        #endif
        let output = try JSONSerialization.data(withJSONObject: summary, options: [.prettyPrinted, .sortedKeys])
        try output.write(to: documents.appendingPathComponent("qualification-storage.json"), options: .atomic)
    }

    private static func sqliteCounts(at file: URL) -> [String: Int32] {
        var database: OpaquePointer?
        let open = sqlite3_open_v2(file.path, &database, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil)
        defer { sqlite3_close(database) }
        guard open == SQLITE_OK else { return ["open": open] }
        let schema = sqlite3_exec(database, "CREATE TABLE IF NOT EXISTS launches (value TEXT NOT NULL)", nil, nil, nil)
        guard schema == SQLITE_OK else { return ["open": open, "schema": schema] }
        let previous = matchingRows(in: database)
        let insert = sqlite3_exec(database, "INSERT INTO launches VALUES ('abc')", nil, nil, nil)
        return ["open": open, "schema": schema, "insert": insert,
                "rows_before": previous, "rows_after": matchingRows(in: database)]
    }

    private static func matchingRows(in database: OpaquePointer?) -> Int32 {
        var result: OpaquePointer?
        guard sqlite3_prepare_v2(database, "SELECT COUNT(*) FROM launches WHERE value = 'abc'", -1, &result, nil) == SQLITE_OK else {
            return -1
        }
        defer { sqlite3_finalize(result) }
        return sqlite3_step(result) == SQLITE_ROW ? sqlite3_column_int(result, 0) : -1
    }

    #if QUALIFICATION_CORE_DATA
    private static func coreDataRoundTrip(at store: URL) throws -> [String: [String]] {
        let ordinal = NSAttributeDescription()
        ordinal.name = "ordinal"
        ordinal.attributeType = .integer64AttributeType

        let payload = NSAttributeDescription()
        payload.name = "payload"
        payload.attributeType = .stringAttributeType

        let entity = NSEntityDescription()
        entity.name = "LaunchSample"
        entity.managedObjectClassName = NSStringFromClass(NSManagedObject.self)
        entity.properties = [ordinal, payload]

        let model = NSManagedObjectModel()
        model.entities = [entity]
        let coordinator = NSPersistentStoreCoordinator(managedObjectModel: model)
        try coordinator.addPersistentStore(ofType: NSSQLiteStoreType, configurationName: nil, at: store)
        let context = NSManagedObjectContext(concurrencyType: .mainQueueConcurrencyType)
        context.persistentStoreCoordinator = coordinator

        let request = NSFetchRequest<NSManagedObject>(entityName: "LaunchSample")
        request.sortDescriptors = [NSSortDescriptor(key: "ordinal", ascending: true)]
        let before = try context.fetch(request).compactMap { $0.value(forKey: "payload") as? String }

        let record = NSManagedObject(entity: entity, insertInto: context)
        record.setValue(before.count + 1, forKey: "ordinal")
        record.setValue("launch-\(before.count + 1)", forKey: "payload")
        try context.save()
        context.reset()
        let after = try context.fetch(request).compactMap { $0.value(forKey: "payload") as? String }
        return ["before": before, "after": after]
    }
    #endif

    private static func keychainStatuses(insert: Bool) -> [String: Any] {
        var identity: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: "org.ioslinuxqualification.storage",
            kSecAttrAccount as String: "qualification"
        ]
        if let group = ProcessInfo.processInfo.environment["QUALIFICATION_KEYCHAIN_GROUP"] {
            identity[kSecAttrAccessGroup as String] = group
        }
        let query = identity.merging([kSecReturnData as String: true]) { _, second in second }
        var existing: CFTypeRef?
        let before = SecItemCopyMatching(query as CFDictionary, &existing)
        var summary: [String: Any] = ["read_before": before, "matched_before": (existing as? Data) == payload]
        if let group = identity[kSecAttrAccessGroup as String] {
            summary["access_group"] = group
        }
        if insert {
            var attributes = identity
            attributes[kSecValueData as String] = payload
            attributes[kSecAttrAccessible as String] = kSecAttrAccessibleWhenUnlocked
            summary["insert"] = SecItemAdd(attributes as CFDictionary, nil)
        }
        var readback: CFTypeRef?
        summary["read_after"] = SecItemCopyMatching(query as CFDictionary, &readback)
        summary["matched_after"] = (readback as? Data) == payload
        return summary
    }
}
#endif
