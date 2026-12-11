// The scene life cycle for apps whose windowing library still makes its windows the pre-iOS 13 way
// (-[UIWindow initWithFrame:] + makeKeyAndVisible, as winit 0.30 does): iOS 27 launches an app built with its SDK only
// when it adopts scenes, and a window that belongs to no scene is never shown.
//
// x86sim dev's Rust build (core dev/build/rust.rs) links this object into such an app and names RustSceneAdapter as the scene delegate in the Info.plist.
//
// These libraries make their windows when the app has finished launching, which under scenes is before the first
// scene connects. A window without a scene has no place on a screen: UIKit converts its bounds to the screen's
// coordinates as an empty rect, and both tao and winit size their root view from that conversion when they make the
// window (tao 0.34 left a web view 0x0, which its autoresizing mask then grew back into a strip a third of the screen
// wide). So the library's launch handling is held until the first scene connects, as tao 0.37 does itself: the app
// delegate's application:didFinishLaunchingWithOptions: (tao) and the app's own block observers of
// UIApplicationDidFinishLaunchingNotification (winit). Its windows then join the scene as they are made.
// A window made earlier still (before UIApplicationMain) waits and is attached when the scene connects.
// The rest of the library's lifecycle keeps working: UIKit still posts the UIApplication notifications (did become
// active, ...) that winit observes, and the scene's activation callbacks are passed on to the app delegate's
// applicationDidBecomeActive: & co., which UIKit no longer calls under scenes (tao before 0.37 waits for those).
#import <UIKit/UIKit.h>
#import <dlfcn.h>
#import <objc/runtime.h>

static NSHashTable<UIWindow *> *rsa_waiting;
static __weak UIWindowScene *rsa_scene;
static NSMutableArray<void (^)(void)> *rsa_held;  // the launch handling to run when the first scene connects; nil after

@interface RustSceneAdapter : UIResponder <UIWindowSceneDelegate>
@property (strong, nonatomic) UIWindow *window;
@end

static void rsa_attach(UIWindow *w, UIWindowScene *scene) {
  w.windowScene = scene;
  RustSceneAdapter *d = (RustSceneAdapter *)scene.delegate;
  if ([d isKindOfClass:[RustSceneAdapter class]] && !d.window) {
    d.window = w;
  }
}

// Keeps `launch` to run when the first scene connects; NO (not kept) once one has
static BOOL rsa_hold(void (^launch)(void)) {
  [rsa_held addObject:[launch copy]];
  return rsa_held != nil;
}

static void rsa_exchange(Class c, SEL original, SEL adapter) {
  method_exchangeImplementations(class_getInstanceMethod(c, original), class_getInstanceMethod(c, adapter));
}

@interface UIWindow (RustSceneAdapter)
- (instancetype)rsa_initWithFrame:(CGRect)frame;
@end

@implementation UIWindow (RustSceneAdapter)
- (instancetype)rsa_initWithFrame:(CGRect)frame {
  UIWindow *w = [self rsa_initWithFrame:frame];  // the original -initWithFrame: (exchanged in +load)
  if (w && !w.windowScene) {
    UIWindowScene *scene = rsa_scene;
    if (scene) {
      rsa_attach(w, scene);
    } else {
      [rsa_waiting addObject:w];
    }
  }
  return w;
}
@end

// the app delegate's own application:didFinishLaunchingWithOptions:, kept under this name
@interface NSObject (RustSceneAdapter)
- (BOOL)rsa_application:(UIApplication *)app didFinishLaunchingWithOptions:(NSDictionary *)options;
@end

static BOOL rsa_didFinishLaunching(id self, SEL _cmd, UIApplication *app, NSDictionary *options) {
  if (rsa_hold(^{ [self rsa_application:app didFinishLaunchingWithOptions:options]; })) {
    return YES;
  }
  return [self rsa_application:app didFinishLaunchingWithOptions:options];
}

@interface UIApplication (RustSceneAdapter)
- (void)rsa_setDelegate:(id<UIApplicationDelegate>)delegate;
@end

@implementation UIApplication (RustSceneAdapter)
- (void)rsa_setDelegate:(id<UIApplicationDelegate>)delegate {
  Class c = [delegate class];
  SEL launch = @selector(application:didFinishLaunchingWithOptions:), kept = @selector(rsa_application:didFinishLaunchingWithOptions:);
  Method m = class_getInstanceMethod(c, launch);
  if (m && !class_getInstanceMethod(c, kept)) {
    class_addMethod(c, kept, method_getImplementation(m), method_getTypeEncoding(m));
    class_replaceMethod(c, launch, (IMP)rsa_didFinishLaunching, method_getTypeEncoding(m));
  }
  [self rsa_setDelegate:delegate];  // the original -setDelegate:
}
@end

// Whether a block's code is in the app's executable (where this adapter and the Rust library are linked), not in a system framework
static BOOL rsa_in_app(id block) {
  struct { void *isa; int flags, reserved; void *invoke; } *b = (__bridge void *)block;
  Dl_info code, me;
  return dladdr(b->invoke, &code) && dladdr((void *)rsa_in_app, &me) && code.dli_fbase == me.dli_fbase;
}

@interface NSNotificationCenter (RustSceneAdapter)
- (id<NSObject>)rsa_addObserverForName:(NSNotificationName)name object:(id)object queue:(NSOperationQueue *)queue usingBlock:(void (^)(NSNotification *))block;
@end

@implementation NSNotificationCenter (RustSceneAdapter)
- (id<NSObject>)rsa_addObserverForName:(NSNotificationName)name object:(id)object queue:(NSOperationQueue *)queue usingBlock:(void (^)(NSNotification *))block {
  if (rsa_held && block && [name isEqualToString:UIApplicationDidFinishLaunchingNotification] && rsa_in_app(block)) {
    void (^observer)(NSNotification *) = block;
    block = ^(NSNotification *note) {
      if (!rsa_hold(^{ observer(note); })) {
        observer(note);
      }
    };
  }
  return [self rsa_addObserverForName:name object:object queue:queue usingBlock:block];  // the original
}
@end

@implementation RustSceneAdapter

+ (void)load {
  rsa_waiting = [NSHashTable weakObjectsHashTable];
  rsa_held = [NSMutableArray array];
  rsa_exchange([UIWindow class], @selector(initWithFrame:), @selector(rsa_initWithFrame:));
  rsa_exchange([UIApplication class], @selector(setDelegate:), @selector(rsa_setDelegate:));
  rsa_exchange([NSNotificationCenter class], @selector(addObserverForName:object:queue:usingBlock:), @selector(rsa_addObserverForName:object:queue:usingBlock:));
}

- (void)scene:(UIScene *)scene willConnectToSession:(UISceneSession *)session options:(UISceneConnectionOptions *)options {
  if (![scene isKindOfClass:[UIWindowScene class]]) {
    return;
  }
  UIWindowScene *ws = (UIWindowScene *)scene;
  rsa_scene = ws;
  for (UIWindow *w in rsa_waiting.allObjects) {
    rsa_attach(w, ws);
    [w makeKeyAndVisible];
  }
  [rsa_waiting removeAllObjects];
  NSArray<void (^)(void)> *held = rsa_held;
  rsa_held = nil;
  for (void (^launch)(void) in held) {
    launch();
  }
}

static void rsa_forward(SEL sel) {
  UIApplication *app = UIApplication.sharedApplication;
  id<UIApplicationDelegate> d = app.delegate;
  if ([d respondsToSelector:sel]) {
    ((void (*)(id, SEL, UIApplication *))[(NSObject *)d methodForSelector:sel])(d, sel, app);
  }
}

- (void)sceneDidBecomeActive:(UIScene *)scene {
  rsa_forward(@selector(applicationDidBecomeActive:));
}

- (void)sceneWillResignActive:(UIScene *)scene {
  rsa_forward(@selector(applicationWillResignActive:));
}

- (void)sceneWillEnterForeground:(UIScene *)scene {
  rsa_forward(@selector(applicationWillEnterForeground:));
}

- (void)sceneDidEnterBackground:(UIScene *)scene {
  rsa_forward(@selector(applicationDidEnterBackground:));
}

- (void)sceneDidDisconnect:(UIScene *)scene {
  if (scene == rsa_scene) {
    rsa_scene = nil;
  }
}

@end
