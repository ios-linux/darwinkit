#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>

#if QUALIFICATION_UI_APP_CRASH
#import <stdlib.h>
#import <unistd.h>
#endif

#if QUALIFICATION_UI_BACKGROUND
#import "BackgroundProbe.h"
#endif
#if QUALIFICATION_PEER_NETWORK
void qualificationStartPeerNetwork(NSString *documents);
#endif
#if QUALIFICATION_PEER_BONJOUR
void qualificationStartPeerDiscovery(NSString *documents);
#endif
#if QUALIFICATION_PEER_MULTIPEER
id qualificationStartMultipeer(NSString *documents, void (^showStatus)(NSString *));
#endif
#if QUALIFICATION_UI_LOCATION
id qualificationStartLocation(NSString *documents, void (^showStatus)(NSString *));
#endif
#if QUALIFICATION_UI_NOTIFICATIONS
id qualificationStartNotifications(NSString *documents, void (^showStatus)(NSString *));
#endif
#if QUALIFICATION_UI_BIOMETRIC
id qualificationStartBiometrics(NSString *documents, void (^showStatus)(NSString *));
#endif

#if __has_include(<UIKit/UIKit.h>)
#import <UIKit/UIKit.h>
#define QUALIFICATION_APP_DELEGATE <UIApplicationDelegate>
#define QUALIFICATION_SCENE_DELEGATE <UIWindowSceneDelegate>
#else
#import <objc/runtime.h>
#define QUALIFICATION_APP_DELEGATE
#define QUALIFICATION_SCENE_DELEGATE

// The substitute SDK has runtime-derived link stubs but lacks UIKit headers.
@interface UIResponder : NSObject
@end

@interface UIColor : NSObject
+ (instancetype)whiteColor;
+ (instancetype)lightGrayColor;
@end

@class UIGestureRecognizer;
@interface UIView : UIResponder
- (instancetype)initWithFrame:(CGRect)frame;
- (void)setBackgroundColor:(UIColor *)color;
- (void)addSubview:(UIView *)view;
- (void)setUserInteractionEnabled:(BOOL)enabled;
- (void)setAccessibilityIdentifier:(NSString *)identifier;
- (void)setAccessibilityLabel:(NSString *)label;
- (void)setIsAccessibilityElement:(BOOL)accessible;
- (void)setHidden:(BOOL)hidden;
- (void)addGestureRecognizer:(UIGestureRecognizer *)recognizer;
@end

@interface UIViewController : UIResponder
- (void)setView:(UIView *)view;
@end

@class UIWindowScene;

@interface UIWindow : UIView
- (instancetype)initWithWindowScene:(UIWindowScene *)scene;
- (void)setRootViewController:(UIViewController *)controller;
- (void)makeKeyAndVisible;
@end

@interface UIScreen : NSObject
- (CGRect)bounds;
@end

@interface UIWindowScene : UIResponder
- (UIScreen *)screen;
@end

@interface UILabel : UIView
- (void)setText:(NSString *)text;
@end

@interface UITextField : UIView
- (void)setBorderStyle:(NSInteger)style;
- (void)setPlaceholder:(NSString *)placeholder;
- (NSString *)text;
- (void)addTarget:(id)target action:(SEL)action forControlEvents:(NSUInteger)events;
@end

@interface UIGestureRecognizer : NSObject
- (instancetype)initWithTarget:(id)target action:(SEL)action;
- (NSInteger)state;
@end

@interface UILongPressGestureRecognizer : UIGestureRecognizer
@end

@interface UISwipeGestureRecognizer : UIGestureRecognizer
@end

@interface UITapGestureRecognizer : UIGestureRecognizer
- (void)setNumberOfTapsRequired:(NSUInteger)taps;
@end

@interface UIPinchGestureRecognizer : UIGestureRecognizer
- (CGFloat)scale;
@end

@interface UIPanGestureRecognizer : UIGestureRecognizer
- (CGPoint)translationInView:(UIView *)view;
@end

@interface UIButton : UIView
+ (instancetype)buttonWithType:(NSInteger)type;
- (void)setFrame:(CGRect)frame;
- (void)setTitle:(NSString *)title forState:(NSUInteger)state;
- (void)addTarget:(id)target action:(SEL)action forControlEvents:(NSUInteger)events;
- (void)setEnabled:(BOOL)enabled;
@end

extern int UIApplicationMain(int, char **, NSString *, NSString *);
#endif

@interface QualificationDelegate : UIResponder QUALIFICATION_APP_DELEGATE
@end

@implementation QualificationDelegate
@end

@interface QualificationSceneDelegate : UIResponder QUALIFICATION_SCENE_DELEGATE
@property(nonatomic, strong) UIWindow *window;
@property(nonatomic, strong) UILabel *count;
#if QUALIFICATION_UI_BACKGROUND
@property(nonatomic, strong) QualificationBackgroundProbe *backgroundProbe;
#endif
#if QUALIFICATION_PEER_MULTIPEER
@property(nonatomic, strong) id multipeerProbe;
#endif
#if QUALIFICATION_UI_REPEATED_TAPS
@property(nonatomic) NSUInteger tapCount;
#endif
#if QUALIFICATION_UI_LOCATION
@property(nonatomic, strong) id locationProbe;
#endif
#if QUALIFICATION_UI_NOTIFICATIONS
@property(nonatomic, strong) id notificationProbe;
#endif
#if QUALIFICATION_UI_BIOMETRIC
@property(nonatomic, strong) id biometricProbe;
#endif
#if QUALIFICATION_UI_KEYBOARD
@property(nonatomic, strong) UILabel *keyboardStatus;
#endif
#if QUALIFICATION_UI_GESTURES
@property(nonatomic, strong) UILabel *gestureStatus;
#endif
#if QUALIFICATION_UI_DRAG
@property(nonatomic, strong) UILabel *dragStatus;
#endif
#if QUALIFICATION_UI_MULTITOUCH
@property(nonatomic, strong) UILabel *touchStatus;
#endif
@end

@implementation QualificationSceneDelegate
- (void)scene:(UIWindowScene *)scene willConnectToSession:(id)session options:(id)options {
    CGRect bounds = [[scene screen] bounds];
    self.window = [[UIWindow alloc] initWithWindowScene:scene];
    UIViewController *controller = [UIViewController new];
    UIView *content = [[UIView alloc] initWithFrame:bounds];
    [content setBackgroundColor:[UIColor whiteColor]];
    self.count = [[UILabel alloc] initWithFrame:CGRectMake(28, 120, 280, 56)];
    [self.count setText:@"Qualification count: 0"];
    [self.count setAccessibilityIdentifier:@"qualification-count"];
    [content addSubview:self.count];
    UIButton *increment = [UIButton buttonWithType:1]; // UIButtonTypeSystem
    [increment setFrame:CGRectMake(24, 200, 190, 60)];
    [increment setTitle:@"Increment" forState:0];
    [increment setAccessibilityIdentifier:@"qualification-increment"];
    [increment addTarget:self action:@selector(increment:) forControlEvents:1U << 6];
    [content addSubview:increment];
#if QUALIFICATION_UI_APP_CRASH
    UIButton *crash = [UIButton buttonWithType:1];
    [crash setFrame:CGRectMake(24, 278, 250, 60)];
    [crash setTitle:@"Crash test app" forState:0];
    [crash setAccessibilityIdentifier:@"qualification-intentional-crash"];
    [crash addTarget:self action:@selector(crashForQualification:) forControlEvents:1U << 6];
    [content addSubview:crash];
#endif
#if QUALIFICATION_UI_ACCESSIBILITY
    UIView *group = [[UIView alloc] initWithFrame:CGRectMake(24, 290, 280, 155)];
    [group setIsAccessibilityElement:NO];
    [group setAccessibilityLabel:@"Qualification group"];
    [group setAccessibilityIdentifier:@"qualification-group"];
    UIButton *disabled = [UIButton buttonWithType:1];
    [disabled setFrame:CGRectMake(0, 0, 240, 60)];
    [disabled setTitle:@"Qualification disabled" forState:0];
    [disabled setAccessibilityIdentifier:@"qualification-disabled"];
    [disabled setIsAccessibilityElement:YES];
    [disabled setEnabled:NO];
    [group addSubview:disabled];
    UILabel *hidden = [[UILabel alloc] initWithFrame:CGRectMake(0, 80, 230, 50)];
    [hidden setText:@"Qualification hidden"];
    [hidden setAccessibilityIdentifier:@"qualification-hidden"];
    [hidden setIsAccessibilityElement:YES];
    [hidden setHidden:YES];
    [group addSubview:hidden];
    [content addSubview:group];
#endif
#if QUALIFICATION_UI_KEYBOARD
    UITextField *field = [[UITextField alloc] initWithFrame:CGRectMake(28, 305, 270, 43)];
    [field setBorderStyle:3]; // UITextBorderStyleRoundedRect
    [field setPlaceholder:@"Keyboard input"];
    [field setAccessibilityIdentifier:@"keyboard-input"];
    [field addTarget:self action:@selector(textChanged:) forControlEvents:1U << 17];
    [field addTarget:self action:@selector(textSubmitted:) forControlEvents:1U << 19];
    [content addSubview:field];
    self.keyboardStatus = [[UILabel alloc] initWithFrame:CGRectMake(28, 355, 300, 43)];
    [self.keyboardStatus setText:@"Keyboard ready"];
    [self.keyboardStatus setAccessibilityIdentifier:@"keyboard-status"];
    [content addSubview:self.keyboardStatus];
#endif
#if QUALIFICATION_UI_GESTURES
    self.gestureStatus = [[UILabel alloc] initWithFrame:CGRectMake(28, 300, 270, 150)];
    [self.gestureStatus setText:@"Gesture ready"];
    [self.gestureStatus setAccessibilityIdentifier:@"gesture-surface"];
    [self.gestureStatus setBackgroundColor:[UIColor lightGrayColor]];
    [self.gestureStatus setUserInteractionEnabled:YES];
    [self.gestureStatus addGestureRecognizer:[[UISwipeGestureRecognizer alloc] initWithTarget:self action:@selector(swiped:)]];
    [self.gestureStatus addGestureRecognizer:[[UILongPressGestureRecognizer alloc] initWithTarget:self action:@selector(pressed:)]];
    [content addSubview:self.gestureStatus];
#endif
#if QUALIFICATION_UI_DRAG
    self.dragStatus = [[UILabel alloc] initWithFrame:CGRectMake(28, 380, 270, 120)];
    [self.dragStatus setText:@"Drag ready"];
    [self.dragStatus setAccessibilityIdentifier:@"drag-surface"];
    [self.dragStatus setBackgroundColor:[UIColor lightGrayColor]];
    [self.dragStatus setUserInteractionEnabled:YES];
    [self.dragStatus addGestureRecognizer:[[UIPanGestureRecognizer alloc] initWithTarget:self action:@selector(dragged:)]];
    [content addSubview:self.dragStatus];
#endif
#if QUALIFICATION_UI_MULTITOUCH
    self.touchStatus = [[UILabel alloc] initWithFrame:CGRectMake(28, 380, bounds.size.width - 56, 128)];
    [self.touchStatus setText:@"Touch ready"];
    [self.touchStatus setAccessibilityIdentifier:@"touch-surface"];
    [self.touchStatus setBackgroundColor:[UIColor lightGrayColor]];
    [self.touchStatus setUserInteractionEnabled:YES];
    UITapGestureRecognizer *doubleTap = [[UITapGestureRecognizer alloc] initWithTarget:self action:@selector(doubleTapped:)];
    [doubleTap setNumberOfTapsRequired:2];
    [self.touchStatus addGestureRecognizer:doubleTap];
    [self.touchStatus addGestureRecognizer:[[UIPinchGestureRecognizer alloc] initWithTarget:self action:@selector(pinched:)]];
    [content addSubview:self.touchStatus];
#endif
    [controller setView:content];
    [self.window setRootViewController:controller];
    [self.window makeKeyAndVisible];
    NSString *documents = NSSearchPathForDirectoriesInDomains(NSDocumentDirectory, NSUserDomainMask, YES).firstObject;
    [@"uikit-app-started\n" writeToFile:[documents stringByAppendingPathComponent:@"qualification.txt"]
        atomically:YES encoding:NSUTF8StringEncoding error:NULL];
#if QUALIFICATION_UI_BACKGROUND
    UILabel *backgroundStatus = [[UILabel alloc] initWithFrame:CGRectMake(28, 308, bounds.size.width - 56, 48)];
    [backgroundStatus setText:@"Background work pending"];
    [backgroundStatus setAccessibilityIdentifier:@"qualification-background"];
    [content addSubview:backgroundStatus];
    self.backgroundProbe = [[QualificationBackgroundProbe alloc] initWithDocuments:documents showStatus:^(NSString *status) {
        [backgroundStatus setText:status];
    }];
#endif
#if QUALIFICATION_UI_LOCATION
    UILabel *locationStatus = [[UILabel alloc] initWithFrame:CGRectMake(28, 308, bounds.size.width - 56, 48)];
    [locationStatus setText:@"Waiting for simulated location"];
    [locationStatus setAccessibilityIdentifier:@"qualification-location"];
    [content addSubview:locationStatus];
    self.locationProbe = qualificationStartLocation(documents, ^(NSString *status) {
        [locationStatus setText:status];
    });
#endif
#if QUALIFICATION_UI_NOTIFICATIONS
    UILabel *notificationStatus = [[UILabel alloc] initWithFrame:CGRectMake(28, 308, bounds.size.width - 56, 48)];
    [notificationStatus setText:@"Waiting for notifications"];
    [notificationStatus setAccessibilityIdentifier:@"qualification-notification"];
    [content addSubview:notificationStatus];
    self.notificationProbe = qualificationStartNotifications(documents, ^(NSString *status) {
        [notificationStatus setText:status];
    });
#endif
#if QUALIFICATION_UI_BIOMETRIC
    UILabel *biometricStatus = [[UILabel alloc] initWithFrame:CGRectMake(28, 308, bounds.size.width - 56, 48)];
    [biometricStatus setText:@"Waiting for Face ID"];
    [biometricStatus setAccessibilityIdentifier:@"qualification-biometric"];
    [content addSubview:biometricStatus];
    self.biometricProbe = qualificationStartBiometrics(documents, ^(NSString *status) {
        [biometricStatus setText:status];
    });
#endif
#if QUALIFICATION_PEER_NETWORK
    qualificationStartPeerNetwork(documents);
#endif
#if QUALIFICATION_PEER_BONJOUR
    qualificationStartPeerDiscovery(documents);
#endif
#if QUALIFICATION_PEER_MULTIPEER
    UILabel *multipeerStatus = [[UILabel alloc] initWithFrame:CGRectMake(28, 308, bounds.size.width - 56, 48)];
    [multipeerStatus setText:@"Multipeer fixture ready"];
    [multipeerStatus setAccessibilityIdentifier:@"qualification-multipeer"];
    [content addSubview:multipeerStatus];
    self.multipeerProbe = qualificationStartMultipeer(documents, ^(NSString *status) {
        [multipeerStatus setText:status];
    });
#endif
}

#if QUALIFICATION_UI_BACKGROUND
- (void)sceneDidBecomeActive:(id)scene {
    [self.backgroundProbe didBecomeActive];
}

- (void)sceneDidEnterBackground:(id)scene {
    [self.backgroundProbe didEnterBackground];
}
#endif

#if QUALIFICATION_UI_GESTURES
- (void)swiped:(UISwipeGestureRecognizer *)recognizer {
    [self.gestureStatus setText:@"Gesture swiped"];
}

- (void)pressed:(UILongPressGestureRecognizer *)recognizer {
    if ([recognizer state] == 1) { // UIGestureRecognizerStateBegan
        [self.gestureStatus setText:@"Gesture long pressed"];
    }
}
#endif

#if QUALIFICATION_UI_KEYBOARD
- (void)textChanged:(UITextField *)field {
    [self.keyboardStatus setText:[@"Typed: " stringByAppendingString:[field text] ?: @""]];
}

- (void)textSubmitted:(UITextField *)field {
    [self.keyboardStatus setText:[@"Submitted: " stringByAppendingString:[field text] ?: @""]];
}
#endif

#if QUALIFICATION_UI_DRAG
- (void)dragged:(UIPanGestureRecognizer *)recognizer {
    if ([recognizer state] == 3 && [recognizer translationInView:self.dragStatus].x > 60) {
        [self.dragStatus setText:@"Drag completed"];
    }
}
#endif

#if QUALIFICATION_UI_MULTITOUCH
- (void)doubleTapped:(UITapGestureRecognizer *)recognizer {
    [self.touchStatus setText:@"Double tap recognized"];
}

- (void)pinched:(UIPinchGestureRecognizer *)recognizer {
    if ([recognizer state] == 3 && [recognizer scale] > 1.4) {
        [self.touchStatus setText:@"Pinch spread recognized"];
    }
}
#endif

#if QUALIFICATION_UI_APP_CRASH
- (void)crashForQualification:(id)sender {
    NSString *documents = NSSearchPathForDirectoriesInDomains(NSDocumentDirectory, NSUserDomainMask, YES).firstObject;
    NSString *marker = [documents stringByAppendingPathComponent:@"qualification-crash.txt"];
    NSString *process = [NSString stringWithFormat:@"%d\n", (int)getpid()];
    if ([process writeToFile:marker atomically:YES encoding:NSUTF8StringEncoding error:NULL]) {
        abort();
    }
}
#endif

- (void)increment:(id)sender {
#if QUALIFICATION_UI_REPEATED_TAPS
    self.tapCount += 1;
    [self.count setText:[NSString stringWithFormat:@"Qualification count: %lu", (unsigned long)self.tapCount]];
#else
    [self.count setText:@"Qualification count: 1"];
#endif
    NSString *documents = NSSearchPathForDirectoriesInDomains(NSDocumentDirectory, NSUserDomainMask, YES).firstObject;
    [@"incremented\n" writeToFile:[documents stringByAppendingPathComponent:@"qualification-state.txt"]
        atomically:YES encoding:NSUTF8StringEncoding error:NULL];
}
@end

int main(int argc, char **argv) {
    @autoreleasepool {
#if !__has_include(<UIKit/UIKit.h>)
        class_addProtocol([QualificationDelegate class], objc_getProtocol("UIApplicationDelegate"));
        class_addProtocol([QualificationSceneDelegate class], objc_getProtocol("UIWindowSceneDelegate"));
#endif
        return UIApplicationMain(argc, argv, nil, NSStringFromClass([QualificationDelegate class]));
    }
}
