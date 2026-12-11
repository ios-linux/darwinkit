// darwinkit fixture (xtool#20): a prebuilt framework found only through FRAMEWORK_SEARCH_PATHS, imported by the
// Swift bridging header (its precompiled header must see the framework search path) and by Objective-C.
#ifndef VENDOR_H
#define VENDOR_H
#define VENDOR_MAGIC 42
static inline int vendor_magic(void) { return VENDOR_MAGIC; }
#endif
