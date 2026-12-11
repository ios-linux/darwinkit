/* Clean-room minimal mach-o/dyld.h declarations for Darwin nosdk mode. */
#ifndef _IOS_LINUX_NOSDK_MACHO_DYLD_H
#define _IOS_LINUX_NOSDK_MACHO_DYLD_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

int _NSGetExecutablePath(char *buf, uint32_t *bufsize);
uint32_t _dyld_image_count(void);
const char *_dyld_get_image_name(uint32_t image_index);
intptr_t _dyld_get_image_vmaddr_slide(uint32_t image_index);

#ifdef __cplusplus
}
#endif

#endif
