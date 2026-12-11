#import <UIKit/UIKit.h>
#import <Security/Security.h>
#import <CommonCrypto/CommonDigest.h>
#include <unistd.h>
#include <stdio.h>

@interface Delegate : UIResponder <UIApplicationDelegate>
@end

@interface SceneDelegate : UIResponder <UIWindowSceneDelegate>
@property(nonatomic, strong) UIWindow *window;
@end

// Synthetic values exist only in memory and in the Keychain.
static NSData *freshValue(void) {
    uint8_t bytes[32];
    arc4random_buf(bytes, sizeof(bytes));
    return [NSData dataWithBytes:bytes length:sizeof(bytes)];
}

static NSString *digest(NSData *data) {
    unsigned char hash[CC_SHA256_DIGEST_LENGTH];
    CC_SHA256(data.bytes, (CC_LONG)data.length, hash);
    NSMutableString *hex = [NSMutableString stringWithCapacity:sizeof(hash) * 2];
    for (NSUInteger i = 0; i < sizeof(hash); i++) [hex appendFormat:@"%02x", hash[i]];
    return hex;
}

static void copyItem(NSDictionary *query, NSMutableDictionary *row, NSString *operation) {
    NSMutableDictionary *request = query.mutableCopy;
    request[(__bridge id)kSecReturnData] = @YES;
    CFTypeRef result = NULL;
    OSStatus status = SecItemCopyMatching((__bridge CFDictionaryRef)request, &result);
    row[operation] = @(status);
    id data = CFBridgingRelease(result);
    if (!status && [data isKindOfClass:NSData.class]) {
        row[[operation stringByAppendingString:@"Digest"]] = digest(data);
    }
}

static void writeAndUpdate(NSDictionary *query, id accessibility, NSMutableDictionary *row) {
    NSData *initial = freshValue();
    NSData *updated = freshValue();
    NSMutableDictionary *item = query.mutableCopy;
    item[(__bridge id)kSecAttrAccessible] = accessibility;
    item[(__bridge id)kSecValueData] = initial;
    row[@"initialDigest"] = digest(initial);
    row[@"updatedDigest"] = digest(updated);
    row[@"add"] = @(SecItemAdd((__bridge CFDictionaryRef)item, NULL));
    copyItem(query, row, @"read");
    NSDictionary *changes = @{(__bridge id)kSecValueData: updated};
    row[@"update"] = @(SecItemUpdate((__bridge CFDictionaryRef)query, (__bridge CFDictionaryRef)changes));
}

static void productionProbe(BOOL available, NSString *group, NSString *foreignGroup) {
    NSFileManager *files = NSFileManager.defaultManager;
    NSURL *dir = [files URLsForDirectory:NSDocumentDirectory inDomains:NSUserDomainMask].firstObject;
    NSURL *first = [dir URLByAppendingPathComponent:@"write.json"];
    BOOL reopen = [files fileExistsAtPath:first.path];
    NSMutableArray *cases = [NSMutableArray array];
    NSDictionary *classes = @{
        @"afterFirstUnlockDeviceOnly": (__bridge id)kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
        @"whenUnlockedDeviceOnly": (__bridge id)kSecAttrAccessibleWhenUnlockedThisDeviceOnly,
        @"whenUnlocked": (__bridge id)kSecAttrAccessibleWhenUnlocked,
    };
    for (NSString *label in classes) {
        for (NSString *mode in @[@"matching", @"omitted"]) {
            NSMutableDictionary *query = [@{
                (__bridge id)kSecClass: (__bridge id)kSecClassGenericPassword,
                (__bridge id)kSecAttrService: @"production.shape.synthetic",
                (__bridge id)kSecAttrAccount: [label stringByAppendingString:mode],
            } mutableCopy];
            if ([mode isEqual:@"matching"]) query[(__bridge id)kSecAttrAccessGroup] = group;
            NSMutableDictionary *row = [@{@"class": label, @"group": mode} mutableCopy];
            if (reopen) {
                copyItem(query, row, @"coldRead");
                row[@"delete"] = @(SecItemDelete((__bridge CFDictionaryRef)query));
                copyItem(query, row, @"afterDelete");
            } else {
                writeAndUpdate(query, classes[label], row);
                if ([mode isEqual:@"matching"]) {
                    NSMutableDictionary *foreign = query.mutableCopy;
                    foreign[(__bridge id)kSecAttrAccessGroup] = foreignGroup;
                    NSMutableDictionary *denied = [NSMutableDictionary dictionary];
                    writeAndUpdate(foreign, classes[label], denied);
                    denied[@"delete"] = @(SecItemDelete((__bridge CFDictionaryRef)foreign));
                    row[@"wrongGroup"] = denied;
                }
            }
            [cases addObject:row];
        }
    }
    NSDictionary *report = @{@"phase": reopen ? @"reopen" : @"write", @"pid": @(getpid()),
                             @"protectedData": @(available), @"bundle": NSBundle.mainBundle.bundleIdentifier,
                             @"accessGroup": group, @"cases": cases};
    NSData *json = [NSJSONSerialization dataWithJSONObject:report options:0 error:nil];
    [json writeToURL:reopen ? [dir URLByAppendingPathComponent:@"reopen.json"] : first atomically:YES];
}

static void runKeychainProbe(UIApplication *app) {
    BOOL protectedData = app.protectedDataAvailable;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
            NSDictionary *info = NSBundle.mainBundle.infoDictionary;
            if (info[@"ProbeGroup"]) {
                productionProbe(protectedData, info[@"ProbeGroup"], info[@"ProbeForeignGroup"]);
                return;
            }
            NSMutableArray *cases = [NSMutableArray array];
            for (NSNumber *explicit in @[@NO, @YES]) {
                NSMutableDictionary *q = [@{
                    (__bridge id)kSecClass: (__bridge id)kSecClassGenericPassword,
                    (__bridge id)kSecAttrService: @"synthetic.keychain.diag",
                    (__bridge id)kSecAttrAccount: NSUUID.UUID.UUIDString,
                } mutableCopy];
                if (explicit.boolValue) {
                    q[(__bridge id)kSecAttrAccessGroup] = @"org.ioslinuxqualification.xtool";
                }
                NSMutableDictionary *add = q.mutableCopy;
                add[(__bridge id)kSecAttrAccessible] = (__bridge id)kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly;
                add[(__bridge id)kSecValueData] = [@"probe" dataUsingEncoding:NSUTF8StringEncoding];
                fprintf(stderr, "group=%d calling add\n", explicit.boolValue);
                OSStatus a = SecItemAdd((__bridge CFDictionaryRef)add, NULL);
                fprintf(stderr, "group=%d add=%d\n", explicit.boolValue, (int)a);
                NSMutableDictionary *read = q.mutableCopy;
                read[(__bridge id)kSecReturnData] = @YES;
                CFTypeRef result = NULL;
                fprintf(stderr, "group=%d calling read\n", explicit.boolValue);
                OSStatus r = SecItemCopyMatching((__bridge CFDictionaryRef)read, &result);
                fprintf(stderr, "group=%d read=%d\n", explicit.boolValue, (int)r);
                if (result) CFRelease(result);
                NSDictionary *changes = @{(__bridge id)kSecValueData: [@"updated" dataUsingEncoding:NSUTF8StringEncoding]};
                OSStatus u = SecItemUpdate((__bridge CFDictionaryRef)q, (__bridge CFDictionaryRef)changes);
                fprintf(stderr, "group=%d calling delete\n", explicit.boolValue);
                OSStatus d = SecItemDelete((__bridge CFDictionaryRef)q);
                fprintf(stderr, "group=%d delete=%d\n", explicit.boolValue, (int)d);
                [cases addObject:@{
                    @"explicitGroup": explicit,
                    @"add": @(a),
                    @"read": @(r),
                    @"delete": @(d),
                    @"update": @(u),
                }];
            }
            NSDictionary *report = @{
                @"protectedData": @(protectedData),
                @"pid": @(getpid()),
                @"cases": cases,
            };
            NSData *json = [NSJSONSerialization dataWithJSONObject:report options:0 error:nil];
            NSURL *dir = [[NSFileManager defaultManager] URLsForDirectory:NSDocumentDirectory inDomains:NSUserDomainMask].firstObject;
            [[NSFileManager defaultManager] createDirectoryAtURL:dir withIntermediateDirectories:YES attributes:nil error:nil];
            [json writeToURL:[dir URLByAppendingPathComponent:@"keychain.json"] atomically:YES];
            NSString *line = [[NSString alloc] initWithData:json encoding:NSUTF8StringEncoding];
            fprintf(stderr, "KEYCHAIN_PROBE_JSON=%s\n", line.UTF8String);
        });
    });
}

@implementation Delegate
- (BOOL)application:(UIApplication *)app didFinishLaunchingWithOptions:(NSDictionary *)options {
    runKeychainProbe(app);
    return YES;
}

- (UISceneConfiguration *)application:(UIApplication *)application
configurationForConnectingSceneSession:(UISceneSession *)connectingSceneSession
                              options:(UISceneConnectionOptions *)options {
    return [[UISceneConfiguration alloc] initWithName:@"Default Configuration"
                                          sessionRole:connectingSceneSession.role];
}
@end

@implementation SceneDelegate
- (void)scene:(UIScene *)scene
willConnectToSession:(UISceneSession *)session
      options:(UISceneConnectionOptions *)connectionOptions {
    if ([scene isKindOfClass:[UIWindowScene class]]) {
        self.window = [[UIWindow alloc] initWithWindowScene:(UIWindowScene *)scene];
        self.window.rootViewController = [UIViewController new];
        [self.window makeKeyAndVisible];
    }
    runKeychainProbe(UIApplication.sharedApplication);
}
@end

int main(int argc, char **argv) {
    @autoreleasepool {
        setvbuf(stderr, NULL, _IONBF, 0);
        fputs("KeychainProbe entered main\n", stderr);
        return UIApplicationMain(argc, argv, nil, NSStringFromClass(Delegate.class));
    }
}
