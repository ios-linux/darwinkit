#import <Foundation/Foundation.h>

#if __has_include(<UserNotifications/UserNotifications.h>)
#import <UserNotifications/UserNotifications.h>
#else
// The runtime-derived SDK supplies link stubs for this framework.
typedef NSUInteger UNAuthorizationOptions;
typedef NSUInteger UNNotificationPresentationOptions;
enum { UNAuthorizationOptionAlert = 1 << 2, UNAuthorizationOptionProvisional = 1 << 6 };
@class UNNotification, UNNotificationSettings, UNNotificationRequest, UNNotificationTrigger;
@protocol UNUserNotificationCenterDelegate;
@interface UNUserNotificationCenter : NSObject
+ (instancetype)currentNotificationCenter;
@property(weak) id<UNUserNotificationCenterDelegate> delegate;
- (void)getNotificationSettingsWithCompletionHandler:(void (^)(UNNotificationSettings *))completion;
- (void)requestAuthorizationWithOptions:(UNAuthorizationOptions)options completionHandler:(void (^)(BOOL, NSError *))completion;
- (void)addNotificationRequest:(UNNotificationRequest *)request withCompletionHandler:(void (^)(NSError *))completion;
@end
@protocol UNUserNotificationCenterDelegate <NSObject>
@end
@interface UNNotificationSettings : NSObject
@property(readonly) NSInteger authorizationStatus;
@end
@interface UNNotificationContent : NSObject
@property(readonly) NSString *title;
@property(readonly) NSString *body;
@property(readonly) NSDictionary *userInfo;
@end
@interface UNMutableNotificationContent : UNNotificationContent
@property(copy) NSString *title;
@property(copy) NSString *body;
@property(copy) NSDictionary *userInfo;
@end
@interface UNNotificationRequest : NSObject
+ (instancetype)requestWithIdentifier:(NSString *)identifier content:(UNNotificationContent *)content trigger:(UNNotificationTrigger *)trigger;
@property(readonly) UNNotificationTrigger *trigger;
@property(readonly) UNNotificationContent *content;
@end
@interface UNNotification : NSObject
@property(readonly) UNNotificationRequest *request;
@end
#endif

@interface QualificationNotificationProbe : NSObject <UNUserNotificationCenterDelegate>
@property(copy) NSString *documents;
@property(copy) void (^showStatus)(NSString *);
@end

@implementation QualificationNotificationProbe
- (void)save:(NSDictionary *)observation name:(NSString *)name {
    NSData *json = [NSJSONSerialization dataWithJSONObject:observation options:0 error:NULL];
    [json writeToFile:[self.documents stringByAppendingPathComponent:name] atomically:YES];
}

- (void)requestAuthorization:(UNUserNotificationCenter *)center priorStatus:(NSNumber *)priorStatus {
    [self save:@{@"prior_settings_observed": @(priorStatus != nil)} name:@"notification-authorization-request.json"];
    [center requestAuthorizationWithOptions:UNAuthorizationOptionAlert | UNAuthorizationOptionProvisional
                           completionHandler:^(BOOL granted, NSError *error) {
        [self save:@{@"granted": @(granted), @"error": error.localizedDescription ?: @""}
               name:@"notification-authorization-callback.json"];
        [center getNotificationSettingsWithCompletionHandler:^(UNNotificationSettings *after) {
            NSMutableDictionary *observation = [@{@"after": @(after.authorizationStatus),
                @"granted": @(granted), @"error": error.localizedDescription ?: @""} mutableCopy];
            if (priorStatus != nil) observation[@"before"] = priorStatus;
            [self save:observation name:@"notification-authorization.json"];
            if (!granted) return;
            UNMutableNotificationContent *content = [UNMutableNotificationContent new];
            content.title = @"Qualification local";
            content.body = @"Synthetic local notification";
            content.userInfo = @{@"nonce": @"qualification-local-001"};
            UNNotificationRequest *request = [UNNotificationRequest requestWithIdentifier:@"qualification-local"
                                                                                   content:content trigger:nil];
            [center addNotificationRequest:request withCompletionHandler:^(NSError *scheduleError) {
                [self save:@{@"error": scheduleError.localizedDescription ?: @""}
                       name:@"notification-local-schedule.json"];
            }];
        }];
    }];
}

- (void)start {
    UNUserNotificationCenter *center = [UNUserNotificationCenter currentNotificationCenter];
    center.delegate = self;
    [self save:@{@"delegate_installed": @YES} name:@"notification-start.json"];
#if QUALIFICATION_NOTIFICATION_REQUEST_FIRST
    [self requestAuthorization:center priorStatus:nil];
#else
    [center getNotificationSettingsWithCompletionHandler:^(UNNotificationSettings *before) {
        NSNumber *priorStatus = @(before.authorizationStatus);
        [self save:@{@"status": priorStatus} name:@"notification-before.json"];
        [self requestAuthorization:center priorStatus:priorStatus];
    }];
#endif
}

- (void)userNotificationCenter:(UNUserNotificationCenter *)center willPresentNotification:(UNNotification *)notification
         withCompletionHandler:(void (^)(UNNotificationPresentationOptions))completion {
    UNNotificationContent *content = notification.request.content;
    id trigger = notification.request.trigger;
    BOOL remote = [trigger isKindOfClass:NSClassFromString(@"UNPushNotificationTrigger")];
    NSString *stage = remote ? @"push" : @"local";
    [self save:@{@"title": content.title, @"body": content.body, @"remote": @(remote),
                 @"trigger": trigger ? NSStringFromClass([trigger class]) : @"none",
                 @"nonce": content.userInfo[@"nonce"] ?: NSNull.null}
           name:[NSString stringWithFormat:@"notification-%@.json", stage]];
    dispatch_async(dispatch_get_main_queue(), ^{
        self.showStatus([NSString stringWithFormat:@"%@ received", content.title]);
    });
    completion(0);
}
@end

id qualificationStartNotifications(NSString *documents, void (^showStatus)(NSString *)) {
    QualificationNotificationProbe *probe = [QualificationNotificationProbe new];
    probe.documents = documents;
    probe.showStatus = showStatus;
    dispatch_async(dispatch_get_main_queue(), ^{ [probe start]; });
    return probe;
}
