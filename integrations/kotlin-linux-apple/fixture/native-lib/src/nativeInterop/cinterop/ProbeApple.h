#pragma once
@import Foundation;
@import UIKit;
@interface ABIProbe : NSObject
+ (int)transform:(int)value using:(int (^ _Nonnull)(int))operation;
@end
