#import <Probe/Probe.h>
#include <stdio.h>
int main(void) {
    @autoreleasepool {
        int result = [ProbeConsumerKt probe];
        if (result != 27) return 1;
        puts("XTOOL_PROBE=27");
    }
    return 0;
}
