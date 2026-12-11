#import <Foundation/Foundation.h>

#if __has_include(<LocalAuthentication/LocalAuthentication.h>)
#import <LocalAuthentication/LocalAuthentication.h>
#else
typedef NSInteger LAPolicy;
enum { LAPolicyDeviceOwnerAuthenticationWithBiometrics = 1 };
@interface LAContext : NSObject
@property(readonly) NSInteger biometryType;
- (BOOL)canEvaluatePolicy:(LAPolicy)policy error:(NSError **)error;
- (void)evaluatePolicy:(LAPolicy)policy localizedReason:(NSString *)reason reply:(void (^)(BOOL, NSError *))reply;
@end
#endif

static void save(NSString *documents, NSString *name, NSDictionary *result) {
    NSData *data = [NSJSONSerialization dataWithJSONObject:result options:0 error:NULL];
    [data writeToFile:[documents stringByAppendingPathComponent:name] atomically:YES];
}

id qualificationStartBiometrics(NSString *documents, void (^showStatus)(NSString *)) {
    LAContext *context = [LAContext new];
    NSError *error = nil;
    BOOL canEvaluate = [context canEvaluatePolicy:LAPolicyDeviceOwnerAuthenticationWithBiometrics error:&error];
    save(documents, @"biometric-available.json", @{
        @"available": @(canEvaluate), @"biometry_type": @(context.biometryType),
        @"error_domain": error.domain ?: @"", @"error_code": @(error.code)
    });
    if (!canEvaluate) {
        showStatus(@"Face ID is not available");
        return context;
    }
    dispatch_async(dispatch_get_main_queue(), ^{
        [context evaluatePolicy:LAPolicyDeviceOwnerAuthenticationWithBiometrics
                localizedReason:@"Verify the synthetic simulator fixture" reply:^(BOOL matched, NSError *matchError) {
            save(documents, @"biometric-result.json", @{
                @"matched": @(matched), @"error_domain": matchError.domain ?: @"", @"error_code": @(matchError.code)
            });
            dispatch_async(dispatch_get_main_queue(), ^{
                showStatus(matched ? @"Face ID matched" : @"Face ID did not match");
            });
        }];
        save(documents, @"biometric-requested.json", @{@"requested": @YES});
    });
    return context;
}
