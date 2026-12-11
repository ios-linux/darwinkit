//
//  E+CoreDataProperties.swift
//  
//
//  Created by Joshua Warren on 12/3/26.
//
//  This file was automatically generated and should not be edited.
//

public import Foundation
public import CoreData


public typealias ECoreDataPropertiesSet = NSSet

extension E {

    @nonobjc public class func fetchRequest() -> NSFetchRequest<E> {
        return NSFetchRequest<E>(entityName: "E")
    }

    @NSManaged nonisolated public var s: String?
    @NSManaged nonisolated public var n: Int64
    @NSManaged nonisolated public var when: Date?
    @NSManaged nonisolated public var blob: Data?
    @NSManaged nonisolated public var tf: NSData?
    @NSManaged nonisolated public var tf2: NSObject?
    @NSManaged nonisolated public var d: NSDecimalNumber?
    @NSManaged nonisolated public var d2: NSDecimalNumber?
    @NSManaged nonisolated public var f: Float
    @NSManaged nonisolated public var db: NSNumber?
    @NSManaged nonisolated public var b: Bool
    @NSManaged nonisolated public var b2: NSNumber?
    @NSManaged nonisolated public var i16: Int16
    @NSManaged nonisolated public var u: UUID?
    @NSManaged nonisolated public var url: URL?
    @NSManaged nonisolated public var kids: NSOrderedSet?
    @NSManaged nonisolated public var loose: NSSet?
}
// MARK: Generated accessors for kids
extension E {
    @objc(insertObject:inKidsAtIndex:)
    @NSManaged nonisolated public func insertIntoKids(_ value: K, at idx: Int)
    @objc(removeObjectFromKidsAtIndex:)
    @NSManaged nonisolated public func removeFromKids(at idx: Int)
    @objc(insertKids:atIndexes:)
    @NSManaged nonisolated public func insertIntoKids(_ values: [K], at indexes: NSIndexSet)
    @objc(removeKidsAtIndexes:)
    @NSManaged nonisolated public func removeFromKids(at indexes: NSIndexSet)
    @objc(replaceObjectInKidsAtIndex:withObject:)
    @NSManaged nonisolated public func replaceKids(at idx: Int, with value: K)
    @objc(replaceKidsAtIndexes:withKids:)
    @NSManaged nonisolated public func replaceKids(at indexes: NSIndexSet, with values: [K])
    @objc(addKidsObject:)
    @NSManaged nonisolated public func addToKids(_ value: K)
    @objc(removeKidsObject:)
    @NSManaged nonisolated public func removeFromKids(_ value: K)
    @objc(addKids:)
    @NSManaged nonisolated public func addToKids(_ values: NSOrderedSet)
    @objc(removeKids:)
    @NSManaged nonisolated public func removeFromKids(_ values: NSOrderedSet)
}
// MARK: Generated accessors for loose
extension E {
    @objc(addLooseObject:)
    @NSManaged nonisolated public func addToLoose(_ value: K)
    @objc(removeLooseObject:)
    @NSManaged nonisolated public func removeFromLoose(_ value: K)
    @objc(addLoose:)
    @NSManaged nonisolated public func addToLoose(_ values: NSSet)
    @objc(removeLoose:)
    @NSManaged nonisolated public func removeFromLoose(_ values: NSSet)
}
