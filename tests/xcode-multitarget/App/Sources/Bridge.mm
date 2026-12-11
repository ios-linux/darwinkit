// Objective-C++ (xtool#16): std::vector in an Objective-C class, calling the C++ library of the other project
#import "Bridge.h"
#include <corelib.h>
#include <vector>

@implementation Bridge
+ (NSInteger)sumOf:(NSArray<NSNumber *> *)values {
    std::vector<int> v;
    v.reserve(values.count);
    for (NSNumber *n in values) v.push_back(n.intValue);
    return corelib_sum(v.data(), static_cast<int>(v.size()));
}
@end
