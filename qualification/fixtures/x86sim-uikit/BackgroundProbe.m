#import "BackgroundProbe.h"
#import <dispatch/dispatch.h>
#import <unistd.h>

#if __has_include(<UIKit/UIKit.h>)
#import <UIKit/UIKit.h>
#else
typedef NSUInteger UIBackgroundTaskIdentifier;
extern const UIBackgroundTaskIdentifier UIBackgroundTaskInvalid;
typedef NS_ENUM(NSInteger, UIApplicationState) {
    UIApplicationStateActive, UIApplicationStateInactive, UIApplicationStateBackground
};
@interface UIApplication : NSObject
+ (UIApplication *)sharedApplication;
@property(nonatomic, readonly) UIApplicationState applicationState;
- (UIBackgroundTaskIdentifier)beginBackgroundTaskWithName:(NSString *)name expirationHandler:(void (^)(void))handler;
- (void)endBackgroundTask:(UIBackgroundTaskIdentifier)identifier;
@end
#endif

@interface QualificationBackgroundProbe ()
@property(nonatomic, copy) NSString *documents;
@property(nonatomic, copy) NSString *nonce;
@property(nonatomic, copy) void (^showStatus)(NSString *);
@property(nonatomic, strong) NSMutableArray<NSDictionary *> *events;
@property(nonatomic) UIBackgroundTaskIdentifier task;
@property(nonatomic) BOOL entered;
@property(nonatomic) BOOL completed;
@property(nonatomic) BOOL resumed;
@property(nonatomic) BOOL checkingActivation;
@end

@implementation QualificationBackgroundProbe
- (instancetype)initWithDocuments:(NSString *)documents showStatus:(void (^)(NSString *))showStatus {
    self = [super init];
    if (self) {
        _documents = [documents copy];
        _nonce = [NSProcessInfo.processInfo.environment[@"QUALIFICATION_BACKGROUND_NONCE"] copy];
        _showStatus = [showStatus copy];
        _events = [NSMutableArray new];
        _task = UIBackgroundTaskInvalid;
    }
    return self;
}

- (void)record:(NSString *)event {
    [self.events addObject:@{
        @"event": event,
        @"uptime_seconds": @(NSProcessInfo.processInfo.systemUptime),
        @"application_state": @(UIApplication.sharedApplication.applicationState),
    }];
    NSDictionary *value = @{@"pid": @(getpid()), @"nonce": self.nonce, @"events": self.events};
    NSData *json = [NSJSONSerialization dataWithJSONObject:value options:NSJSONWritingPrettyPrinted error:NULL];
    NSString *path = [self.documents stringByAppendingPathComponent:@"background-observations.json"];
    if (![json writeToFile:path atomically:YES]) NSLog(@"Could not write the background observations");
}

- (void)endTask {
    if (self.task == UIBackgroundTaskInvalid) return;
    [UIApplication.sharedApplication endBackgroundTask:self.task];
    self.task = UIBackgroundTaskInvalid;
}

- (void)verifyActivationBefore:(NSTimeInterval)deadline {
    if (UIApplication.sharedApplication.applicationState != UIApplicationStateActive) {
        if (NSProcessInfo.processInfo.systemUptime >= deadline) {
            self.checkingActivation = NO;
            [self record:@"activation-timeout"];
        } else {
            dispatch_after(dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC / 4), dispatch_get_main_queue(), ^{
                [self verifyActivationBefore:deadline];
            });
        }
        return;
    }
    self.checkingActivation = NO;
    if (self.completed && !self.resumed) {
        self.resumed = YES;
        self.showStatus(@"Background work resumed");
        [self record:@"active-after-background"];
        return;
    }
    if (self.events.count != 0) return;

    __weak QualificationBackgroundProbe *weakSelf = self;
    self.task = [UIApplication.sharedApplication beginBackgroundTaskWithName:@"Qualification file commit"
        expirationHandler:^{
            QualificationBackgroundProbe *probe = weakSelf;
            [probe record:@"expired"];
            [probe endTask];
        }];
    [self record:self.task == UIBackgroundTaskInvalid ? @"assertion-unavailable" : @"assertion-acquired"];
}

- (void)didBecomeActive {
    if (self.nonce.length == 0 || self.checkingActivation || self.resumed) return;
    if (self.events.count != 0 && !self.completed) return;
    self.checkingActivation = YES;
    [self verifyActivationBefore:NSProcessInfo.processInfo.systemUptime + 15];
}

- (void)didEnterBackground {
    if (self.task == UIBackgroundTaskInvalid || self.entered) return;
    self.entered = YES;
    [self record:@"entered-background"];
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 7 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
        if (self.task == UIBackgroundTaskInvalid) return;
        if (UIApplication.sharedApplication.applicationState != UIApplicationStateBackground) {
            [self record:@"foreground-before-commit"];
        } else {
            NSString *path = [self.documents stringByAppendingPathComponent:@"background-payload.txt"];
            NSString *payload = [@"background-payload:" stringByAppendingString:self.nonce];
            self.completed = [payload writeToFile:path atomically:YES encoding:NSUTF8StringEncoding error:NULL];
            [self record:self.completed ? @"payload-committed" : @"payload-write-failed"];
        }
        [self endTask];
    });
}
@end
