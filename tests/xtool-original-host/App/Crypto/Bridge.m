#import "Bridge.h"
#import "project.h"
#import <Vendor/Vendor.h>

#if !DARWINKIT_OBJC
#error extraObjCFlags did not reach the Objective-C pass
#endif

@implementation DKBridge
+ (NSInteger)scaled:(NSInteger)value { return value * PROJECT_SCALE; }
+ (NSString *)describe { return [NSString stringWithFormat:@"vendor=%d", vendor_answer()]; }
@end
