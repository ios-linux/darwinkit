//
//  Generated file. Do not edit.
//

#import "GeneratedPluginRegistrant.h"

#if __has_include(<hello_objc/HelloObjcPlugin.h>)
#import <hello_objc/HelloObjcPlugin.h>
#else
@import hello_objc;
#endif

#if __has_include(<hello_pod/HelloPodPlugin.h>)
#import <hello_pod/HelloPodPlugin.h>
#else
@import hello_pod;
#endif

#if __has_include(<hello_swift/HelloSwiftPlugin.h>)
#import <hello_swift/HelloSwiftPlugin.h>
#else
@import hello_swift;
#endif

@implementation GeneratedPluginRegistrant

+ (void)registerWithRegistry:(NSObject<FlutterPluginRegistry>*)registry {
  [HelloObjcPlugin registerWithRegistrar:[registry registrarForPlugin:@"HelloObjcPlugin"]];
  [HelloPodPlugin registerWithRegistrar:[registry registrarForPlugin:@"HelloPodPlugin"]];
  [HelloSwiftPlugin registerWithRegistrar:[registry registrarForPlugin:@"HelloSwiftPlugin"]];
}

@end
