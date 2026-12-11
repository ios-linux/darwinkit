// hwkb UDID on|off: Connect Hardware Keyboard on an Apple simulator, as Simulator.app does (CoreSimulator
// -[SimDevice setHardwareKeyboardEnabled:keyboardType:error:], keyboard type 3 as on the reference Mac). Mac-side
// comparison tool for mac.sh; nothing here ships.
#import <Foundation/Foundation.h>
#import <objc/message.h>
#include <dlfcn.h>
int main(int argc, char** argv) {
	@autoreleasepool {
		if (!dlopen("/Library/Developer/PrivateFrameworks/CoreSimulator.framework/CoreSimulator", RTLD_NOW)) { fprintf(stderr, "dlopen\n"); return 1; }
		NSError* e = nil;
		id ctx = ((id (*)(id, SEL, id, NSError**))objc_msgSend)(NSClassFromString(@"SimServiceContext"), sel_registerName("sharedServiceContextForDeveloperDir:error:"), @"/Applications/Xcode.app/Contents/Developer", &e);
		id set = ((id (*)(id, SEL, NSError**))objc_msgSend)(ctx, sel_registerName("defaultDeviceSetWithError:"), &e);
		NSDictionary* devs = ((id (*)(id, SEL))objc_msgSend)(set, sel_registerName("devicesByUDID"));
		id dev = devs[[[NSUUID alloc] initWithUUIDString:@(argv[1])]];
		if (!dev) { fprintf(stderr, "no device\n"); return 1; }
		BOOL on = !strcmp(argv[2], "on");
		BOOL ok = ((BOOL (*)(id, SEL, BOOL, unsigned char, NSError**))objc_msgSend)(dev, sel_registerName("setHardwareKeyboardEnabled:keyboardType:error:"), on, 3, &e);
		printf("setHardwareKeyboardEnabled %d -> %d %s\n", on, ok, e ? e.description.UTF8String : "");
	}
	return 0;
}
