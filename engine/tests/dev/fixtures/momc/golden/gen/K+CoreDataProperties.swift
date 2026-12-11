//
//  K+CoreDataProperties.swift
//  
//
//  Created by Joshua Warren on 12/3/26.
//
//  This file was automatically generated and should not be edited.
//

public import Foundation
public import CoreData


public typealias KCoreDataPropertiesSet = NSSet

extension K {

    @nonobjc public class func fetchRequest() -> NSFetchRequest<K> {
        return NSFetchRequest<K>(entityName: "K")
    }

    @NSManaged nonisolated public var parent: E?

}
