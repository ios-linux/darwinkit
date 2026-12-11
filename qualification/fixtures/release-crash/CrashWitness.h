#include <stdint.h>

// Arm the one-shot reporter and return the address of a protected page.
const uint64_t * _Nullable qualification_arm_crash(const char * _Nonnull path,
                                                   const void * _Nonnull app_header);
