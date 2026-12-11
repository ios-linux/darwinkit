/* x86Sim xcrt: macOS-only Swift runtime entry points an Xcode tool imports, for running it in a simulator process:
   _stdlib_isOSVersionAtLeastOrVariantVersion (zippered availability): the OS is new enough */
#include <stdbool.h>
bool x_is_at_least_or_variant(long a, long b, long c, long d, long e, long f)
    __asm__("_$ss042_stdlib_isOSVersionAtLeastOrVariantVersiondE0yBi1_Bw_BwBwBwBwBwtF");
bool x_is_at_least_or_variant(long a, long b, long c, long d, long e, long f) { return true; }
#ifdef XCRT_NO_IMPORTANT_USAGE
/* URLResourceValues.volumeAvailableCapacityForImportantUsage: Int64? (unavailable on tvOS / watchOS): nil, and its key */
#include <CoreFoundation/CoreFoundation.h>
struct x_opt_int64 { long long value; long long none; };
struct x_opt_int64 x_important_usage(void)
    __asm__("_$s10Foundation17URLResourceValuesV40volumeAvailableCapacityForImportantUsages5Int64VSgvg");
struct x_opt_int64 x_important_usage(void) { struct x_opt_int64 r = {0, 1}; return r; }
const CFStringRef x_important_usage_key __asm__("_NSURLVolumeAvailableCapacityForImportantUsageKey") =
    CFSTR("NSURLVolumeAvailableCapacityForImportantUsageKey");
#endif
