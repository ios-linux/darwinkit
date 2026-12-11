#import <Foundation/Foundation.h>
#import <UIKit/UIKit.h>
NS_ASSUME_NONNULL_BEGIN
@protocol FlutterPluginRegistrar <NSObject>
@end
@protocol FlutterPlugin <NSObject>
+ (void)registerWithRegistrar:(NSObject<FlutterPluginRegistrar> *)registrar;
@end
@protocol FlutterPluginRegistry <NSObject>
- (nullable NSObject<FlutterPluginRegistrar> *)registrarForPlugin:(NSString *)pluginKey;
@end
@interface FlutterAppDelegate : UIResponder <UIApplicationDelegate, FlutterPluginRegistry>
@property(strong, nonatomic, nullable) UIWindow *window;
@end
NS_ASSUME_NONNULL_END
