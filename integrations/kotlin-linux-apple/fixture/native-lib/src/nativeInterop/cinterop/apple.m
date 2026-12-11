#import "ProbeApple.h"
@implementation ABIProbe
+ (int)transform:(int)value using:(int (^)(int))operation {
    NSString *name = NSStringFromClass([UIView class]);
    return operation(value) + (int)name.length;
}
@end
