// Objective-C with project header search (HEADER_SEARCH_PATHS -> Core/include) and a prebuilt framework (xtool#20)
#import "Legacy.h"
#import <corelib.h>
#import <Vendor/Vendor.h>

@implementation Legacy
+ (NSString *)describe {
    return [NSString stringWithFormat:@"%s vendor=%d scale=%d", corelib_version(), vendor_magic(), corelib_scale(21)];
}
@end
