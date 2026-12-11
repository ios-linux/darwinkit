/* Pure C99/POSIX macOS sample verified in zero-download nosdk mode (aarch64 & x86_64). */
#include <stdint.h>
#include <stdio.h>
#include <mach-o/dyld.h>
#include <uuid/uuid.h>

int main(void) {
    uint32_t size = 0;
    (void)_NSGetExecutablePath(NULL, &size);
    uuid_t u;
    uuid_clear(u);
    printf("HelloMacOSLinux nosdk Mach-O ready (path_len=%u)\n", size);
    return 0;
}
