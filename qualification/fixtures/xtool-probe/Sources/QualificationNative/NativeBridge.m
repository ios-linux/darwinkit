#import <Foundation/Foundation.h>
#import "QualificationNative.h"

extern int32_t qualificationCppProduct(int32_t left, int32_t right);

int32_t qualificationNativeValue(void) {
    NSNumber *result = [NSNumber numberWithInt:qualificationCppProduct(6, 7)];
    return [result intValue];
}
