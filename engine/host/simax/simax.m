// x86Sim: simax, the in-process accessibility reader for agents (snapshot / type / scroll-to; host side:
// tools/launcher/core/src/ax.rs, protocol: docs/protocols/SIMAX.md).
//
// libsimshim dlopens this dylib in every process that has UIKitCore loaded at launch (apps, SpringBoard, view
// services); daemons never load it. Each such process listens on its own Unix socket next to the phone's frame ring:
//   /run/user/<uid>/x86sim-ax-<SIMULATOR_UDID>-<pid>.sock   (inside Darling: /Volumes/SystemRoot/run/user/...)
// The host connects to every one of a phone's sockets, writes one JSON request per line and reads one JSON answer
// line per request. Nothing polls: the listener thread sleeps in accept(), a request runs its UIKit work on the main
// queue (WebKit content: a DOM walk in an isolated JS world of each visible WKWebView) and answers when done.
//
// Requests ({"op": ...}):
//   info                         pid, bundle id, application state, screen, visible windows (cheap: no walk)
//   tree   [all]                 the visible accessibility elements (all: also off-screen ones in scroll views)
//   type   text [clear] [submit] insertText: into the first responder (UIKeyInput), as the software keyboard does
//   scroll oid                   scroll the element's scroll views until it is on screen (accessibilityScrollToVisible)
//   activate oid                 accessibilityActivate (an element a touch cannot reach)
//   ax     [on]                  load UIKit's accessibility bundles in this process (on by default at the first tree)
//   tree full                    the inspector's view (Accessibility Inspector): per element also "more" (language,
//                                custom actions, rotors, input labels, respondsToUserInteraction, view / controller
//                                class, container path, text font / color / truncation) and "hidden" (interactive
//                                views VoiceOver cannot reach), for the audit (host: core/src/axaudit.rs)
//   action oid name [dir|custom] perform an accessibility action: activate, increment, decrement, scroll, escape,
//                                magic_tap, custom (by name)
// The tree's `pixels` (views drawing their own pixels: Metal, OpenGL, SpriteKit, SceneKit) come from simax_pixels.m.
//   focus / control / setvalue   simax_actions.m
#include <TargetConditionals.h>
#if TARGET_OS_WATCH
// watchOS's headers mark UIKit unavailable (apps use SwiftUI / WatchKit), but UIKitCore runs every watch app
#include <AvailabilityInternal.h>
#undef __API_UNAVAILABLE_PLATFORM_watchos
#define __API_UNAVAILABLE_PLATFORM_watchos watchos,introduced=2.0
#endif
#import <UIKit/UIKit.h>
#if __has_include(<WebKit/WebKit.h>)
#import <WebKit/WebKit.h>
#define SIMAX_WEB 1
#endif
#import <objc/runtime.h>
#import <objc/message.h>
#include <dlfcn.h>
#include <pthread.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>
#include <errno.h>
#include <fcntl.h>
#include <stdatomic.h>
#include <mach/mach_time.h>
#include <mach-o/dyld.h>

static const char kSystemRoot[] = "/Volumes/SystemRoot";
static char g_path[256];
static atomic_bool g_ax_loaded;

static void alog(const char* fmt, ...) {
	if (!getenv("X86SIM_AX_LOG")) return;
	va_list ap;
	va_start(ap, fmt);
	char b[1024];
	vsnprintf(b, sizeof(b), fmt, ap);
	va_end(ap);
	fprintf(stderr, "simax[%d]: %s\n", getpid(), b);
}

// the engine readers (simax_engines.m, simax_unity.m)
void simax_log(const char* fmt, ...) {
	if (!getenv("X86SIM_AX_LOG")) return;
	va_list ap;
	va_start(ap, fmt);
	char b[1024];
	vsnprintf(b, sizeof(b), fmt, ap);
	va_end(ap);
	fprintf(stderr, "simax[%d]: %s\n", getpid(), b);
}
void simax_engines_screen_reader(void);
int simax_engine_view(UIView* v);
NSArray* simax_engine_elements(UIView* v);
NSDictionary* simax_unity_type(NSDictionary* req);

// ---------------------------------------------------------------------------------------------------------------------
// Accessibility bundles. Without them UIKit answers only for its own controls: SpringBoard's icons, SwiftUI views and
// most system UI have no labels. UIKit loads them at launch when accessibility automation is on (what XCUITest turns
// on); a running process loads them when the AX preference changes. We turn automation on the first time a process is
// asked for its tree, so a phone nobody inspects pays nothing. The two settings are the device's preferences (every app
// launched afterwards gets the bundles too): the boot turns them off again at the next boot.
//
// Whether UIKit's accessibility bundle is in this process (an image .../AccessibilityBundles/UIKit.axbundle/UIKit)
static bool uikit_ax_loaded(void) {
	for (uint32_t i = 0, n = _dyld_image_count(); i < n; i++) {
		const char* p = _dyld_get_image_name(i);
		if (p && strstr(p, "/AccessibilityBundles/UIKit.axbundle/")) return true;
	}
	return false;
}

// Whether the process's first round of accessibility bundles is in (AXCodeLoader, AccessibilityUtilities: UIKit's
// loader of the bundles for every framework the process has): 1 / 0, -1 when this runtime has no such loader. A
// fresh boot's SpringBoard loads ~140 bundles in ~0.7 s after accessibility is turned on; its icons get their labels
// with the last ones (SpringBoardHome).
static int ax_initial_load_finished(void) {
	Class c = NSClassFromString(@"AXCodeLoader");
	SEL dl = NSSelectorFromString(@"defaultLoader"), fin = NSSelectorFromString(@"isInitialLoadFinished");
	if (!c || ![c respondsToSelector:dl]) return -1;
	id l = ((id(*)(id, SEL))objc_msgSend)(c, dl);
	if (![l respondsToSelector:fin]) return -1;
	return ((BOOL(*)(id, SEL))objc_msgSend)(l, fin) ? 1 : 0;
}

// true when this call turned accessibility on in a process that had no bundles yet: they load asynchronously, on the
// main queue, so an answer taken now comes before they labelled anything (tree() waits for them). A process launched
// while the settings were already on (every app after the phone's first inspection) loaded them at launch.
static bool load_ax(void) {
	if (atomic_exchange(&g_ax_loaded, true)) return false;
	bool had = uikit_ax_loaded();
	void* h = dlopen("/usr/lib/libAccessibility.dylib", RTLD_LAZY);
	void (*set_auto)(int) = h ? dlsym(h, "_AXSSetAutomationEnabled") : NULL;
	void (*set_app)(int) = h ? dlsym(h, "_AXSApplicationAccessibilitySetEnabled") : NULL;
	if (set_app) set_app(1);
	if (set_auto) set_auto(1);
	// UIKit's own initializer re-reads the settings and loads the bundles for UIKit and this process's frameworks
	void (*init)(void) = dlsym(RTLD_DEFAULT, "_UIAccessibilityInitialize");
	if (init) init();
	alog("ax: automation %p app %p init %p, bundles before: %s", set_auto, set_app, init, had ? "yes" : "no");
	return !had;
}

// ---------------------------------------------------------------------------------------------------------------------
// Traits. Public ones from UIKit; text entry is a private bit (UIAccessibilityTraitTextEntry, 1 << 18) that UIKit's
// text fields carry once the bundles are in.
static const uint64_t kTraitTextEntry = 1ull << 18;
static const uint64_t kTraitIsEditing = 1ull << 21;
static const uint64_t kTraitTabButton = 1ull << 51;  // UIAccessibilityTraitTabBarItem-ish (private); best effort

// Classes and properties some platforms' headers mark unavailable (UISwitch on tvOS, UITextField on watchOS,
// UIScreen on visionOS) exist at run time all the same: looked up by name
static BOOL is(id o, NSString* cls) {
	Class c = NSClassFromString(cls);
	return c && [o isKindOfClass:c];
}

// a view's rect in screen points (UIKit's accessibility conversion: the coordinates accessibilityFrame uses)
static CGRect to_screen(UIView* v, CGRect r) { return UIAccessibilityConvertFrameToScreenCoordinates(r, v); }

// Input privacy classification before reading any element/field value:
//   0 = plain (safe to read value)
//   1 = secure (confirmed secure text entry -> role "securefield", never read/emit value)
//   2 = unknownInput (text-entry proxy with no verifiable privacy signal -> never read/emit value)
static int obj_secure_signal(id o) {
	if (!o) return -1;
	@try {
		if ([o respondsToSelector:@selector(isSecureTextEntry)]) {
			return ((BOOL(*)(id, SEL))objc_msgSend)(o, @selector(isSecureTextEntry)) ? 1 : 0;
		}
		SEL alt = NSSelectorFromString(@"secureTextEntry");
		if (alt && [o respondsToSelector:alt]) {
			return ((BOOL(*)(id, SEL))objc_msgSend)(o, alt) ? 1 : 0;
		}
	} @catch (id ex) {
		return 1;  // fail closed on exception
	}
	return -1;
}

static int view_subtree_secure_signal(UIView* root, CGRect target_rect) {
	if (!root || CGRectIsEmpty(target_rect)) return -1;
	double best_iou = 0.0;
	int best_sig = -1;
	NSMutableArray* q = [NSMutableArray arrayWithObject:root];
	for (int n = 0; q.count && n < 512; n++) {
		UIView* v = q[0];
		[q removeObjectAtIndex:0];
		if (v.hidden || v.alpha < 0.01) continue;
		int sig = obj_secure_signal(v);
		if (sig >= 0) {
			CGRect vf = to_screen(v, v.bounds);
			CGRect inter = CGRectIntersection(vf, target_rect);
			double ai = CGRectIsNull(inter) ? 0.0 : inter.size.width * inter.size.height;
			double av = vf.size.width * vf.size.height;
			double at = target_rect.size.width * target_rect.size.height;
			double au = av + at - ai;
			double iou = au > 0.0 ? (ai / au) : 0.0;
			if (iou > 0.5) {
				if (sig == 1) return 1;  // fail closed if any matching backing input is secure
				if (iou > best_iou) {
					best_iou = iou;
					best_sig = sig;
				}
			}
		}
		for (UIView* sub in v.subviews) {
			if (q.count < 1024) [q addObject:sub];
		}
	}
	return best_sig;
}

int simax_input_privacy(id e, uint64_t t) {
	if (!e) return 0;
	// 1. Direct signal on the element itself is authoritative.
	int direct = obj_secure_signal(e);
	if (direct == 1) return 1;
	if (direct == 0) return 0;

	// 2. Walk bounded accessibilityContainer + superview chain ONLY to detect positive secure signals
	//    (an unrelated plain ancestor must never authorize reading a proxy's value).
	NSMutableSet* seen = [NSMutableSet set];
	id o = e;
	for (int i = 0; i < 24 && o; i++) {
		NSValue* key = [NSValue valueWithPointer:(__bridge void*)o];
		if ([seen containsObject:key]) break;
		[seen addObject:key];
		if (o != e && obj_secure_signal(o) == 1) return 1;
		if ([o isKindOfClass:[UIView class]]) break;
		@try {
			o = [o respondsToSelector:@selector(accessibilityContainer)] ? [o accessibilityContainer] : nil;
		} @catch (id ex) {
			o = nil;
		}
	}
	UIView* base = [o isKindOfClass:[UIView class]] ? (UIView*)o : nil;
	for (UIView* p = base; p && seen.count < 48; p = p.superview) {
		NSValue* key = [NSValue valueWithPointer:(__bridge void*)p];
		if (![seen containsObject:key]) {
			[seen addObject:key];
			if (p != e && obj_secure_signal(p) == 1) return 1;
		}
	}
	// 3. For recognized text-input elements (including unfocused SwiftUI SecureField/TextField proxies),
	//    require a high-IoU (> 0.5) backing input view match before treating as plain; otherwise unknownInput (2).
	BOOL is_text_input = (t & kTraitTextEntry) != 0 || (t & UIAccessibilityTraitSearchField) != 0 ||
		is(e, @"UITextField") || is(e, @"UITextView");
	if (is_text_input) {
		CGRect rf = CGRectZero;
		@try { rf = [e accessibilityFrame]; } @catch (id ex) { rf = CGRectZero; }
		UIView* search_root = base ?: ([e isKindOfClass:[UIView class]] ? (UIView*)e : nil);
		if (search_root) {
			int sig = view_subtree_secure_signal(search_root, rf);
			if (sig == 1) return 1;
			if (sig == 0) return 0;
		}
		if (search_root.window && search_root != search_root.window) {
			int sig = view_subtree_secure_signal(search_root.window, rf);
			if (sig == 1) return 1;
			if (sig == 0) return 0;
		}
		return 2;  // unresolved text input: omit value safely
	}
	return 0;
}

static NSString* role_of(id e, uint64_t t, int privacy) {
	if (privacy == 1) return @"securefield";
	if ((t & UIAccessibilityTraitSearchField) || (t & kTraitTextEntry) || is(e, @"UITextField") ||
	    (is(e, @"UITextView") && [[e valueForKey:@"editable"] boolValue]))
		return (t & UIAccessibilityTraitSearchField) ? @"searchfield" : @"textfield";
	if (is(e, @"UISwitch")) return @"switch";
	if (@available(iOS 17.0, *))
		if (t & UIAccessibilityTraitToggleButton) return @"switch";
	if (t & UIAccessibilityTraitAdjustable) return @"adjustable";
	if (t & UIAccessibilityTraitKeyboardKey) return @"key";
	if (t & UIAccessibilityTraitTabBar) return @"tabbar";
	if (t & UIAccessibilityTraitLink) return @"link";
	if (t & UIAccessibilityTraitButton) return @"button";
	if (t & UIAccessibilityTraitHeader) return @"heading";
	if (t & UIAccessibilityTraitImage) return @"image";
	if (t & UIAccessibilityTraitStaticText) return @"text";
	return @"element";
}

static NSArray* trait_names(uint64_t t) {
	NSMutableArray* a = [NSMutableArray array];
	if (t & UIAccessibilityTraitSelected) [a addObject:@"selected"];
	if (t & UIAccessibilityTraitNotEnabled) [a addObject:@"disabled"];
	if (t & UIAccessibilityTraitHeader) [a addObject:@"header"];
	if (t & UIAccessibilityTraitImage) [a addObject:@"image"];
	if (t & UIAccessibilityTraitAdjustable) [a addObject:@"adjustable"];
	if (t & UIAccessibilityTraitUpdatesFrequently) [a addObject:@"updates"];
	if (t & kTraitIsEditing) [a addObject:@"editing"];
	(void)kTraitTabButton;
	return a;
}

static NSString* str(id v) {
	if (!v) return nil;
	if ([v isKindOfClass:[NSString class]]) return [(NSString*)v length] ? v : nil;
	if ([v isKindOfClass:[NSAttributedString class]]) { NSString* s = [v string]; return s.length ? s : nil; }
	if ([v respondsToSelector:@selector(stringValue)]) return [v stringValue];
	return nil;
}

static NSString* hex(id o) { return [NSString stringWithFormat:@"%lx", (unsigned long)(uintptr_t)(__bridge void*)o]; }

// ---------------------------------------------------------------------------------------------------------------------
// The walk: UIKit's accessibility containment as VoiceOver follows it (an element is a leaf; a container gives
// accessibilityElements or the count / index pair; a plain view its subviews), skipping hidden views and what a modal
// sibling (accessibilityViewIsModal: alerts, sheets) covers, and anything outside the screen unless asked.
typedef struct {
	NSMutableArray* out;
	NSMutableArray* webviews;   // WKWebViews on screen, walked by JS afterwards
	NSMutableSet* seen;
	NSMutableArray* keep;       // optional strong retention during find_oid so ephemeral proxies stay valid
	CGRect screen;
	CGRect clip;                 // the window's part of the screen (screen coordinates): beyond it is off screen
	CGPoint off;                 // the window's origin on the display (window_origin)
	long rot;                    // a window that does not rotate (SpringBoard's switcher window) under a landscape
	                             // interface: its interface orientation (3, 4), its frames turned into the screen's
	CGSize portrait;             // the display in points, portrait
	BOOL all;
	int win;                     // index of the window being walked
	id focus;                    // the first responder
	id focus_item;               // the focus engine's focused item (tvOS: what the remote's select acts on; iPad: keyboard focus)
	CGRect focus_frame;          // its rect on the screen (CGRectNull: none or unknown)
	BOOL partial;
	const char* partial_reason;
	int budget;                  // max nodes visited
	// full (the inspector): the containers above the element being walked, the views inside an element (covered) or
	// holding one (holds): what is left of the interactive views is out of VoiceOver's reach
	BOOL full;
	NSMutableArray* path;
	NSMutableSet* covered;
	NSMutableSet* holds;
	NSMutableDictionary* nth;    // per cell key + role: how many elements of that role the cell gave so far
	NSMutableArray* pixels;      // views that draw their own pixels (simax_pixels.m): the host reads them with OCR
} Walk;

NSString* simax_pixel_kind(UIView* v);
void simax_pixels_note(NSMutableArray* out, UIView* v, CGRect f, int win, CGRect screen);

static void more_of(Walk* w, id e, uint64_t t, NSMutableDictionary* d);

// a frame in a window's coordinates -> the screen's (as the agent sees the display)
static CGRect place(Walk* w, CGRect f) {
	if (w->rot == 3) f = CGRectMake(f.origin.y, w->portrait.width - (f.origin.x + f.size.width), f.size.height, f.size.width);
	else if (w->rot == 4) f = CGRectMake(w->portrait.height - (f.origin.y + f.size.height), f.origin.x, f.size.height, f.size.width);
	return CGRectOffset(f, w->off.x, w->off.y);
}

// ---------------------------------------------------------------------------------------------------------------------
// Stable keys. A cell is recycled while a list scrolls: the same object shows another row, and another object the row
// it showed. What stays is the row's index path in its table / collection view, so an element in a cell is keyed by
// "<list oid>:<section>.<item>/<role><n>" (n: the n-th element of that role in the cell). The host keeps refs on keys.
static UIView* view_of(id e) {
	id o = e;
	for (int i = 0; i < 24 && o; i++) {
		if ([o isKindOfClass:[UIView class]]) return o;
		@try { o = [o respondsToSelector:@selector(accessibilityContainer)] ? [o accessibilityContainer] : nil; } @catch (id ex) { o = nil; }
	}
	return nil;
}

static NSString* cell_key(id e) {
	UIView* cell = nil;
	BOOL table = NO;
	for (UIView* p = view_of(e); p; p = p.superview) {
		if (is(p, @"UITableViewCell")) { cell = p; table = YES; break; }
		if (is(p, @"UICollectionViewCell")) { cell = p; break; }
	}
	if (!cell) return nil;
	UIView* list = cell.superview;
	while (list && !is(list, table ? @"UITableView" : @"UICollectionView")) list = list.superview;
	if (!list) return nil;
	NSIndexPath* ip = nil;
	@try { ip = ((id(*)(id, SEL, id))objc_msgSend)(list, NSSelectorFromString(@"indexPathForCell:"), cell); } @catch (id ex) { ip = nil; }
	if (!ip || ip.length < 2) return nil;
	return [NSString stringWithFormat:@"%@:%ld.%ld", hex(list), (long)[ip indexAtPosition:0], (long)[ip indexAtPosition:1]];
}

static BOOL view_hidden(UIView* v) {
	return v.hidden || v.alpha < 0.01 || v.accessibilityElementsHidden;
}

static void mark_partial(Walk* w, const char* reason) {
	w->partial = YES;
	if (!w->partial_reason) w->partial_reason = reason;
}

static NSArray* children_of(id o, BOOL* from_subviews, BOOL* partial, const char** reason) {
	if (from_subviews) *from_subviews = NO;
	if ([o respondsToSelector:@selector(accessibilityElements)]) {
		NSArray* a = nil;
		@try { a = [o accessibilityElements]; } @catch (id ex) { *partial = YES; if (reason && !*reason) *reason = "elements_ex"; }
		if (a.count) return a;
	}
	NSInteger n = 0;
	@try { if ([o respondsToSelector:@selector(accessibilityElementCount)]) n = [o accessibilityElementCount]; } @catch (id ex) { *partial = YES; if (reason && !*reason) *reason = "count_ex"; }
	if (n > 0 && n != NSNotFound) {
		if (n > 2000) { *partial = YES; if (reason && !*reason) *reason = "count_max"; }
		NSMutableArray* a = [NSMutableArray arrayWithCapacity:MIN(n, 2000)];
		for (NSInteger i = 0; i < n && i < 2000; i++) {
			id c = nil;
			@try { c = [o accessibilityElementAtIndex:i]; } @catch (id ex) { *partial = YES; if (reason && !*reason) *reason = "elem_ex"; }
			if (c) [a addObject:c]; else { *partial = YES; if (reason && !*reason) *reason = "elem_nil"; }
		}
		return a;
	}
	if ([o isKindOfClass:[UIView class]]) {
		// front-most last in subviews; keep that order (top to bottom reading order is the host's business)
		if (from_subviews) *from_subviews = YES;
		return [(UIView*)o subviews];
	}
	return @[];
}

// Objects from the latest tree (strong for one snapshot cycle so ephemeral autoreleased
// accessibility proxies such as Compose CMPAccessibilityElement remain valid for focus/insert_bound).
static NSMutableDictionary<NSString*, id>* snapshot_objects;

// Truncate an NSString without splitting UTF-16 surrogate pairs or grapheme clusters (e.g. emoji at index 400).
static NSString* trunc_str(NSString* s, NSUInteger maxLen) {
	if (!s || s.length <= maxLen) return s;
	NSRange r = [s rangeOfComposedCharacterSequenceAtIndex:maxLen];
	return [s substringToIndex:r.location];
}

static void emit(Walk* w, id e, int depth, NSString* container) {
	CGRect f = CGRectZero;
	@try { f = [e accessibilityFrame]; } @catch (id ex) { mark_partial(w, "frame_ex"); return; }
	if (CGRectIsNull(f) || CGRectIsInfinite(f)) return;
	f = place(w, f);
	BOOL on = CGRectIntersectsRect(f, w->clip) && f.size.width > 0.5 && f.size.height > 0.5;
	if (!on && !w->all) return;
	uint64_t t = 0;
	NSString *label = nil, *value = nil, *ident = nil, *hint = nil;
	int privacy = 0;
	@try {
		t = [e accessibilityTraits];
		privacy = simax_input_privacy(e, t);
		label = str([e accessibilityLabel]);
		if (privacy == 0) value = str([e accessibilityValue]);
		hint = str([e accessibilityHint]);
		if ([e respondsToSelector:@selector(accessibilityIdentifier)]) ident = str([e accessibilityIdentifier]);
	} @catch (id ex) {
		mark_partial(w, "attr_ex");
		return;
	}
	// the status bar's time as drawn: its label is the wall clock, also while a status bar override (simctl
	// status_bar --time 9:41) draws another text. The label is kept when it says the shown time (with AM / PM).
	if ([e isKindOfClass:[UIView class]] && [NSStringFromClass([e class]) containsString:@"StatusBarStringView"]) {
		NSString* shown = nil;
		@try { shown = str([e valueForKey:@"text"]); } @catch (id ex) { shown = nil; }
		if (shown && (!label || ![label hasPrefix:shown])) label = shown;
	}
	NSString* role = role_of(e, t, privacy);
	if ([role isEqualToString:@"element"] && [NSStringFromClass([e class]) hasSuffix:@"IconView"]) role = @"icon";
	if (!label && !value && !ident && [role isEqualToString:@"element"]) return;  // nothing to say, nothing to act on
	if ([role isEqualToString:@"textfield"] || [role isEqualToString:@"searchfield"] || [role isEqualToString:@"securefield"]) {
		// a field's placeholder: its label when it has none
		if (!label && [e respondsToSelector:@selector(placeholder)]) label = str([e placeholder]);
	}
	if (is(e, @"UISwitch")) value = [[e valueForKey:@"on"] boolValue] ? @"1" : @"0";
	NSMutableDictionary* d = [NSMutableDictionary dictionary];
	d[@"oid"] = hex(e);
	if (w->pixels) [snapshot_objects setObject:e forKey:d[@"oid"]];
	d[@"role"] = role;
	if (label) d[@"label"] = trunc_str(label, 400);
	if (value) d[@"value"] = trunc_str(value, 400);
	if (ident) d[@"id"] = ident;
	if (hint) d[@"hint"] = hint;
	d[@"frame"] = @[ @(round(f.origin.x * 10) / 10), @(round(f.origin.y * 10) / 10), @(round(f.size.width * 10) / 10),
		@(round(f.size.height * 10) / 10) ];
	NSArray* tn = trait_names(t);
	if (tn.count) d[@"traits"] = tn;
	if (t & UIAccessibilityTraitNotEnabled) d[@"enabled"] = @NO;
	if (t & UIAccessibilityTraitSelected) d[@"selected"] = @YES;
	BOOL focused = w->focus && (e == w->focus || ([e isKindOfClass:[UIView class]] && [w->focus isKindOfClass:[UIView class]] &&
		[(UIView*)w->focus isDescendantOfView:(UIView*)e]));
	// the focus engine's item (tvOS): the element itself, a view inside it, or the view it stands for
	id fi = w->focus_item;
	if (fi && !focused) {
		if (e == fi) focused = YES;
		else if ([fi isKindOfClass:[UIView class]] && [e isKindOfClass:[UIView class]] && [(UIView*)fi isDescendantOfView:(UIView*)e]) focused = YES;
		else if (!CGRectIsNull(w->focus_frame)) {
			// an element standing for the focused view (a table cell's UITableViewCellAccessibilityElement, a SwiftUI
			// node): nearly the same rect
			CGRect i = CGRectIntersection(f, w->focus_frame);
			double ai = CGRectIsNull(i) ? 0 : i.size.width * i.size.height;
			double au = f.size.width * f.size.height + w->focus_frame.size.width * w->focus_frame.size.height - ai;
			focused = au > 0 && ai / au > 0.6;
		}
	}
	if (focused || (t & kTraitIsEditing)) d[@"focused"] = @YES;
	if (!on) d[@"offscreen"] = @YES;
	d[@"win"] = @(w->win);
	d[@"depth"] = @(depth);
	if (container) d[@"in"] = container;
	d[@"class"] = NSStringFromClass([e class]);
	if (w->full) more_of(w, e, t, d);
	NSString* ck = cell_key(e);
	if (ck) {
		NSString* k = [ck stringByAppendingFormat:@"/%@", role];
		int n = [w->nth[k] intValue];
		w->nth[k] = @(n + 1);
		d[@"key"] = [k stringByAppendingFormat:@"%d", n];
	}
	[w->out addObject:d];
}

// What an engine reader found in a view (SpriteKit / SceneKit nodes, Unity), less the objects its own accessibility
// already listed (from index n0 of the output on); its frames are in the view's points
static void emit_engine(Walk* w, UIView* v, NSUInteger n0, int depth, NSString* container) {
	NSMutableSet* had = [NSMutableSet set];
	for (NSUInteger i = n0; i < w->out.count; i++) [had addObject:w->out[i][@"oid"] ?: @""];
	for (NSDictionary* e in simax_engine_elements(v)) {
		if ([had containsObject:e[@"oid"]]) continue;
		CGRect f = place(w, to_screen(v, [e[@"rect"] CGRectValue]));
		BOOL on = CGRectIntersectsRect(f, w->clip);
		if (!on && !w->all) continue;
		NSMutableDictionary* d = [e mutableCopy];
		[d removeObjectForKey:@"rect"];
		d[@"frame"] = @[ @(round(f.origin.x * 10) / 10), @(round(f.origin.y * 10) / 10), @(round(f.size.width * 10) / 10), @(round(f.size.height * 10) / 10) ];
		if (!on) d[@"offscreen"] = @YES;
		d[@"win"] = @(w->win);
		d[@"depth"] = @(depth + 1);
		if (container) d[@"in"] = container;
		[w->out addObject:d];
	}
}

// A table / collection view on screen with no cell (simax_lists.m): the list itself, marked empty
BOOL simax_list_without_cells(UIView* v);
static void emit_empty_list(Walk* w, UIView* v, int depth, NSString* container) {
	CGRect f = place(w, to_screen(v, v.bounds));
	if (!CGRectIntersectsRect(f, w->clip)) return;
	NSMutableDictionary* d = [NSMutableDictionary dictionary];
	d[@"oid"] = hex(v);
	d[@"role"] = @"list";
	NSString* l = nil;
	@try { l = str([v accessibilityLabel]); } @catch (id ex) { l = nil; }
	if (l) d[@"label"] = l;
	NSString* ident = str(v.accessibilityIdentifier);
	if (ident) d[@"id"] = ident;
	d[@"empty"] = @YES;
	d[@"frame"] = @[ @(round(f.origin.x * 10) / 10), @(round(f.origin.y * 10) / 10), @(round(f.size.width * 10) / 10), @(round(f.size.height * 10) / 10) ];
	d[@"win"] = @(w->win);
	d[@"depth"] = @(depth);
	if (container) d[@"in"] = container;
	d[@"class"] = NSStringFromClass([v class]);
	[w->out addObject:d];
}

static void walk_in(Walk* w, id o, int depth, NSString* container);
static void walk(Walk* w, id o, int depth, NSString* container) {
	// a game view: SpriteKit / SceneKit add their named nodes (SpriteKit lists label nodes' text by itself); Unity's
	// reader runs when the view gave no elements of its own (no accessibility plugin)
	NSUInteger n0 = w->out.count;
	int eng = [o isKindOfClass:[UIView class]] && !view_hidden(o) && ![w->seen containsObject:[NSValue valueWithPointer:(__bridge void*)o]] ? simax_engine_view(o) : 0;
	walk_in(w, o, depth, container);
	if (eng == 1 || (eng == 2 && w->out.count == n0)) emit_engine(w, o, n0, depth, container);
}

static void walk_in(Walk* w, id o, int depth, NSString* container) {
	if (!o) return;
	if (depth > 80 || --w->budget < 0) { mark_partial(w, depth > 80 ? "depth" : "budget"); return; }
	if ([w->seen containsObject:[NSValue valueWithPointer:(__bridge void*)o]]) return;
	[w->seen addObject:[NSValue valueWithPointer:(__bridge void*)o]];
	if (w->keep) [w->keep addObject:o];
	if ([o isKindOfClass:[UIView class]]) {
		UIView* v = o;
		// a view drawing its own pixels counts even when it hides its (missing) accessibility from VoiceOver
		if (w->pixels && !v.hidden && v.alpha >= 0.01) simax_pixels_note(w->pixels, v, place(w, to_screen(v, v.bounds)), w->win, w->clip);
		if (view_hidden(v)) return;
#if SIMAX_WEB
		if ([v isKindOfClass:[WKWebView class]]) {
			CGRect f = place(w, to_screen(v, v.bounds));
			if (CGRectIntersectsRect(f, w->clip)) [w->webviews addObject:@{ @"view": v, @"win": @(w->win), @"depth": @(depth),
				@"off": [NSValue valueWithCGPoint:w->off], @"clip": [NSValue valueWithCGRect:w->clip] }];
			return;   // its content comes from the DOM walk (the AX tree of a web page lives in another process)
		}
#endif
		// off-screen subtrees: skip unless all (a scroll view's content is checked element by element)
		if (!w->all && ![v isKindOfClass:[UIScrollView class]]) {
			CGRect f = place(w, to_screen(v, v.bounds));
			if (!v.clipsToBounds) f = CGRectInset(f, -2000, -2000);   // children may draw outside a non-clipping view
			if (!CGRectIntersectsRect(f, w->clip) && v.subviews.count < 50) return;
		}
	} else if ([o respondsToSelector:@selector(accessibilityElementsHidden)] && [o accessibilityElementsHidden]) {
		return;
	}
	BOOL leaf = NO;
	@try { leaf = [o isAccessibilityElement]; } @catch (id ex) { mark_partial(w, "leaf_ex"); leaf = NO; }
	if (leaf) {
		emit(w, o, depth, container);
		// UIKit leaves can still host editable / web content deeper (a cell with a text field): look inside views
		if (![o isKindOfClass:[UIView class]]) return;
		BOOL deeper = NO;
		for (UIView* s in [(UIView*)o subviews])
			if (is(s, @"UITextField") || is(s, @"UISwitch")) deeper = YES;
		if (!deeper) return;
	}
	BOOL from_subviews = NO;
	NSArray* kids = children_of(o, &from_subviews, &w->partial, &w->partial_reason);
	// a modal child hides its siblings (VoiceOver's rule). For physical UIView subviews
	// (ordered back-to-front), find the frontmost visible modal subview and keep it along
	// with any siblings stacked in front of it (e.g. UIDropShadowView above UIDimmingView
	// inside UISheetPresentationController's UITransitionView).
	if (from_subviews) {
		for (NSInteger i = (NSInteger)kids.count - 1; i >= 0; i--) {
			id c = kids[(NSUInteger)i];
			@try {
				if ([c respondsToSelector:@selector(accessibilityViewIsModal)] && [c accessibilityViewIsModal] &&
				    !([c isKindOfClass:[UIView class]] && view_hidden(c))) {
					kids = [kids subarrayWithRange:NSMakeRange((NSUInteger)i, kids.count - (NSUInteger)i)];
					break;
				}
			} @catch (id ex) {
				mark_partial(w, "modal_ex");
			}
		}
	} else {
		for (id c in kids) {
			@try {
				if ([c respondsToSelector:@selector(accessibilityViewIsModal)] && [c accessibilityViewIsModal] &&
				    !([c isKindOfClass:[UIView class]] && view_hidden(c))) {
					kids = @[ c ];
					break;
				}
			} @catch (id ex) {
				mark_partial(w, "modal_ex");
			}
		}
	}
	NSString* here = container;
	NSString* step = nil;
	if (!leaf) {
		NSString* l = nil;
		@try { l = str([o accessibilityLabel]); } @catch (id ex) { l = nil; }
		if (l && l.length < 80) here = l;
		if (w->full) {
			// the inspector's hierarchy: the levels VoiceOver sees (not every plain UIView between them)
			NSString* cls = NSStringFromClass([o class]);
			NSString* ident = nil;
			@try { ident = [o respondsToSelector:@selector(accessibilityIdentifier)] ? str([o accessibilityIdentifier]) : nil; } @catch (id ex) { ident = nil; }
			if (l || ident || ![o isKindOfClass:[UIView class]] || [o isKindOfClass:[UIScrollView class]] || [o isKindOfClass:[UIWindow class]] ||
			    (![cls isEqualToString:@"UIView"] && ![cls hasPrefix:@"_UI"] && ![cls hasSuffix:@"ContainerView"] && ![cls hasSuffix:@"WrapperView"])) {
				step = cls;
				if (l) step = [step stringByAppendingFormat:@" \"%@\"", trunc_str(l, 40)];
				if (ident) step = [step stringByAppendingFormat:@" #%@", ident];
			}
		}
	}
	if (step) [w->path addObject:step];
	for (id c in kids) walk(w, c, depth + 1, here);
	if (step) [w->path removeLastObject];
	if (!leaf && [o isKindOfClass:[UIView class]] && simax_list_without_cells(o)) emit_empty_list(w, o, depth, container);
}

#if SIMAX_WEB
// ---------------------------------------------------------------------------------------------------------------------
// WebKit content: a DOM walk in an isolated content world (page scripts cannot see or break it; CSP does not apply),
// in every frame of the page (iframes too, same-origin or not: WKWebView's frame tree, one evaluation per frame),
// returning the visible meaningful elements with CSS-pixel rects. A child frame's rects are moved by its <iframe>'s
// content box in the parent and clipped to it; the main frame's are converted to screen points through the web view's
// scroll view (content coordinates = page coordinates * zoomScale).
//
// Keys: each element gets a number the first time a walk sees it, kept in a WeakMap of the isolated world (the same DOM
// node keeps its number for the life of the document, wherever it scrolls), prefixed by a random tag of that world (a
// new document, a new tag): "dom:<tag>.<n>". The host keeps refs on it, so repeated text ("by", "|") never trades refs.
static NSString* const kDomWalker = @
	"(() => {"
	"const out = []; const frames = []; const vw = innerWidth, vh = innerHeight; const all = %@;"
	"if (!window.__simax) window.__simax = { tag: Math.random().toString(36).slice(2, 8), ids: new WeakMap(), n: 0 };"
	"const S = window.__simax; const key = el => { let k = S.ids.get(el); if (k === undefined) { k = ++S.n; S.ids.set(el, k); } return 'dom:' + S.tag + '.' + k; };"
	"const role = el => { const r = el.getAttribute('role'); if (r) return r; const t = el.tagName.toLowerCase();"
	"  if (t === 'a' && el.hasAttribute('href')) return 'link'; if (t === 'button' || t === 'summary') return 'button';"
	"  if (t === 'input') { const ty = (el.type || 'text').toLowerCase();"
	"    if (['button','submit','reset','image'].includes(ty)) return 'button'; if (ty === 'checkbox') return 'checkbox';"
	"    if (ty === 'radio') return 'radio'; if (ty === 'range') return 'adjustable'; if (ty === 'hidden') return null;"
	"    return ty === 'search' ? 'searchfield' : 'textfield'; }"
	"  if (t === 'textarea' || el.isContentEditable) return 'textfield'; if (t === 'select') return 'popup';"
	"  if (/^h[1-6]$/.test(t)) return 'heading'; if (t === 'img') return el.alt ? 'image' : null;"
	"  if (t === 'canvas') return 'canvas'; return null; };"
	"const shown = el => { const s = getComputedStyle(el); return s.visibility !== 'hidden' && s.display !== 'none' && +s.opacity > 0.01; };"
	"const visible = (el, r) => { if (r.width < 1 || r.height < 1) return false;"
	"  if (!all && (r.bottom < 0 || r.right < 0 || r.top > vh || r.left > vw)) return false; return shown(el); };"
	// Track protected editors and their containers before reading text-backed names (including aria-labelledby).
	"const protectedEditors = new Set(), containsProtected = new Set();"
	"for (const el of document.querySelectorAll('input, textarea, [contenteditable], [contenteditable] *, [role]')) {"
	"  const rl = role(el); if (!(el.matches('input,textarea') || el.isContentEditable ||"
	"    ['securefield','textfield','searchfield','textbox','searchbox','textview'].includes(rl))) continue;"
	"  if (el.type !== 'password' && rl !== 'securefield' && getComputedStyle(el).webkitTextSecurity === 'none' &&"
	"    !(el.autocomplete || '').split(/\\s+/).some(t=>['new-password','current-password'].includes(t))) continue;"
	"  protectedEditors.add(el); for (let n=el; n && !containsProtected.has(n); n=n.parentElement) containsProtected.add(n); }"
	"const safeText = el => { if (protectedEditors.has(el)) return '';"
	"  for (let n=el.parentElement; n; n=n.parentElement) if (protectedEditors.has(n)) return '';"
	"  if (!containsProtected.has(el)) return (el.innerText || el.textContent || '').trim();"
	"  const it = document.createTreeWalker(el, NodeFilter.SHOW_ELEMENT | NodeFilter.SHOW_TEXT, { acceptNode(n) {"
	"    if (n.nodeType === Node.TEXT_NODE) return NodeFilter.FILTER_ACCEPT;"
	"    return protectedEditors.has(n) || !shown(n) ? NodeFilter.FILTER_REJECT : NodeFilter.FILTER_SKIP; } });"
	"  const parts = []; for (let n = it.nextNode(); n; n = it.nextNode()) parts.push(n.data);"
	"  return parts.join('').trim(); };"
	"const name = el => { const l = el.getAttribute('aria-label'); if (l) return l;"
	"  const lb = el.getAttribute('aria-labelledby'); if (lb) { const txt = lb.trim().split(/\\s+/).map(id => { const n = document.getElementById(id); return n ? safeText(n) : ''; }).filter(Boolean).join(' '); if (txt) return txt; }"
	"  if (el.labels && el.labels.length) return safeText(el.labels[0]);"
	"  if (el.tagName === 'IMG') return el.alt; if (el.tagName === 'INPUT' && ['button','submit','reset'].includes(el.type)) return el.value;"
	"  if (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA') return el.placeholder || el.name || '';"
	"  return safeText(el); };"
	// an <iframe>: where its document's viewport sits (its content box), for the frame's own walk
	"const frame = el => { const r = el.getBoundingClientRect(); const s = getComputedStyle(el);"
	"  const pl = parseFloat(s.paddingLeft) || 0, pt = parseFloat(s.paddingTop) || 0, pr = parseFloat(s.paddingRight) || 0, pb = parseFloat(s.paddingBottom) || 0;"
	"  let src = ''; try { src = el.hasAttribute('srcdoc') ? 'about:srcdoc' : (el.src || 'about:blank'); } catch (e) {}"
	"  frames.push({ src, name: el.name || '', x: r.left + el.clientLeft + pl, y: r.top + el.clientTop + pt, w: Math.max(0, el.clientWidth - pl - pr),"
	"    h: Math.max(0, el.clientHeight - pt - pb), shown: r.width >= 1 && r.height >= 1 && shown(el) }); };"
	"const walk = (root) => { const it = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT); let el = it.currentNode;"
	"  while (el && out.length < 600) { let skip = false;"
	"    if (el.tagName === 'IFRAME' || el.tagName === 'FRAME') { frame(el); skip = true; }"
	"    const isPwd = protectedEditors.has(el); const r0 = isPwd ? 'securefield' : (skip ? null : role(el));"
	"    if (!skip && (r0 !== null || (el.childElementCount === 0 || [...el.childNodes].some(n => n.nodeType === 3 && n.textContent.trim().length > 1)))) {"
	"      const r = el.getBoundingClientRect();"
	"      if (visible(el, r)) {"
	"        let rl = r0; let label = rl && !isPwd ? name(el) : '';"
	"        if (!rl) { const own = [...el.childNodes].filter(n => n.nodeType === 3).map(n => n.textContent).join(' ').replace(/\\s+/g, ' ').trim();"
	"          if (own.length > 1) { rl = 'text'; label = own; } }"
	"        if (rl) {"
	"          const e = { role: rl, label: (label || '').replace(/\\s+/g, ' ').trim().slice(0, 300), x: r.left, y: r.top, w: r.width, h: r.height, key: key(el) };"
	"          if (el.id) e.id = el.id; if (!containsProtected.has(el) && 'value' in el && rl !== 'button' && el.value !== undefined && el.value !== '') e.value = String(el.value).slice(0, 300);"
	"          if (el.disabled) e.enabled = false; if (el.checked) e.selected = true; if (document.activeElement === el) e.focused = true;"
	"          if (rl === 'link') e.href = el.href; out.push(e);"
	"          if (r0 && rl !== 'text' && rl !== 'heading') skip = true; }"
	"      } }"
	"    if (skip || isPwd) { let n = it.nextSibling(); while (!n && it.parentNode()) n = it.nextSibling(); el = n; } else el = it.nextNode(); } };"
	"walk(document.body || document.documentElement);"
	"return JSON.stringify({ partial: out.length >= 600, url: location.href, title: document.title, sx: scrollX, sy: scrollY, vw, vh, items: out, frames });"
	"})()";

// The frames of a web view, parents before children: [{info: WKFrameInfo, parent: index or -1}]
static void flatten_frames(id node, int parent, NSMutableArray* out) {
	if (!node || out.count > 40) return;
	id info = [node isKindOfClass:[WKFrameInfo class]] ? node : ([node respondsToSelector:@selector(info)] ? [node valueForKey:@"info"] : nil);
	int me = (int)out.count;
	[out addObject:@{ @"info": info ?: [NSNull null], @"parent": @(parent) }];
	id kids = [node respondsToSelector:NSSelectorFromString(@"childFrames")] ? [node valueForKey:@"childFrames"] : nil;
	for (id c in kids) flatten_frames(c, me, out);
}

static NSString* frame_url(id info) {
	if (![info isKindOfClass:[WKFrameInfo class]]) return @"";
	return ((WKFrameInfo*)info).request.URL.absoluteString ?: @"";
}

// Places every frame's items in the main frame's client coordinates and converts them to screen points.
static char web_frame_map_key;
static NSArray* web_compose(WKWebView* v, NSArray* nodes, NSArray* results, BOOL all, NSDictionary* wv) {
	NSMutableArray* out = [NSMutableArray array];
	NSMutableDictionary* frames = [NSMutableDictionary dictionary];
	objc_setAssociatedObject(v, &web_frame_map_key, frames, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
	if (!results.count || ![results[0] isKindOfClass:[NSDictionary class]]) return out;
	NSDictionary* page = results[0];
	UIScrollView* sv = v.scrollView;
	CGFloat zoom = (isfinite(sv.zoomScale) && sv.zoomScale > 0) ? sv.zoomScale : 1;
	// the window's origin on the display (an iPad windowed app) and its part of the screen
	CGPoint woff = [wv[@"off"] CGPointValue];
	CGRect vis = CGRectIntersection(CGRectOffset(to_screen(v, v.bounds), woff.x, woff.y), [wv[@"clip"] CGRectValue]);
	BOOL vis_valid = !CGRectIsNull(vis) && !CGRectIsEmpty(vis)
		&& isfinite(vis.origin.x) && isfinite(vis.origin.y) && isfinite(vis.size.width) && isfinite(vis.size.height);
	if (!vis_valid) {
		if (!all) return out;
		vis = CGRectZero;
	}
	int win = [wv[@"win"] intValue], depth = [wv[@"depth"] intValue];
	double sx = [page[@"sx"] doubleValue], sy = [page[@"sy"] doubleValue];
	if (!isfinite(sx)) sx = 0;
	if (!isfinite(sy)) sy = 0;
	double vw = [page[@"vw"] doubleValue], vh = [page[@"vh"] doubleValue];
	if (!isfinite(vw) || vw < 0) vw = 0;
	if (!isfinite(vh) || vh < 0) vh = 0;
	NSUInteger n = nodes.count;
	CGPoint* off = calloc(n, sizeof(CGPoint));
	CGRect* clip = calloc(n, sizeof(CGRect));
	BOOL* placed = calloc(n, sizeof(BOOL));
	NSMutableArray* used = [NSMutableArray array];   // per frame: its <iframe> entries taken by a child
	for (NSUInteger i = 0; i < n; i++) [used addObject:[NSMutableIndexSet indexSet]];
	off[0] = CGPointZero;
	clip[0] = all ? CGRectInfinite : CGRectMake(0, 0, vw, vh);
	placed[0] = YES;
	int count = 0;
	for (NSUInteger i = 0; i < n; i++) {
		NSDictionary* res = [results[i] isKindOfClass:[NSDictionary class]] ? results[i] : nil;
		int p = [nodes[i][@"parent"] intValue];
		if (i > 0) {
			// a child frame: its <iframe> in the parent, by URL, else the parent's next unclaimed one (document order)
			NSDictionary* pres = (p >= 0 && placed[p] && [results[p] isKindOfClass:[NSDictionary class]]) ? results[p] : nil;
			NSArray* fr = pres[@"frames"];
			NSString* u1 = res[@"url"] ?: @"", *u2 = frame_url(nodes[i][@"info"]);
			NSInteger hit = NSNotFound;
			for (NSUInteger k = 0; k < fr.count && hit == NSNotFound; k++)
				if (![used[p] containsIndex:k] && ([fr[k][@"src"] isEqual:u1] || [fr[k][@"src"] isEqual:u2])) hit = k;
			for (NSUInteger k = 0; k < fr.count && hit == NSNotFound; k++)
				if (![used[p] containsIndex:k]) hit = k;
			if (hit == NSNotFound || ![fr[hit][@"shown"] boolValue]) {
				if (hit != NSNotFound) [used[p] addIndex:hit];
				alog("web: frame %lu (%s) not placed", (unsigned long)i, u1.UTF8String);
				continue;
			}
			[used[p] addIndex:hit];
			NSDictionary* f = fr[hit];
			double fx = [f[@"x"] doubleValue], fy = [f[@"y"] doubleValue], fw = [f[@"w"] doubleValue], fh = [f[@"h"] doubleValue];
			if (!isfinite(fx) || !isfinite(fy) || !isfinite(fw) || !isfinite(fh)) continue;
			off[i] = CGPointMake(off[p].x + fx, off[p].y + fy);
			CGRect box = CGRectMake(off[i].x, off[i].y, fw, fh);
			clip[i] = CGRectIntersection(clip[p], box);
			if (CGRectIsNull(clip[i]) || CGRectIsEmpty(clip[i])) continue;
			placed[i] = YES;
		}
		if (!res) continue;
		for (NSDictionary* it in res[@"items"]) {
			double ix = [it[@"x"] doubleValue], iy = [it[@"y"] doubleValue], iw = [it[@"w"] doubleValue], ih = [it[@"h"] doubleValue];
			if (!isfinite(ix) || !isfinite(iy) || !isfinite(iw) || !isfinite(ih)) continue;
			CGRect c = CGRectMake(ix + off[i].x, iy + off[i].y, iw, ih);
			// an item a frame's box cuts off: not visible (its part inside is what shows)
			BOOL inside = CGRectIntersectsRect(c, clip[i]);
			if (!inside && (i > 0 || !all)) continue;
			if (i > 0) c = CGRectIntersection(c, clip[i]);
			if (CGRectIsNull(c) || CGRectIsEmpty(c)) continue;
			// client rect -> page coordinates -> the scroll view's content coordinates -> screen
			CGPoint pc = CGPointMake((c.origin.x + sx) * zoom, (c.origin.y + sy) * zoom);
			CGPoint s = to_screen(sv, CGRectMake(pc.x, pc.y, 0, 0)).origin;
			s.x += woff.x, s.y += woff.y;
			CGRect f = CGRectMake(s.x, s.y, c.size.width * zoom, c.size.height * zoom);
			if (CGRectIsNull(f) || CGRectIsInfinite(f) || !isfinite(f.origin.x) || !isfinite(f.origin.y) || !isfinite(f.size.width) || !isfinite(f.size.height)) continue;
			BOOL on = vis_valid && CGRectIntersectsRect(f, vis);
			if (!on && !all) continue;
			NSMutableDictionary* d = [NSMutableDictionary dictionary];
			for (NSString* k in @[ @"role", @"label", @"value", @"id", @"enabled", @"selected", @"focused", @"href", @"key" ])
				if (it[k]) d[k] = it[k];
			d[@"oid"] = [NSString stringWithFormat:@"%@#%@", hex(v), it[@"key"] ?: @(count)];
			if ([it[@"focused"] boolValue]) frames[d[@"oid"]] = nodes[i][@"info"];
			count++;
			d[@"frame"] = @[ @(round(f.origin.x * 10) / 10), @(round(f.origin.y * 10) / 10), @(round(f.size.width * 10) / 10),
				@(round(f.size.height * 10) / 10) ];
			d[@"win"] = @(win);
			d[@"depth"] = @(depth + 1);
			d[@"web"] = @YES;
			if (i > 0) d[@"frame_url"] = res[@"url"] ?: @"";
			if (!on) d[@"offscreen"] = @YES;
			[out addObject:d];
		}
	}
	free(off);
	free(clip);
	free(placed);
	[out addObject:@{ @"role": @"webview", @"oid": hex(v), @"label": page[@"title"] ?: @"", @"value": page[@"url"] ?: @"",
		@"frame": @[ @(vis.origin.x), @(vis.origin.y), @(vis.size.width), @(vis.size.height) ], @"win": @(win), @"depth": @(depth),
		@"web": @YES, @"meta": @YES }];
	return out;
}

// Reads one web view: every frame's DOM, then done(items, pending) exactly once, on the main queue: when every frame
// answered, or at `deadline` seconds with the frames that did (pending: how many did not; a busy WebContent process
// must not cost the whole snapshot)
static void walk_web(NSDictionary* wv, BOOL all, double deadline, void (^done)(NSArray* items, int pending)) {
	WKWebView* v = wv[@"view"];
	NSString* js = [NSString stringWithFormat:kDomWalker, all ? @"true" : @"false"];
	__block BOOL finished = NO;
	__block NSArray* nodes = @[ @{ @"info": [NSNull null], @"parent": @(-1) } ];
	NSMutableArray* results = [NSMutableArray arrayWithObject:[NSNull null]];
	__block int waiting = 1, failed = 0;
	void (^finish)(void) = ^{
		if (finished) return;
		finished = YES;
		done(web_compose(v, nodes, results, all, wv), waiting + failed);
	};
	void (^eval)(id, NSUInteger) = ^(id info, NSUInteger i) {
		void (^got)(id, NSError*) = ^(id res, NSError* err) {
			if (finished) return;
			if (!err && [res isKindOfClass:[NSString class]]) {
				id page = [NSJSONSerialization JSONObjectWithData:[res dataUsingEncoding:NSUTF8StringEncoding] options:0 error:nil];
				if ([page isKindOfClass:[NSDictionary class]]) results[i] = page;
			} else {
				alog("web frame %lu: %s", (unsigned long)i, err.description.UTF8String ?: "no result");
			}
			if (results[i] == NSNull.null || [results[i][@"partial"] boolValue]) failed++;
			if (--waiting == 0) finish();
		};
		if (@available(iOS 14.0, *))
			[v evaluateJavaScript:js inFrame:[info isKindOfClass:[WKFrameInfo class]] ? info : nil inContentWorld:[WKContentWorld defaultClientWorld]
				completionHandler:got];
		else
			[v evaluateJavaScript:js completionHandler:got];
	};
	dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(deadline * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{ finish(); });
	// WebKit's frame tree (SPI, iOS 15+): every frame, iframes of other origins included
	SEL fs = NSSelectorFromString(@"_frames:");
	if (![v respondsToSelector:fs]) {
		eval(nil, 0);
		return;
	}
	((void (*)(id, SEL, id))objc_msgSend)(v, fs, ^(id root) {
		if (finished) return;
		NSMutableArray* fl = [NSMutableArray array];
		flatten_frames(root, -1, fl);
		if (fl.count > 40) failed++;
		if (fl.count < 2) {
			eval(nil, 0);
			return;
		}
		nodes = fl;
		while (results.count < fl.count) [results addObject:[NSNull null]];
		waiting = (int)fl.count;
		// the main frame through nil (its WKFrameInfo is the same frame)
		for (NSUInteger i = 0; i < fl.count; i++) eval(i == 0 ? nil : fl[i][@"info"], i);
	});
}

#endif

// ---------------------------------------------------------------------------------------------------------------------
static NSArray<UIWindow*>* visible_windows(void);

static UIResponder* first_responder(void) {
	// the scenes' windows, a view service's hosted window (watchOS's text input sheet), front first
	for (UIWindow* win in [visible_windows() reverseObjectEnumerator]) {
		if (![win respondsToSelector:@selector(firstResponder)]) continue;
		UIResponder* r = ((id(*)(id, SEL))objc_msgSend)(win, @selector(firstResponder));
		if (r) return r;
	}
	return nil;
}

// The focus engine's focused item (UIFocusSystem of a window's scene; tvOS: what the remote acts on). Looked up by
// name: UIFocusSystem is iOS 15+ / tvOS 15+ API.
static id focused_item(NSArray* wins) {
	Class fs = NSClassFromString(@"UIFocusSystem");
	SEL forEnv = NSSelectorFromString(@"focusSystemForEnvironment:");
	if (!fs || ![fs respondsToSelector:forEnv]) return nil;
	// (no UIScreen.focusedItem fallback: watchOS throws "Accessing the focus system through UIScreen is no longer
	// supported", and the whole answer was lost)
	@try {
		for (UIWindow* w in [wins reverseObjectEnumerator]) {
			id sys = ((id(*)(id, SEL, id))objc_msgSend)(fs, forEnv, w);
			id it = [sys respondsToSelector:@selector(focusedItem)] ? ((id(*)(id, SEL))objc_msgSend)(sys, @selector(focusedItem)) : nil;
			if (it) return it;
		}
	} @catch (id ex) {
	}
	return nil;
}

static NSArray<UIWindow*>* hosted_windows(void) {
	NSMutableArray* a = [NSMutableArray array];
	SEL all = NSSelectorFromString(@"allWindowsIncludingInternalWindows:onlyVisibleWindows:");
	if (![UIWindow respondsToSelector:all]) return a;
	NSArray* every = ((NSArray * (*)(id, SEL, BOOL, BOOL)) objc_msgSend)([UIWindow class], all, YES, YES);
	id scr = ((id(*)(id, SEL))objc_msgSend)(NSClassFromString(@"UIScreen"), NSSelectorFromString(@"mainScreen"));
	CGRect sb = scr ? ((CGRect(*)(id, SEL))objc_msgSend)(scr, @selector(bounds)) : CGRectNull;
	for (UIWindow* win in every) {
		if (![win isKindOfClass:[UIWindow class]]) continue;
		// an ExtensionKit UI extension's content (the photos picker, PHPickerViewController): a plain UIWindow of a
		// _UIHostedWindowScene, which is not one of the application's connected scenes
		BOOL ext_scene = win.windowScene && [NSStringFromClass([win.windowScene class]) isEqualToString:@"_UIHostedWindowScene"];
		if (!ext_scene && ![NSStringFromClass([win class]) isEqualToString:@"_UIHostedWindow"]) continue;
		if (win.hidden || win.alpha < 0.01 || !win.subviews.count || !win.rootViewController) continue;
		if (ext_scene ? win.bounds.size.width < 1 : (CGRectIsNull(sb) || !CGRectEqualToRect(win.bounds, sb))) continue;
		[a addObject:win];
	}
	return a;
}

static NSArray<UIWindow*>* visible_windows(void) {
	NSMutableArray* a = [NSMutableArray array];
	UIApplication* app = UIApplication.sharedApplication;
	for (UIScene* sc in app.connectedScenes) {
		if (![sc isKindOfClass:[UIWindowScene class]]) continue;
		if (sc.activationState == UISceneActivationStateBackground || sc.activationState == UISceneActivationStateUnattached) continue;
		for (UIWindow* win in ((UIWindowScene*)sc).windows) {
			if (win.hidden || win.alpha < 0.01 || win.bounds.size.width < 1) continue;
			[a addObject:win];
		}
	}
	// the software keyboard: UIKit's keyboard window (UIRemoteKeyboardWindow) is not one of a scene's windows; its keys
	// are what an agent reads while the keyboard is up (Toggle Software Keyboard, a disconnected hardware keyboard)
	SEL all = NSSelectorFromString(@"allWindowsIncludingInternalWindows:onlyVisibleWindows:");
	if ([UIWindow respondsToSelector:all]) {
		NSArray* every = ((NSArray * (*)(id, SEL, BOOL, BOOL)) objc_msgSend)([UIWindow class], all, YES, YES);
		for (UIWindow* win in every) {
			if (![win isKindOfClass:[UIWindow class]] || [a containsObject:win]) continue;
			if (![NSStringFromClass([win class]) containsString:@"Keyboard"]) continue;
			if (win.hidden || win.alpha < 0.01 || win.bounds.size.width < 1) continue;
			[a addObject:win];
		}
	}
	// a view service's content (watchOS's QuickboardViewService: the keyboard / Scribble sheet over an app) is in a
	// _UIHostedWindow outside the application's scenes; a full-screen one is the screen as it shows
	for (UIWindow* win in hosted_windows())
		if (![a containsObject:win]) [a addObject:win];
	// back to front
	[a sortWithOptions:NSSortStable usingComparator:^NSComparisonResult(UIWindow* x, UIWindow* y) {
		return x.windowLevel < y.windowLevel ? NSOrderedAscending : x.windowLevel > y.windowLevel ? NSOrderedDescending : NSOrderedSame;
	}];
	return a;
}

// A one-shot Core Animation animation still running in the window (a push, a sheet, an alert coming up): the host
// waits for it before it reports "the screen after" an action. Looping ones (spinners, the caret) do not count.
static NSString* g_anim_what;   // the animation animating_layer found (for X86SIM_AX_LOG and the answer)
static BOOL animating_layer(CALayer* l, int* budget) {
	if (--*budget < 0 || l.hidden) return NO;
	for (NSString* k in l.animationKeys) {
		CAAnimation* a = [l animationForKey:k];
		if (a.repeatCount > 1 || a.repeatDuration > 0 || a.duration > 3 || a.autoreverses) continue;
		// one that has run its course but stays (removedOnCompletion = NO, a fill mode keeping its end state): done
		CFTimeInterval now = [l convertTime:CACurrentMediaTime() fromLayer:nil];
		if (!a.removedOnCompletion && a.beginTime > 0 && now > a.beginTime + a.duration * MAX(1.0f, a.repeatCount) + 0.1) continue;
		g_anim_what = [NSString stringWithFormat:@"%@ %@ %@ %.2fs%@", NSStringFromClass([l.delegate class] ?: [l class]), k,
			NSStringFromClass([a class]), a.duration, a.removedOnCompletion ? @"" : @" (kept)"];
		return YES;
	}
	for (CALayer* c in l.sublayers)
		if (animating_layer(c, budget)) return YES;
	return NO;
}

// the screen in points: UIScreen where the platform has one (visionOS has none: the key window's bounds)
static CGRect screen_bounds(void) {
	id scr = ((id(*)(id, SEL))objc_msgSend)(NSClassFromString(@"UIScreen"), NSSelectorFromString(@"mainScreen"));
	if (scr) return ((CGRect(*)(id, SEL))objc_msgSend)(scr, @selector(bounds));
	for (UIWindow* w in visible_windows()) return to_screen(w, w.bounds);
	return CGRectMake(0, 0, 1, 1);
}
static double screen_scale(void) {
	id scr = ((id(*)(id, SEL))objc_msgSend)(NSClassFromString(@"UIScreen"), NSSelectorFromString(@"mainScreen"));
	if (scr) return ((CGFloat(*)(id, SEL))objc_msgSend)(scr, NSSelectorFromString(@"scale"));
	return 2;
}

// Where the window's scene is on the display (iPadOS windowed apps / Stage Manager, an iPhone app on an iPad): the
// scene's FBSSceneSettings frame. UIKit's screen coordinates are the scene's own (its origin is 0,0 wherever SpringBoard
// put the window); an agent's are the display's. (0, 0) for a full-screen scene and wherever there is no such frame.
static CGRect scene_frame(UIWindow* w, long* io) {
	CGRect r = CGRectNull;
	@try {
		id sc = w.windowScene;
		SEL fs = NSSelectorFromString(@"_FBSScene");
		id fbs = [sc respondsToSelector:fs] ? ((id(*)(id, SEL))objc_msgSend)(sc, fs) : nil;
		id set = [fbs respondsToSelector:@selector(settings)] ? ((id(*)(id, SEL))objc_msgSend)(fbs, @selector(settings)) : nil;
		if (![set respondsToSelector:@selector(frame)]) return r;
		r = ((CGRect(*)(id, SEL))objc_msgSend)(set, @selector(frame));
		if (io && [set respondsToSelector:@selector(interfaceOrientation)])
			*io = ((long(*)(id, SEL))objc_msgSend)(set, @selector(interfaceOrientation));
	} @catch (id ex) {
	}
	return r;
}

static CGRect window_screen(UIWindow* w);

static CGPoint window_origin(UIWindow* w) {
	long io = 1;
	CGRect r = scene_frame(w, &io);
	CGSize sz = w.bounds.size;
	CGPoint origin = CGPointZero;
	BOOL matched = NO;
	if (!CGRectIsNull(r)) {
		if (fabs(r.size.width - sz.width) < 1 && fabs(r.size.height - sz.height) < 1) {
			origin = r.origin;
			matched = YES;
		} else if (fabs(r.size.width - sz.height) < 1 && fabs(r.size.height - sz.width) < 1) {
			// a rotated interface: the scene's frame is in the display's own (portrait) coordinates; the window's origin is
			// the corner that is its top left in the interface's orientation
			// the window's own screen (a two-screen phone's inner one), else the main screen
			id scr = w.windowScene ? [w.windowScene valueForKey:@"screen"] : nil;
			if (!scr) scr = ((id(*)(id, SEL))objc_msgSend)(NSClassFromString(@"UIScreen"), NSSelectorFromString(@"mainScreen"));
			if (!scr) return CGPointZero;
			CGRect d = ((CGRect(*)(id, SEL))objc_msgSend)(scr, NSSelectorFromString(@"nativeBounds"));
			double scale = ((CGFloat(*)(id, SEL))objc_msgSend)(scr, NSSelectorFromString(@"scale"));
			if (scale <= 0) scale = screen_scale();
			double W = d.size.width / scale, H = d.size.height / scale;   // the display, portrait, points
			if (io == 4) {   // UIInterfaceOrientationLandscapeLeft: home button on the left; interface x = H - (y + h)
				origin = CGPointMake(H - (r.origin.y + r.size.height), r.origin.x);
				matched = YES;
			} else if (io == 3) {   // LandscapeRight
				origin = CGPointMake(r.origin.y, W - (r.origin.x + r.size.width));
				matched = YES;
			}
		}
	}
	// ExtensionKit modal sheets (_UIHostedWindowScene: PHPicker, CNContactPicker, UIDocumentPicker) report
	// sheet-local origin (0, 0) with height < display height. Infer display origin without double-offsetting.
	if (fabs(origin.x) < 1 && fabs(origin.y) < 1 && w.windowScene &&
	    [NSStringFromClass([w.windowScene class]) isEqualToString:@"_UIHostedWindowScene"]) {
		CGRect sb = window_screen(w);
		CGRect wb = to_screen(w, w.bounds);
		if (sb.size.width >= 1 && sb.size.height >= 1 &&
		    fabs(wb.origin.x) < 1 && fabs(wb.origin.y) < 1 &&
		    sz.height > 100 && sz.height < sb.size.height - 10) {
			if (fabs(sz.width - sb.size.width) < 1.5) {
				// Full-width iPhone page sheet (.large or .medium detent): flush with display bottom.
				return CGPointMake(0, sb.size.height - sz.height);
			}
			if (sz.width > 100 && sz.width < sb.size.width - 10) {
				// Narrower iPad form/page sheet: centered on display.
				return CGPointMake(floor((sb.size.width - sz.width) * 0.5), floor((sb.size.height - sz.height) * 0.5));
			}
		}
	}
	return matched ? origin : CGPointZero;
}

// A window that keeps the display's portrait coordinates while the interface is landscape (SpringBoard's
// SBMainSwitcherWindow: window controls, resize grabbers): the interface orientation its frames are turned by, else 0
static long window_rot(UIWindow* win, CGSize screen, CGSize* portrait) {
	CGSize b = win.bounds.size;
	*portrait = CGSizeMake(MIN(screen.width, screen.height), MAX(screen.width, screen.height));
	if (screen.width <= screen.height || fabs(b.width - screen.height) > 1 || fabs(b.height - screen.width) > 1) return 0;
	// the interface's orientation: a scene that turned with it (UIWindowScene.interfaceOrientation of a landscape window)
	for (UIScene* sc in UIApplication.sharedApplication.connectedScenes) {
		if (![sc isKindOfClass:[UIWindowScene class]]) continue;
		for (UIWindow* o in ((UIWindowScene*)sc).windows)
			if (o.bounds.size.width > o.bounds.size.height) {
				long io = ((long(*)(id, SEL))objc_msgSend)(sc, NSSelectorFromString(@"interfaceOrientation"));
				if (io == 3 || io == 4) return io;
			}
	}
	return 0;
}

// The process's state on screen: the application's, or a foreground scene's when the application says background (a
// view service such as watchOS's QuickboardViewService, the keyboard over an app, stays "background" while its
// hosted scene is up)
static NSString* app_state(void) {
	UIApplication* app = UIApplication.sharedApplication;
	UIApplicationState st = app.applicationState;
	if (st == UIApplicationStateActive) return @"active";
	NSString* best = st == UIApplicationStateInactive ? @"inactive" : @"background";
	if (hosted_windows().count) return @"active";
	for (UIScene* sc in app.connectedScenes) {
		if (sc.activationState == UISceneActivationStateForegroundActive) return @"active";
		if (sc.activationState == UISceneActivationStateForegroundInactive) best = @"inactive";
	}
	return best;
}

// The bounds of the screen a window is on (its coordinates are that screen's: UIAccessibilityConvertFrameToScreenCoordinates)
static CGRect window_screen(UIWindow* w) {
	id scr = w.windowScene ? [w.windowScene valueForKey:@"screen"] : nil;
	if (scr) return ((CGRect(*)(id, SEL))objc_msgSend)(scr, @selector(bounds));
	return screen_bounds();
}

// A screen's display (simfb names them x86Sim-main-display, x86Sim-display-<id>) and how its coordinate space (which
// turns with the interface) sits in its fixed one (the screen's own, whatever the interface does): where the unit x
// vector goes, and the fixed bounds. The host turns touches by that, so it needs no table of orientation names.
static void screen_geometry(id scr, NSMutableDictionary* d) {
	if (!scr) return;
	@try { id did = [scr valueForKey:@"_displayID"]; if (did) d[@"display"] = [did description]; } @catch (id ex) {}
	@try {
		id cs = [scr valueForKey:@"coordinateSpace"], fs = [scr valueForKey:@"fixedCoordinateSpace"];
		if (cs && fs) {
			SEL conv = NSSelectorFromString(@"convertPoint:toCoordinateSpace:");
			CGPoint o = ((CGPoint(*)(id, SEL, CGPoint, id))objc_msgSend)(cs, conv, CGPointMake(0, 0), fs);
			CGPoint x = ((CGPoint(*)(id, SEL, CGPoint, id))objc_msgSend)(cs, conv, CGPointMake(100, 0), fs);
			CGRect fb = ((CGRect(*)(id, SEL))objc_msgSend)(fs, @selector(bounds));
			d[@"fixed"] = @[ @(round((x.x - o.x) / 100)), @(round((x.y - o.y) / 100)) ];
			d[@"fixed_size"] = @[ @(fb.size.width), @(fb.size.height) ];
		}
	} @catch (id ex) {}
}

// UIWindowScene.interfaceOrientation (by name: tvOS / watchOS headers mark it unavailable)
static NSNumber* orient_of(UIWindowScene* sc) {
	@try { id o = [sc valueForKey:@"interfaceOrientation"]; return [o isKindOfClass:[NSNumber class]] ? o : @0; } @catch (id ex) { return @0; }
}

static id msg0(id o, NSString* sel) {
	SEL s = NSSelectorFromString(sel);
	return o && [o respondsToSelector:s] ? ((id(*)(id, SEL))objc_msgSend)(o, s) : nil;
}
static long msgl(id o, NSString* sel, long dflt) {
	SEL s = NSSelectorFromString(sel);
	return o && [o respondsToSelector:s] ? ((long(*)(id, SEL))objc_msgSend)(o, s) : dflt;
}
static int msgi(id o, NSString* sel) {
	SEL s = NSSelectorFromString(sel);
	return o && [o respondsToSelector:s] ? ((int(*)(id, SEL))objc_msgSend)(o, s) : 0;
}
static BOOL msgb(id o, NSString* sel) {
	SEL s = NSSelectorFromString(sel);
	return o && [o respondsToSelector:s] ? ((BOOL(*)(id, SEL))objc_msgSend)(o, s) : NO;
}

// SpringBoard: whether the device is locked (the Lock Screen / Cover Sheet is up with the UI locked), and the
// processes FrontBoard has suspended (FBProcessTaskStateSuspended): a view service such as SafariViewService keeps a
// foreground scene, and with it its .fg marker, after the app that hosted it closed it, but RunningBoard suspended it
// and it answers nobody. The host stops asking those.
static void springboard_info(NSMutableDictionary* d) {
	@try {
		Class lm = NSClassFromString(@"SBLockScreenManager");
		id m = msg0(lm, @"sharedInstanceIfExists") ?: msg0(lm, @"sharedInstance");
		if (m && [m respondsToSelector:NSSelectorFromString(@"isUILocked")]) d[@"locked"] = @(msgb(m, @"isUILocked"));
	} @catch (id ex) {
	}
	@try {
		id pm = msg0(NSClassFromString(@"FBProcessManager"), @"sharedInstance");
		NSArray* all = msg0(pm, @"allProcesses");
		NSMutableArray* sus = [NSMutableArray array];
		for (id p in [all isKindOfClass:[NSArray class]] ? all : @[]) {
			id st = msg0(p, @"state");
			int pid = msgi(p, @"pid") ?: msgi(st, @"pid");
			if (pid > 0 && msgl(st, @"taskState", 0) == 3) [sus addObject:@(pid)];   // FBProcessTaskStateSuspended
		}
		d[@"suspended"] = sus;
	} @catch (id ex) {
	}
}

static NSMutableDictionary* info(void) {
	UIApplication* app = UIApplication.sharedApplication;
	NSMutableDictionary* d = [NSMutableDictionary dictionary];
	d[@"pid"] = @(getpid());
	d[@"bundle"] = NSBundle.mainBundle.bundleIdentifier ?: [NSString stringWithUTF8String:getprogname()];
	d[@"process"] = [NSString stringWithUTF8String:getprogname()];
	if (!app) {
		d[@"state"] = @"none";
		return d;
	}
	d[@"state"] = app_state();
	CGRect b = screen_bounds();
	d[@"screen"] = @[ @(b.size.width), @(b.size.height), @(screen_scale()) ];
	NSMutableArray* ws = [NSMutableArray array];
	NSArray* vw = visible_windows();
	UIWindow* primary = nil;
	for (UIWindow* w in vw) {
		CGRect f = to_screen(w, w.bounds);
		CGPoint wo = window_origin(w);
		f = CGRectOffset(f, wo.x, wo.y);
		NSMutableDictionary* wd = [@{ @"class": NSStringFromClass([w class]), @"level": @(w.windowLevel), @"key": @(w.isKeyWindow),
			@"frame": @[ @(f.origin.x), @(f.origin.y), @(f.size.width), @(f.size.height) ] } mutableCopy];
		long io = 0;
		CGRect sf = scene_frame(w, &io);
		if (!CGRectIsNull(sf)) wd[@"scene"] = @[ @(sf.origin.x), @(sf.origin.y), @(sf.size.width), @(sf.size.height), @(io) ];
		if (wo.x || wo.y) wd[@"origin"] = @[ @(wo.x), @(wo.y) ];
		UIWindowScene* sc = w.windowScene;
		if (sc) wd[@"orient"] = orient_of(sc);
		id scr = sc ? [sc valueForKey:@"screen"] : nil;
		if (scr) {
			CGRect sb = ((CGRect(*)(id, SEL))objc_msgSend)(scr, @selector(bounds));
			wd[@"screen"] = @[ @(sb.size.width), @(sb.size.height) ];
			screen_geometry(scr, wd);
		}
		[ws addObject:wd];
		// the window that says how this process sees the screen: its key window, else its largest
		CGFloat area = w.bounds.size.width * w.bounds.size.height, parea = primary.bounds.size.width * primary.bounds.size.height;
		if (!primary || (w.isKeyWindow && !primary.isKeyWindow) || (!primary.isKeyWindow && area > parea)) primary = w;
	}
	d[@"windows"] = ws;
	// the interface orientation (UIInterfaceOrientation: 1 portrait, 2 upside down, 3 landscape left, 4 landscape right)
	// and the screen of the primary window: frames are in that screen's coordinate space, which turns with the interface
	// (a portrait-only app on a phone held landscape stays portrait); on a two-screen phone, the screen it is on
	if (primary.windowScene) {
		d[@"orient"] = orient_of(primary.windowScene);
		id scr = [primary.windowScene valueForKey:@"screen"];
		if (scr) {
			CGRect sb = ((CGRect(*)(id, SEL))objc_msgSend)(scr, @selector(bounds));
			d[@"screen"] = @[ @(sb.size.width), @(sb.size.height), @(((CGFloat(*)(id, SEL))objc_msgSend)(scr, NSSelectorFromString(@"scale"))) ];
			id main = ((id(*)(id, SEL))objc_msgSend)(NSClassFromString(@"UIScreen"), NSSelectorFromString(@"mainScreen"));
			d[@"main_screen"] = @(scr == main);
			screen_geometry(scr, d);
		}
	}
	d[@"ax"] = @(atomic_load(&g_ax_loaded));
	if (atomic_load(&g_ax_loaded)) d[@"ax_loaded"] = @(ax_initial_load_finished());
	if ([d[@"bundle"] isEqualToString:@"com.apple.springboard"]) springboard_info(d);
	return d;
}


// ---------------------------------------------------------------------------------------------------------------------
// The inspector (tree full): what Xcode's Accessibility Inspector shows of an element beyond the snapshot, and what the
// audit needs (the text's font, color and truncation; interactive views VoiceOver cannot reach).

// view_of (the view an element is, or the nearest view among its containers): defined with the stable keys above

static UIViewController* controller_of(UIView* v) {
	for (UIResponder* r = v; r; r = r.nextResponder)
		if ([r isKindOfClass:[UIViewController class]]) return (UIViewController*)r;
	return nil;
}

static NSArray* rgba(UIColor* c, UIView* v) {
	if (![c isKindOfClass:[UIColor class]]) return nil;
	@try {
		if (v && [c respondsToSelector:@selector(resolvedColorWithTraitCollection:)]) c = [c resolvedColorWithTraitCollection:v.traitCollection];
		CGFloat r = 0, g = 0, b = 0, a = 0, wh = 0;
		if (![c getRed:&r green:&g blue:&b alpha:&a]) {
			if (![c getWhite:&wh alpha:&a]) return nil;
			r = g = b = wh;
		}
		return @[ @(lround(MIN(1, MAX(0, r)) * 255)), @(lround(MIN(1, MAX(0, g)) * 255)), @(lround(MIN(1, MAX(0, b)) * 255)), @(round(a * 100) / 100) ];
	} @catch (id ex) {
		return nil;
	}
}

static NSArray* all_trait_names(uint64_t t) {
	NSMutableArray* a = [NSMutableArray array];
	struct { uint64_t bit; const char* name; } map[] = {
		{ UIAccessibilityTraitButton, "button" }, { UIAccessibilityTraitLink, "link" }, { UIAccessibilityTraitImage, "image" },
		{ UIAccessibilityTraitSelected, "selected" }, { UIAccessibilityTraitPlaysSound, "playsSound" },
		{ UIAccessibilityTraitKeyboardKey, "keyboardKey" }, { UIAccessibilityTraitStaticText, "staticText" },
		{ UIAccessibilityTraitSummaryElement, "summaryElement" }, { UIAccessibilityTraitNotEnabled, "notEnabled" },
		{ UIAccessibilityTraitUpdatesFrequently, "updatesFrequently" }, { UIAccessibilityTraitSearchField, "searchField" },
		{ UIAccessibilityTraitStartsMediaSession, "startsMediaSession" }, { UIAccessibilityTraitAdjustable, "adjustable" },
		{ UIAccessibilityTraitAllowsDirectInteraction, "allowsDirectInteraction" }, { UIAccessibilityTraitCausesPageTurn, "causesPageTurn" },
		{ UIAccessibilityTraitTabBar, "tabBar" }, { UIAccessibilityTraitHeader, "header" }, { kTraitTextEntry, "textEntry" },
		{ kTraitIsEditing, "isEditing" },
	};
	for (size_t i = 0; i < sizeof(map) / sizeof(map[0]); i++)
		if (t & map[i].bit) [a addObject:@(map[i].name)];
	if (@available(iOS 17.0, tvOS 17.0, watchOS 10.0, *)) {
		if (t & UIAccessibilityTraitToggleButton) [a addObject:@"toggleButton"];
		if (t & UIAccessibilityTraitSupportsZoom) [a addObject:@"supportsZoom"];
	}
	return a;
}

static NSString* text_of(UIView* v) { @try { return str([v valueForKey:@"text"]); } @catch (id ex) { return nil; } }

// the labels that draw an element's text: the element itself (a label, field, text view), a button's title, else the
// visible labels inside it (a table cell's title and detail)
static NSArray<UIView*>* text_views(UIView* v) {
	if (!v || simax_input_privacy(v, 0) != 0) return @[];
	if (is(v, @"UILabel") || is(v, @"UITextField") || is(v, @"UITextView")) return @[ v ];
	if (is(v, @"UIButton")) {
		UIView* tl = nil;
		@try { tl = [v valueForKey:@"titleLabel"]; } @catch (id ex) { tl = nil; }
		if (tl && !tl.hidden && simax_input_privacy(tl, 0) == 0 && text_of(tl)) return @[ tl ];
	}
	NSMutableArray* found = [NSMutableArray array];
	NSMutableArray* q = [NSMutableArray arrayWithObject:v];
	for (int n = 0; q.count && n < 80 && found.count < 6; n++) {
		UIView* x = q[0];
		[q removeObjectAtIndex:0];
		if (x != v && (view_hidden(x) || simax_input_privacy(x, 0) != 0)) continue;
		if (x != v && is(x, @"UILabel") && text_of(x)) { [found addObject:x]; continue; }
		[q addObjectsFromArray:x.subviews];
	}
	return found;
}

// a label that does not show all its text (cut with an ellipsis, or lines cut off at the bottom)
static BOOL label_truncated(UIView* l) {
	if (!is(l, @"UILabel")) return NO;
	@try {
		CGSize b = l.bounds.size;
		if (b.width < 1 || !text_of(l)) return NO;
		SEL tr = @selector(textRectForBounds:limitedToNumberOfLines:);
		CGRect (*rect)(id, SEL, CGRect, NSInteger) = (CGRect(*)(id, SEL, CGRect, NSInteger))objc_msgSend;
		NSInteger lines = [[l valueForKey:@"numberOfLines"] integerValue];
		if (lines == 1) {
			if ([[l valueForKey:@"adjustsFontSizeToFitWidth"] boolValue]) return NO;
			CGRect one = rect(l, tr, CGRectMake(0, 0, CGFLOAT_MAX, CGFLOAT_MAX), 1);
			return one.size.width > b.width + 1;
		}
		CGRect need = rect(l, tr, CGRectMake(0, 0, b.width, CGFLOAT_MAX), 0);
		return need.size.height > b.height + 1;
	} @catch (id ex) {
		return NO;
	}
}

static BOOL gesture_tap(UIView* v) {
	for (UIGestureRecognizer* g in v.gestureRecognizers) {
		if (!g.enabled) continue;
		NSString* c = NSStringFromClass([g class]);
		if ([c hasPrefix:@"_"]) continue;
		if ([g isKindOfClass:[UITapGestureRecognizer class]] || [g isKindOfClass:[UILongPressGestureRecognizer class]]) return YES;
	}
	return NO;
}

static NSString* names_of(id o) {
	@try {
		if ([o respondsToSelector:@selector(name)]) return str([o name]);
	} @catch (id ex) {
	}
	return nil;
}

static void more_of(Walk* w, id e, uint64_t t, NSMutableDictionary* d) {
	NSMutableDictionary* m = [NSMutableDictionary dictionary];
	@try {
		m[@"class"] = NSStringFromClass([e class]);
		m[@"traits_raw"] = @(t);
		m[@"traits_all"] = all_trait_names(t);
		NSString* lang = [e respondsToSelector:@selector(accessibilityLanguage)] ? str([e accessibilityLanguage]) : nil;
		if (lang) m[@"lang"] = lang;
		NSArray* ca = [e respondsToSelector:@selector(accessibilityCustomActions)] ? [e accessibilityCustomActions] : nil;
		NSMutableArray* cn = [NSMutableArray array];
		for (id a in ca) { NSString* n = names_of(a); if (n) [cn addObject:n]; }
		if (cn.count) m[@"custom_actions"] = cn;
		NSArray* ro = [e respondsToSelector:@selector(accessibilityCustomRotors)] ? [e accessibilityCustomRotors] : nil;
		NSMutableArray* rn = [NSMutableArray array];
		for (id r in ro) {
			NSString* n = names_of(r);
			if (!n && [r respondsToSelector:@selector(systemRotorType)]) n = [NSString stringWithFormat:@"system rotor %ld", (long)[r systemRotorType]];
			if (n) [rn addObject:n];
		}
		if (rn.count) m[@"rotors"] = rn;
		SEL uil = NSSelectorFromString(@"accessibilityUserInputLabels");
		if ([e respondsToSelector:uil]) {
			NSArray* ul = ((id(*)(id, SEL))objc_msgSend)(e, uil);
			if ([ul isKindOfClass:[NSArray class]] && ul.count) m[@"input_labels"] = [ul subarrayWithRange:NSMakeRange(0, MIN(ul.count, 8))];
		}
		SEL rui = NSSelectorFromString(@"accessibilityRespondsToUserInteraction");
		if ([e respondsToSelector:rui]) m[@"interactive"] = @(((BOOL(*)(id, SEL))objc_msgSend)(e, rui));
		CGPoint ap = [e accessibilityActivationPoint];
		CGRect apr = place(w, CGRectMake(ap.x, ap.y, 0, 0));
		m[@"activation"] = @[ @(round(apr.origin.x * 10) / 10), @(round(apr.origin.y * 10) / 10) ];
		if ([e respondsToSelector:@selector(accessibilityViewIsModal)] && [e accessibilityViewIsModal]) m[@"modal"] = @YES;
		if ([e respondsToSelector:@selector(accessibilityNavigationStyle)] && [e accessibilityNavigationStyle] != UIAccessibilityNavigationStyleAutomatic)
			m[@"navigation_style"] = @([e accessibilityNavigationStyle]);
		UIView* v = view_of(e);
		if (v) {
			m[@"view"] = NSStringFromClass([v class]);
			UIViewController* vc = controller_of(v);
			if (vc) m[@"controller"] = NSStringFromClass([vc class]);
			// what the hidden-interactive scan leaves alone: the element's view and what holds it
			if (e == v) [w->covered addObject:[NSValue valueWithPointer:(__bridge void*)v]];
			for (UIView* x = v; x; x = x.superview) {
				NSValue* k = [NSValue valueWithPointer:(__bridge void*)x];
				if ([w->holds containsObject:k]) break;
				[w->holds addObject:k];
			}
		}
		if (w->path.count) m[@"path"] = w->path.count > 12 ? [w->path subarrayWithRange:NSMakeRange(w->path.count - 12, 12)] : [w->path copy];
		if ([e isKindOfClass:[UIView class]]) {
			UIView* ev = e;
			if ([ev isKindOfClass:[UIControl class]]) m[@"tap"] = @"control";
			else if (gesture_tap(ev)) m[@"tap"] = @"gesture";
		}
		// the text it draws: font, color, Dynamic Type, cut off (skip protected inputs so no secret text leaks)
		int priv = simax_input_privacy(e, t);
		UIView* tv0 = priv == 0 ? ([e isKindOfClass:[UIView class]] ? e : ([NSStringFromClass([v class]) containsString:@"Cell"] ? v : nil)) : nil;
		NSArray* tvs = text_views(tv0);
		if (tvs.count) {
			UIView* tv = tvs[0];
			UIFont* f = [tv valueForKey:@"font"];
			if ([f isKindOfClass:[UIFont class]]) {
				BOOL bold = (f.fontDescriptor.symbolicTraits & UIFontDescriptorTraitBold) != 0;
				m[@"font"] = @{ @"size": @(round(f.pointSize * 10) / 10), @"bold": @(bold), @"name": f.fontName ?: @"" };
			}
			if ([tv respondsToSelector:@selector(adjustsFontForContentSizeCategory)])
				m[@"dynamic_type"] = @([[tv valueForKey:@"adjustsFontForContentSizeCategory"] boolValue]);
			NSArray* fg = rgba([tv valueForKey:@"textColor"], tv);
			if (fg) m[@"fg"] = fg;
			for (UIView* l in tvs)
				if (label_truncated(l)) {
					m[@"truncated"] = text_of(l) ?: @"";
					break;
				}
			m[@"text_class"] = NSStringFromClass([tv class]);
		}
	} @catch (id ex) {
		m[@"error"] = simax_input_privacy(e, t) == 0 ? ([ex description] ?: @"?") : @"protected";
	}
	d[@"more"] = m;
}

// Interactive views VoiceOver cannot reach: a control or a view with a tap / long press recognizer that is not an
// element, not inside one and holds none (accessibilityElementsHidden above it, isAccessibilityElement NO with nothing
// inside). Full-window views (a tap to dismiss the keyboard) and UIKit's own private views are left out.
static void hidden_scan(Walk* w, NSArray* wins, NSMutableArray* out) {
	for (int i = 0; i < (int)wins.count; i++) {
		UIWindow* win = wins[i];
		if ([NSStringFromClass([win class]) containsString:@"Keyboard"]) continue;
		w->screen = window_screen(win);
		w->off = window_origin(win);
		w->rot = window_rot(win, w->screen.size, &w->portrait);
		CGRect clip = CGRectIntersection(w->screen, place(w, to_screen(win, win.bounds)));
		double warea = win.bounds.size.width * win.bounds.size.height;
		NSMutableArray* stack = [NSMutableArray arrayWithObject:win];
		int budget = 8000;
		while (stack.count && budget-- > 0 && out.count < 60) {
			UIView* v = stack.lastObject;
			[stack removeLastObject];
			if (v.hidden || v.alpha < 0.01) continue;
			NSValue* k = [NSValue valueWithPointer:(__bridge void*)v];
			if ([w->covered containsObject:k]) continue;   // an element: what is inside it is its business
			NSString* cls = NSStringFromClass([v class]);
			BOOL control = [v isKindOfClass:[UIControl class]] && [(UIControl*)v isEnabled];
			BOOL tap = !control && gesture_tap(v);
			if ((control || tap) && v.userInteractionEnabled && ![w->holds containsObject:k] && ![v isKindOfClass:[UIWindow class]] &&
			    ![v isKindOfClass:[UIScrollView class]] && ![cls hasPrefix:@"_"] && v.bounds.size.width * v.bounds.size.height < warea * 0.5) {
				CGRect f = place(w, to_screen(v, v.bounds));
				if (CGRectIntersectsRect(f, clip) && f.size.width >= 4 && f.size.height >= 4) {
					NSString* why = nil;
					for (UIView* x = v; x; x = x.superview)
						if (x.accessibilityElementsHidden) {
							why = x == v ? @"accessibilityElementsHidden is set on it" : [NSString stringWithFormat:@"accessibilityElementsHidden on its ancestor %@", NSStringFromClass([x class])];
							break;
						}
					if (!why) why = @"not an accessibility element (isAccessibilityElement NO) and holds none: VoiceOver skips it";
					NSMutableDictionary* h = [NSMutableDictionary dictionary];
					h[@"class"] = cls;
					h[@"kind"] = control ? @"control" : @"gesture";
					h[@"frame"] = @[ @(round(f.origin.x * 10) / 10), @(round(f.origin.y * 10) / 10), @(round(f.size.width * 10) / 10), @(round(f.size.height * 10) / 10) ];
					h[@"why"] = why;
					h[@"win"] = @(i);
					h[@"oid"] = hex(v);
					NSString* l = str(v.accessibilityLabel);
					if (l) h[@"label"] = l;
					UIViewController* vc = controller_of(v);
					if (vc) h[@"controller"] = NSStringFromClass([vc class]);
					[out addObject:h];
					continue;
				}
			}
			[stack addObjectsFromArray:v.subviews];
		}
	}
}

// the focused item's rect on the screen (CGRectNull: unknown)
static CGRect focus_frame_of(id item) {
	CGRect ff = CGRectNull;
	if (!item) return ff;
		@try {
			if ([item isKindOfClass:[UIView class]]) {
				UIView* fv = item;
				CGPoint o = fv.window ? window_origin(fv.window) : CGPointZero;
				ff = CGRectOffset(to_screen(fv, fv.bounds), o.x, o.y);
			}
			else if ([item respondsToSelector:@selector(frame)] && [item respondsToSelector:@selector(coordinateSpace)]) {
				CGRect r = ((CGRect(*)(id, SEL))objc_msgSend)(item, @selector(frame));
				id<UICoordinateSpace> cs = ((id(*)(id, SEL))objc_msgSend)(item, @selector(coordinateSpace));
				id scr = ((id(*)(id, SEL))objc_msgSend)(NSClassFromString(@"UIScreen"), NSSelectorFromString(@"mainScreen"));
				id<UICoordinateSpace> to = scr ? ((id(*)(id, SEL))objc_msgSend)(scr, NSSelectorFromString(@"coordinateSpace")) : nil;
				ff = to ? [cs convertRect:r toCoordinateSpace:to] : r;
			}
		} @catch (id ex) {
		}
	return ff;
}

static id input_target(UIResponder* responder, NSString* oid, const char** missOut);
static UIResponder* native_writer(UIResponder* responder, id target);
static void tree(NSDictionary* req, void (^reply)(NSDictionary*));

// The walk once the accessibility bundles load_ax() asked for are in (they load on the main queue, after this
// request: waited for without blocking it), or at `until`: then the answer says ax_fresh and the host asks again.
// In: AXCodeLoader says its initial load finished, or UIKit's bundle is in and no image has loaded for 400 ms (in
// Apple's simulator the loader's flag can stay off for seconds after the labels are all there: Settings had them at
// 0.4 s, the flag still off at 4 s; here a fresh boot's SpringBoard loads its ~140 bundles in bursts < 0.25 s apart).
static void tree_when_ax_loaded(NSDictionary* req, void (^reply)(NSDictionary*), uint64_t until, uint32_t images, uint64_t since) {
	uint64_t now = clock_gettime_nsec_np(CLOCK_MONOTONIC);
	uint32_t n = _dyld_image_count();
	if (n != images) images = n, since = now;
	bool done = ax_initial_load_finished() == 1 || (now - since >= 400 * NSEC_PER_MSEC && uikit_ax_loaded());
	if (done || now >= until) {
		alog("ax: bundles %s", done ? "loaded" : "still loading: answering without them");
		tree(req, done ? reply : ^(NSDictionary* r) {
			NSMutableDictionary* m = [r mutableCopy];
			m[@"ax_fresh"] = @YES;
			reply(m);
		});
		return;
	}
	dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 20 * NSEC_PER_MSEC), dispatch_get_main_queue(), ^{
		tree_when_ax_loaded(req, reply, until, images, since);
	});
}

static void tree(NSDictionary* req, void (^reply)(NSDictionary*)) {
	NSMutableDictionary* d = info();
	// fg: only a process on screen walks (a background app answers its state and nothing else, and loads nothing)
	if ([req[@"fg"] boolValue] && ![d[@"state"] isEqualToString:@"active"] && ![d[@"state"] isEqualToString:@"inactive"]) {
		reply(d);
		return;
	}
	if (![req[@"noax"] boolValue] && load_ax()) {
		// accessibility just turned on here: the first answer waits for the bundles (a fresh boot's SpringBoard: ~0.7 s)
		// for at most half the request's time (2 s), so that it has the labels. A runtime without UIKit's loader of
		// them (AXCodeLoader): answered now, and the host asks again (ax_fresh).
		if (ax_initial_load_finished() >= 0) {
			id tv = req[@"timeout"];
			double t = [tv isKindOfClass:[NSNumber class]] ? [tv doubleValue] : 5.0;
			uint64_t now = clock_gettime_nsec_np(CLOCK_MONOTONIC);
			tree_when_ax_loaded(req, reply, now + (uint64_t)(MIN(2.0, MAX(0.1, t * 0.5)) * NSEC_PER_SEC), _dyld_image_count(), now);
			return;
		}
		d[@"ax_fresh"] = @YES;
	}
	if (![req[@"noax"] boolValue]) simax_engines_screen_reader();
	if (!UIApplication.sharedApplication) {
		reply(d);
		return;
	}
	Walk w = { 0 };
	w.out = [NSMutableArray array];
	w.webviews = [NSMutableArray array];
	w.seen = [NSMutableSet set];
	w.nth = [NSMutableDictionary dictionary];
	w.screen = screen_bounds();
	w.all = [req[@"all"] boolValue];
	w.focus = first_responder();
	w.budget = 20000;
	snapshot_objects = [NSMutableDictionary dictionary];
	w.pixels = [NSMutableArray array];
	if ([req[@"full"] boolValue]) {
		w.full = YES;
		w.path = [NSMutableArray array];
		w.covered = [NSMutableSet set];
		w.holds = [NSMutableSet set];
	}
	NSArray* wins = visible_windows();
	w.focus_item = focused_item(wins);
	w.focus_frame = focus_frame_of(w.focus_item);
	// front to back: a modal window on top (an alert) hides the windows below it from VoiceOver too, but they are still
	// on screen; the host decides (it knows every process's windows)
	for (int i = 0; i < (int)wins.count; i++) {
		w.win = i;
		w.screen = window_screen(wins[i]);
		w.off = window_origin(wins[i]);
		w.rot = window_rot(wins[i], w.screen.size, &w.portrait);
		w.clip = CGRectIntersection(w.screen, place(&w, to_screen(wins[i], [wins[i] bounds])));
		walk(&w, wins[i], 0, nil);
	}
	BOOL isPartial = (w.budget < 0 || w.partial);
	d[@"partial"] = isPartial ? @YES : @NO;
	if (isPartial) d[@"partial_reason"] = @(w.partial_reason ?: (w.budget < 0 ? "budget" : "walk"));
	if (w.focus) d[@"focus"] = hex(w.focus);
	if (w.pixels.count) d[@"pixels"] = w.pixels;
	if (w.focus_item) {
		CGRect ff = w.focus_frame;
		NSMutableDictionary* fd = [NSMutableDictionary dictionaryWithDictionary:@{ @"oid": hex(w.focus_item), @"class": NSStringFromClass([w.focus_item class]) }];
		if (!CGRectIsNull(ff)) fd[@"frame"] = @[ @(round(ff.origin.x * 10) / 10), @(round(ff.origin.y * 10) / 10), @(round(ff.size.width * 10) / 10), @(round(ff.size.height * 10) / 10) ];
		NSString* fl = nil;
		@try { fl = str([w.focus_item accessibilityLabel]); } @catch (id ex) { fl = nil; }
		if (fl) fd[@"label"] = fl;
		d[@"focus_item"] = fd;
	}
	if (w.full) {
		NSMutableArray* hidden = [NSMutableArray array];
		hidden_scan(&w, wins, hidden);
		if (hidden.count) d[@"hidden"] = hidden;
	}
	int budget = 5000;
	for (UIWindow* win in wins)
		if (animating_layer(win.layer, &budget)) {
			d[@"animating"] = @YES;
			if (g_anim_what) d[@"animating_what"] = g_anim_what;
			break;
		}
	UIResponder* treeResponder = w.focus;
	BOOL needsEditor = [treeResponder conformsToProtocol:@protocol(UIKeyInput)];
	void (^finish_tree)(NSArray*) = ^(NSArray* elements) {
		BOOL sawEditor = NO;
		NSMutableArray* rows = [NSMutableArray arrayWithCapacity:elements.count];
		for (NSDictionary* element in elements) {
			NSMutableDictionary* row = [element mutableCopy];
			BOOL editor = [@[@"textfield", @"securefield", @"searchfield", @"textview", @"textbox", @"searchbox"] containsObject:row[@"role"]];
			if (treeResponder && editor && ![row[@"web"] boolValue] && ![row[@"engine"] length]) {
				@try {
					id boundTarget = input_target(treeResponder, row[@"oid"], NULL);
					if (boundTarget) {
						row[@"focused"] = @YES;
						UIResponder* writer = native_writer(treeResponder, boundTarget);
						if ([writer conformsToProtocol:@protocol(UIKeyInput)] &&
							[writer respondsToSelector:@selector(isSecureTextEntry)]) {
							BOOL secure = [(id<UITextInputTraits>)writer isSecureTextEntry];
							if (secure) {
								row[@"role"] = @"securefield";
								[row removeObjectForKey:@"value"];
							} else if (!row[@"value"] && obj_secure_signal(treeResponder) != 1 &&
								simax_input_privacy(boundTarget, [boundTarget accessibilityTraits]) == 2) {
								// Virtual proxy (e.g. Compose CMPAccessibilityElement) verified plain by its live bound UIKeyInput responder.
								NSString* v = str([boundTarget accessibilityValue]);
								if (v) row[@"value"] = trunc_str(v, 400);
							}
						}
					}
				} @catch (id ex) { d[@"partial"] = @YES; if (!d[@"partial_reason"]) d[@"partial_reason"] = @"editor_ex"; }
			}
			if (!row[@"focused"]) row[@"focused"] = @NO;
			if (editor && [row[@"focused"] boolValue]) sawEditor = YES;
			[rows addObject:row];
		}
		if (needsEditor && !sawEditor) { d[@"partial"] = @YES; if (!d[@"partial_reason"]) d[@"partial_reason"] = @"no_editor"; }
		d[@"elements"] = rows;
		reply(d);
	};
	if (!w.webviews.count) {
		finish_tree(w.out);
		return;
	}
#if SIMAX_WEB
	// the JS answers arrive on the main queue: wait for them there, not by blocking it. Web content gets most of the
	// request's time; what a busy WebContent process did not answer by then is left out and said (web_pending)
	NSMutableArray* out = w.out;
	__block int left = (int)w.webviews.count, pending = 0;
	id tv = req[@"timeout"];
	double t = [tv isKindOfClass:[NSNumber class]] ? [tv doubleValue] : 5.0;
	if (!isfinite(t)) t = 5.0;
	double deadline = MIN(3.0, MAX(0.3, t * 0.8 - 0.2));
	for (NSDictionary* wv in w.webviews)
		walk_web(wv, w.all, deadline, ^(NSArray* items, int pend) {
			[out addObjectsFromArray:items];
			pending += pend;
			if (--left) return;
			if (pending) d[@"web_pending"] = @(pending);
			finish_tree(out);
		});
#else
	finish_tree(w.out);
#endif
}

static id find_oid(NSString* oid) {
	if (![oid isKindOfClass:[NSString class]] || !oid.length) return nil;
	// an element the last tree reported: walk again to find it by address (never dereference a stale pointer)
	Walk w = { 0 };
	w.out = [NSMutableArray array];
	w.webviews = [NSMutableArray array];
	w.seen = [NSMutableSet set];
	w.keep = [NSMutableArray array];
	w.nth = [NSMutableDictionary dictionary];
	w.screen = screen_bounds();
	w.all = YES;
	w.budget = 20000;
	NSArray* wins = visible_windows();
	for (int i = 0; i < (int)wins.count; i++) {
		w.screen = window_screen(wins[i]);
		w.off = window_origin(wins[i]);
		w.rot = window_rot(wins[i], w.screen.size, &w.portrait);
		w.clip = w.screen;
		walk(&w, wins[i], 0, nil);
	}
	for (id obj in w.keep)
		if ([hex(obj) isEqualToString:oid]) return obj;
	return nil;
}

// for simax_actions.m
CGRect simax_view_screen_frame(UIView* v) {
	if (!v) return CGRectZero;
	CGRect r = to_screen(v, v.bounds);
	UIWindow* win = [v isKindOfClass:[UIWindow class]] ? (UIWindow*)v : v.window;
	if (!win) return r;
	Walk w = { 0 };
	w.screen = window_screen(win);
	w.off = window_origin(win);
	w.rot = window_rot(win, w.screen.size, &w.portrait);
	return place(&w, r);
}
id simax_find_oid(NSString* oid) { return find_oid(oid); }
UIResponder* simax_first_responder(void) { return first_responder(); }
NSString* simax_hex(id o) { return hex(o); }
BOOL simax_actions_handle(NSString* op, NSDictionary* req, void (^reply)(NSDictionary*));

// The focus reply names both the snapshot element and the live first responder.
static __weak UIResponder* bound_responder;
static __weak id bound_target;
static NSString *input_token, *bound_oid;

static BOOL ancestor(id parent, id child) {
	if (!parent || !child) return NO;
	NSMutableArray* pending = [NSMutableArray arrayWithObject:child];
	NSHashTable* seen = [NSHashTable hashTableWithOptions:NSPointerFunctionsObjectPointerPersonality];
	while (pending.count && seen.count < 128) {
		id node = pending.lastObject;
		[pending removeLastObject];
		if (node == parent) return YES;
		if ([seen containsObject:node]) continue;
		[seen addObject:node];
		UIView* up = [node isKindOfClass:UIView.class] ? [(UIView*)node superview] : nil;
		if (up) [pending addObject:up];
		id container = [node respondsToSelector:@selector(accessibilityContainer)] ? [node accessibilityContainer] : nil;
		if (container && container != up) [pending addObject:container];
	}
	return NO;
}

static BOOL unique_editor(UIView* root, UIResponder* responder, NSString* ident, id coordinator) {
	NSMutableArray<UIView*>* pending = [NSMutableArray arrayWithObject:root];
	BOOL found = NO;
	NSUInteger visits = 0;
	BOOL customResponder = ![responder isKindOfClass:UITextField.class] && ![responder isKindOfClass:UITextView.class];
	while (pending.count) {
		if (++visits > 2048) return NO;
		UIView* v = pending.lastObject;
		[pending removeLastObject];
		BOOL matches = coordinator ? ([v isKindOfClass:UITextField.class] && [(UITextField*)v delegate] == coordinator)
			: ([v conformsToProtocol:@protocol(UIKeyInput)] && (!ident || [ident isEqual:v.accessibilityIdentifier]));
		if (matches) {
			if (v != responder) {
				// Ignore unfocused non-UIKit auxiliary UIKeyInput views (e.g. Compose keyboard event views)
				// when binding a custom UIKeyInput first responder such as CMPTextInputView.
				if (customResponder && ![v isKindOfClass:UITextField.class] && ![v isKindOfClass:UITextView.class] && !v.isFirstResponder) {
					[pending addObjectsFromArray:v.subviews];
					continue;
				}
				return NO;
			}
			found = YES;
		}
		[pending addObjectsFromArray:v.subviews];
	}
	return found;
}

static id input_target(UIResponder* r, NSString* oid, const char** missOut) {
#define BIND_MISS(reason) do { if (missOut) *missOut = (reason); return nil; } while (0)
	if (![oid isKindOfClass:NSString.class] || !oid.length) BIND_MISS("no_oid");
#if SIMAX_WEB
	if ([NSStringFromClass(r.class) containsString:@"WKContentView"] && [r isKindOfClass:UIView.class]) {
		for (UIView* v = (UIView*)r; v; v = v.superview) {
			if (![v isKindOfClass:WKWebView.class]) continue;
			NSDictionary* frames = objc_getAssociatedObject(v, &web_frame_map_key);
			if (frames[oid] && [oid hasPrefix:[hex(v) stringByAppendingString:@"#dom:"]]) return v;
			BIND_MISS("web_no_frame");
		}
		BIND_MISS("web_no_view");
	}
#endif
	id target = [snapshot_objects objectForKey:oid];
	if (!target) BIND_MISS("no_target");
	if ([target isKindOfClass:UIView.class] && !((UIView*)target).window) BIND_MISS("target_no_window");
	uint64_t traits = [target accessibilityTraits];
	if (!(traits & (kTraitTextEntry | UIAccessibilityTraitSearchField)) &&
		![target isKindOfClass:UITextField.class] && ![target isKindOfClass:UITextView.class]) BIND_MISS("no_traits");
	if (target == r) return target;
	// A shared text-field delegate cannot identify one SwiftUI editor.
	UITextField* field = nil;
	id coordinator = nil;
	if ([r isKindOfClass:UITextField.class] && [(UITextField*)r delegate] == target) {
		field = (UITextField*)r;
		coordinator = target;
	} else if ([target isKindOfClass:UITextField.class] && [(UITextField*)target delegate] == (id)r) {
		field = target;
		coordinator = r;
	}
	if (field) {
		if (field.window && unique_editor(field.window, field, nil, coordinator)) return target;
		BIND_MISS("delegate_not_unique");
	}
	// A non-UIKeyInput container (e.g. Compose OverlayInputView / UIWindow) that holds
	// first-responder status after blur must never match descendant or sibling text fields.
	if (![r conformsToProtocol:@protocol(UIKeyInput)]) BIND_MISS("r_not_keyinput");
	if (ancestor(r, target)) return target;
	if (![r isKindOfClass:UIView.class]) BIND_MISS("r_not_view");
	UIView* rv = (UIView*)r;
	if (!rv.window) BIND_MISS("r_no_window");
	UIView* scope = nil;
	if ([target isKindOfClass:UIView.class]) scope = target;
	else if ([target respondsToSelector:@selector(accessibilityContainer)]) {
		id node = target;
		for (NSUInteger i = 0; i < 32 && [node respondsToSelector:@selector(accessibilityContainer)]; i++) {
			id parent = [node accessibilityContainer];
			if ([parent isKindOfClass:UIView.class]) { scope = parent; break; }
			if (!parent || parent == node) break;
			node = parent;
		}
	}
	if (!scope || scope.window != rv.window) BIND_MISS("no_scope");
	if (![rv isDescendantOfView:scope]) {
		// Compose Multiplatform hosts CMPTextInputView as a sibling of SkikoUIView under
		// the same hosting controller view; walk up to the lowest common ancestor only when
		// r has no conflicting identifier and remains the sole active UIKeyInput view there.
		UIView* common = scope.superview;
		while (common && ![rv isDescendantOfView:common]) common = common.superview;
		if (!common) BIND_MISS("no_common");
		if (rv.accessibilityIdentifier.length) BIND_MISS("r_has_id");
		if (!unique_editor(common, r, nil, nil)) BIND_MISS("not_unique_common");
		scope = common;
	}
	NSString* ident = nil;
	if (scope != target && scope != r) {
		// Sibling proxies sharing a hosting view need either matching field identifiers,
		// or a unique unnamed UIKeyInput responder (e.g. Compose CMPTextInputView) bound
		// to an actively editing (kTraitIsEditing) or frame-matched proxy.
		NSString* rIdent = rv.accessibilityIdentifier;
		ident = [target respondsToSelector:@selector(accessibilityIdentifier)] ? [target accessibilityIdentifier] : nil;
		if (rIdent.length) {
			if (!ident.length || ![ident isEqual:rIdent]) BIND_MISS("id_mismatch");
		} else {
			ident = nil;
			if (!unique_editor(scope, r, nil, nil)) BIND_MISS("not_unique_scope");
			BOOL editing = (traits & kTraitIsEditing) != 0;
			BOOL frameMatch = NO;
			if (!editing && [target respondsToSelector:@selector(accessibilityFrame)]) {
				CGRect tf = [target accessibilityFrame];
				CGRect rf = to_screen(rv, rv.bounds);
				CGRect inter = CGRectIntersection(tf, rf);
				double ai = CGRectIsNull(inter) ? 0.0 : (double)inter.size.width * (double)inter.size.height;
				double au = (double)tf.size.width * (double)tf.size.height + (double)rf.size.width * (double)rf.size.height - ai;
				BOOL iouMatch = au > 0.0 && ai / au > 0.6;
				BOOL centerInside = rf.size.width > 0.0 && rf.size.height > 0.0 &&
					rf.size.width <= tf.size.width + 8.0 && rf.size.height <= tf.size.height + 8.0 &&
					CGRectContainsPoint(CGRectInset(tf, -2.0, -2.0), CGPointMake(CGRectGetMidX(rf), CGRectGetMidY(rf)));
				frameMatch = iouMatch || centerInside;
			}
			if (!editing && !frameMatch) BIND_MISS("not_editing_or_frame");
		}
	}
	if (!unique_editor(scope, r, ident, nil)) BIND_MISS("not_unique_final");
	return target;
#undef BIND_MISS
}

// A SwiftUI coordinator can own first-responder status while its associated
// UITextField implements the traits and text-storage operations.
static UIResponder* native_writer(UIResponder* responder, id target) {
	if ([target isKindOfClass:UITextField.class] && [(UITextField*)target delegate] == (id)responder)
		return target;
	return responder;
}

static BOOL active_input(UIResponder* r) {
	return UIApplication.sharedApplication.applicationState == UIApplicationStateActive &&
		r && r == first_responder() && r.isFirstResponder;
}

NSString* simax_input_binding(UIResponder* r, NSString* oid, int* verifiedPrivacy, const char** missOut) {
	input_token = nil;
	if (!active_input(r)) { if (missOut) *missOut = "no_active"; return nil; }
	id target = input_target(r, oid, missOut);
	if (!target) return nil;
#if SIMAX_WEB
	if ([target isKindOfClass:WKWebView.class]) {
		if (![r conformsToProtocol:@protocol(UIKeyInput)] || obj_secure_signal(r) == 1) {
			if (missOut) *missOut = "web_secure_or_non_input";
			return nil;
		}
	} else
#endif
	{
		UIResponder* writer = native_writer(r, target);
		if (![writer conformsToProtocol:@protocol(UIKeyInput)] || ![writer respondsToSelector:@selector(isSecureTextEntry)]) {
			if (missOut) *missOut = "no_writer_sel";
			return nil;
		}
		BOOL secure = [(id<UITextInputTraits>)writer isSecureTextEntry];
		// Reject plain binding on any positive secure signal; a virtual proxy (e.g. Compose CMPAccessibilityElement)
		// without its own isSecureTextEntry selector returns unknownInput (2) and relies on the live bound writer.
		if (!secure && (obj_secure_signal(r) == 1 || simax_input_privacy(target, [target accessibilityTraits]) == 1)) {
			if (missOut) *missOut = "secure_mismatch";
			return nil;
		}
		*verifiedPrivacy = secure ? 1 : 0;
	}
	bound_responder = r;
	bound_target = target;
	bound_oid = [oid copy];
	input_token = NSUUID.UUID.UUIDString;
	return input_token;
}

static NSDictionary* rejected(void) {
	return @{ @"inserted": @NO };
}

static void insert_bound(NSDictionary* req, void (^reply)(NSDictionary*)) {
	NSString* oid = req[@"expected_oid"];
	if ([req[@"mode"] isEqual:@"unity"]) {
		if (![oid isKindOfClass:NSString.class] || ![req[@"pid"] isEqual:@(getpid())] ||
			UIApplication.sharedApplication.applicationState != UIApplicationStateActive ||
			[first_responder() conformsToProtocol:@protocol(UIKeyInput)]) { reply(rejected()); return; }
		reply(simax_unity_type(req) ?: rejected());
		return;
	}
	UIResponder* r = bound_responder;
	id target = bound_target;
	if (!input_token || ![input_token isEqual:req[@"binding"]] || ![bound_oid isEqual:oid] ||
		![req[@"pid"] isEqual:@(getpid())]) { reply(rejected()); return; }
	input_token = nil;
	NSString* text = req[@"text"];
	if (![text isKindOfClass:NSString.class] || !active_input(r) || ![req[@"oid"] isEqual:hex(r)] ||
		!target || target != input_target(r, oid, NULL)) { reply(rejected()); return; }
	NSDictionary* ack = @{ @"inserted": @YES, @"pid": @(getpid()), @"oid": hex(r), @"expected_oid": oid };
#if SIMAX_WEB
	if ([target isKindOfClass:WKWebView.class]) {
		if (![req[@"mode"] isEqual:@"web"] || [req[@"submit"] boolValue] || obj_secure_signal(r) == 1) { reply(rejected()); return; }
		if (@available(iOS 14.0, *)) {
			NSDictionary* frames = objc_getAssociatedObject(target, &web_frame_map_key);
			id frame = frames[oid];
			NSString* key = [oid substringFromIndex:([hex(target) length] + 1)];
			NSString* js = @"const e=document.activeElement, s=window.__simax; const plain=()=>{"
				"if (!document.hasFocus() || document.activeElement!==e || !e || !s || !s.ids.has(e) || key!=='dom:'+s.tag+'.'+s.ids.get(e)) return false;"
				"if (e.closest('[aria-readonly=true],[aria-disabled=true],[role=securefield]') || "
				"['new-password','current-password'].some(t=>(e.autocomplete||'').toLowerCase().split(/\\s+/).includes(t)) || "
				"e.disabled || e.readOnly || e.matches(':disabled') || "
				"getComputedStyle(e).webkitTextSecurity!=='none') return false;"
				"const input=e instanceof HTMLInputElement, area=e instanceof HTMLTextAreaElement;"
				"if (!area && !(input && ['text','search','tel','url','email'].includes(e.type)) && !(!input && e.isContentEditable)) return false;"
				"return true; }; if (!plain()) return false; if (check) return 'plain';"
				"const input=e instanceof HTMLInputElement, area=e instanceof HTMLTextAreaElement;"
				"if (!area && !input && e.isContentEditable) {"
				" const sel=getSelection(); if (!sel || !sel.rangeCount) return false;"
				" const range=sel.getRangeAt(0); if (!e.contains(range.commonAncestorContainer)) return false;"
				" if (clear) range.selectNodeContents(e); range.deleteContents(); const node=document.createTextNode(text);"
				" range.insertNode(node); range.setStartAfter(node); range.collapse(true); sel.removeAllRanges(); sel.addRange(range);"
				"} else { if (!area && !(input && ['text','search','tel','url','email'].includes(e.type))) return false;"
				"const start=clear?0:(e.selectionStart??e.value.length), end=clear?e.value.length:(e.selectionEnd??start);"
				"if (e.selectionStart!==null) e.setRangeText(text,start,end,'end');"
				"else e.value=e.value.slice(0,start)+text+e.value.slice(end); }"
				"e.dispatchEvent(new InputEvent('input',{bubbles:true,composed:true,inputType:'insertText',data:text}));"
				"return plain()?'plain':'protected';";
			[(WKWebView*)target callAsyncJavaScript:js arguments:@{ @"key":key, @"text":text,
				@"clear":@([req[@"clear"] boolValue]), @"check":@([req[@"check"] boolValue]) } inFrame:frame == NSNull.null ? nil : frame
				inContentWorld:WKContentWorld.defaultClientWorld completionHandler:^(id result, NSError* err) {
					if (err || !([result isEqual:@"plain"] || [result isEqual:@"protected"])) { reply(rejected()); return; }
					NSMutableDictionary* response = [ack mutableCopy];
					response[@"protected"] = (![result isEqual:@"plain"] || !active_input(r) || obj_secure_signal(r) == 1) ? @YES : @NO;
					reply(response);
				}];
			return;
		}
		reply(rejected()); return;
	}
#endif
	BOOL secure = [req[@"mode"] isEqual:@"secure"];
	if ([req[@"submit"] boolValue] || (!secure && ![req[@"mode"] isEqual:@"plain"])) { reply(rejected()); return; }
	UIResponder* writer = native_writer(r, target);
	BOOL (^valid)(void) = ^BOOL{
		if (!active_input(r) || target != input_target(r, oid, NULL) ||
			native_writer(r, target) != writer || ![writer conformsToProtocol:@protocol(UIKeyInput)] ||
			![writer respondsToSelector:@selector(isSecureTextEntry)] || [(id<UITextInputTraits>)writer isSecureTextEntry] != secure) return NO;
		return secure || (obj_secure_signal(r) != 1 && simax_input_privacy(target, [target accessibilityTraits]) != 1);
	};
	if (!valid() || (secure && [text rangeOfCharacterFromSet:NSCharacterSet.newlineCharacterSet].location != NSNotFound)) {
		reply(rejected()); return;
	}
	if ([req[@"check"] boolValue]) {
		NSMutableDictionary* check = [ack mutableCopy];
		check[@"protected"] = @(secure);
		reply(check);
		return;
	}
	if ([req[@"clear"] boolValue]) {
		if (!valid()) { reply(rejected()); return; }
		UITextRange* all = nil;
		if ([writer conformsToProtocol:@protocol(UITextInput)]) {
			id<UITextInput> input = (id<UITextInput>)writer;
			UITextPosition* start = input.beginningOfDocument;
			UITextPosition* end = input.endOfDocument;
			if (start && end) all = [input textRangeFromPosition:start toPosition:end];
		}
		if (all) {
			[(id<UITextInput>)writer replaceRange:all withText:text];
		} else {
			if ([writer respondsToSelector:@selector(selectAll:)]) [writer selectAll:nil];
			[(id<UIKeyInput>)writer deleteBackward];
			if (text.length) [(id<UIKeyInput>)writer insertText:text];
		}
	} else {
		[(id<UIKeyInput>)writer insertText:text];
	}
	NSMutableDictionary* response = [ack mutableCopy];
	response[@"protected"] = (secure || !valid()) ? @YES : @NO;
	reply(response);
}

static NSDictionary* type_text(NSDictionary* req) {
	// a Unity input field with the focus: through the component (insertText: does not reach it)
	NSDictionary* u = simax_unity_type(req);
	if (u) return u;
	UIResponder* r = first_responder();
	if (!r || ![r conformsToProtocol:@protocol(UIKeyInput)]) return @{ @"error": @"no focused text field (tap one first)" };
	int pre_priv = simax_input_privacy(r, 0);
	id<UIKeyInput> k = (id<UIKeyInput>)r;
	if ([req[@"clear"] boolValue]) {
		if (is(r, @"UITextField")) {
			[r setValue:@"" forKey:@"text"];
			((void (*)(id, SEL, NSUInteger))objc_msgSend)(r, NSSelectorFromString(@"sendActionsForControlEvents:"), 1 << 17);  // EditingChanged
		} else if (is(r, @"UITextView")) {
			[r setValue:@"" forKey:@"text"];
		} else {
			if ([r respondsToSelector:@selector(selectAll:)]) [r selectAll:nil];
			[k deleteBackward];
		}
	}
	NSString* t = req[@"text"] ?: @"";
	if (t.length) [k insertText:t];
	if ([req[@"submit"] boolValue]) [k insertText:@"\n"];
	NSMutableDictionary* d = [NSMutableDictionary dictionaryWithDictionary:@{ @"typed": @(t.length), @"field": NSStringFromClass([r class]), @"oid": hex(r) }];
	if (pre_priv == 0 && simax_input_privacy(r, 0) == 0 && is(r, @"UITextField") && [r valueForKey:@"text"]) d[@"value"] = [r valueForKey:@"text"];
	return d;
}

// ---------------------------------------------------------------------------------------------------------------------
// A tap made inside the process (visionOS: the host cannot place a touch on a window floating in the room). The way
// in-process UI test tools (KIF) do it: a UITouch at a point of the window, with an IOHIDEvent digitizer event behind
// it, through UIApplication sendEvent: (gesture recognizers, SwiftUI buttons and links see an ordinary tap).
typedef struct __IOHIDEvent* SimaxHIDEventRef;

static SimaxHIDEventRef hid_touch_event(CGPoint p, BOOL down) {
	static SimaxHIDEventRef (*hand)(CFAllocatorRef, uint64_t, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t, double, double, double,
		double, double, Boolean, Boolean, uint32_t);
	static SimaxHIDEventRef (*finger)(CFAllocatorRef, uint64_t, uint32_t, uint32_t, uint32_t, double, double, double, double, double, double,
		double, double, double, double, Boolean, Boolean, uint32_t);
	static void (*append)(SimaxHIDEventRef, SimaxHIDEventRef, uint32_t);
	static void (*setint)(SimaxHIDEventRef, uint32_t, long);
	if (!hand) {
		hand = dlsym(RTLD_DEFAULT, "IOHIDEventCreateDigitizerEvent");
		finger = dlsym(RTLD_DEFAULT, "IOHIDEventCreateDigitizerFingerEventWithQuality");
		append = dlsym(RTLD_DEFAULT, "IOHIDEventAppendEvent");
		setint = dlsym(RTLD_DEFAULT, "IOHIDEventSetIntegerValue");
	}
	if (!hand || !finger || !append || !setint) return NULL;
	uint64_t t = mach_absolute_time();
	// a hand (transducer 3) with one finger: range + touch while down, then lifted
	SimaxHIDEventRef h = hand(kCFAllocatorDefault, t, 3, 0, 0, 2 /* touch */, 0, 0, 0, 0, 0, 0, false, down, 0);
	if (!h) return NULL;
	setint(h, 0xB0019 /* DigitizerIsDisplayIntegrated */, 1);
	SimaxHIDEventRef f = finger(kCFAllocatorDefault, t, 1, 2, 3 /* range | touch */, p.x, p.y, 0, 0, 0, 5, 5, 1, 1, 1, down, down, 0);
	if (!f) {
		CFRelease(h);
		return NULL;
	}
	append(h, f, 0);
	CFRelease(f);
	return h;
}

static BOOL send_touch(UITouch* touch, UITouchPhase phase, CGPoint p) {
	UIApplication* app = UIApplication.sharedApplication;
	SEL te = NSSelectorFromString(@"_touchesEvent");
	if (![app respondsToSelector:te]) return NO;
	UIEvent* ev = ((id(*)(id, SEL))objc_msgSend)(app, te);
	SEL clearSel = NSSelectorFromString(@"_clearTouches");
	SEL setHidSel = NSSelectorFromString(@"_setHIDEvent:");
	SEL addTouchSel = NSSelectorFromString(@"_addTouch:forDelayedDelivery:");
	if (!ev || ![ev respondsToSelector:clearSel] || ![ev respondsToSelector:setHidSel] || ![ev respondsToSelector:addTouchSel]) return NO;
	SimaxHIDEventRef hid = hid_touch_event(p, phase != UITouchPhaseEnded);
	if (!hid) return NO;
	((void (*)(id, SEL, NSInteger))objc_msgSend)(touch, NSSelectorFromString(@"setPhase:"), phase);
	((void (*)(id, SEL, NSTimeInterval))objc_msgSend)(touch, NSSelectorFromString(@"setTimestamp:"), NSProcessInfo.processInfo.systemUptime);
	if ([touch respondsToSelector:NSSelectorFromString(@"_setHidEvent:")])
		((void (*)(id, SEL, void*))objc_msgSend)(touch, NSSelectorFromString(@"_setHidEvent:"), hid);
	((void (*)(id, SEL))objc_msgSend)(ev, clearSel);
	((void (*)(id, SEL, void*))objc_msgSend)(ev, setHidSel, hid);
	((void (*)(id, SEL, id, BOOL))objc_msgSend)(ev, addTouchSel, touch, NO);
	[app sendEvent:ev];
	CFRelease(hid);
	return YES;
}

// a tap at a point of a window (its own points)
static BOOL synth_tap(UIWindow* win, CGPoint p) {
	for (NSString* sel in @[ @"_touchesEvent" ])
		if (![UIApplication.sharedApplication respondsToSelector:NSSelectorFromString(sel)]) return NO;
	UIView* hit = [win hitTest:p withEvent:nil];
	if (!hit) return NO;
	UITouch* t = [[UITouch alloc] init];
	@try {
		((void (*)(id, SEL, id))objc_msgSend)(t, NSSelectorFromString(@"setWindow:"), win);
		((void (*)(id, SEL, id))objc_msgSend)(t, NSSelectorFromString(@"setView:"), hit);
		((void (*)(id, SEL, CGPoint, BOOL))objc_msgSend)(t, NSSelectorFromString(@"_setLocationInWindow:resetPrevious:"), p, YES);
		if ([t respondsToSelector:NSSelectorFromString(@"_setIsFirstTouchForView:")])
			((void (*)(id, SEL, BOOL))objc_msgSend)(t, NSSelectorFromString(@"_setIsFirstTouchForView:"), YES);
		if ([t respondsToSelector:NSSelectorFromString(@"setIsTap:")]) ((void (*)(id, SEL, BOOL))objc_msgSend)(t, NSSelectorFromString(@"setIsTap:"), YES);
		if ([t respondsToSelector:NSSelectorFromString(@"setTapCount:")]) ((void (*)(id, SEL, NSUInteger))objc_msgSend)(t, NSSelectorFromString(@"setTapCount:"), 1);
		if ([t respondsToSelector:NSSelectorFromString(@"setGestureView:")]) ((void (*)(id, SEL, id))objc_msgSend)(t, NSSelectorFromString(@"setGestureView:"), hit);
		if (!send_touch(t, UITouchPhaseBegan, p)) return NO;
		// the lift comes a moment later on the main queue, as a finger's would (recognizers see a press, then an end)
		dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 80 * NSEC_PER_MSEC), dispatch_get_main_queue(), ^{
			@try { send_touch(t, UITouchPhaseEnded, p); } @catch (id ex) { alog("touch end: %s", [[ex description] UTF8String]); }
		});
	} @catch (id ex) {
		alog("synth tap: %s", [[ex description] UTF8String]);
		return NO;
	}
	return YES;
}

// the window an accessibility element is in (its view's, or its containers' up to a view)
static UIWindow* window_of(id e) {
	for (id o = e; o; ) {
		if ([o isKindOfClass:[UIView class]]) return ((UIView*)o).window;
		id c = nil;
		@try { c = [o respondsToSelector:@selector(accessibilityContainer)] ? [o accessibilityContainer] : nil; } @catch (id ex) { c = nil; }
		o = c;
	}
	return nil;
}


// ---------------------------------------------------------------------------------------------------------------------
// action: what VoiceOver does to an element (Accessibility Inspector's actions): activate, increment / decrement (an
// adjustable), scroll (accessibilityScroll: up its containers, as a three-finger swipe), escape (accessibilityPerformEscape
// up the responder chain, as the two-finger Z), magic_tap (the two-finger double tap, up to the app delegate), custom
// (one of accessibilityCustomActions by name).

// the next object up: an element's container, a view's next responder (its controller, superview, the window, the
// application, its delegate)
static id up_of(id o) {
	id c = nil;
	if (![o isKindOfClass:[UIResponder class]]) {
		@try { c = [o respondsToSelector:@selector(accessibilityContainer)] ? [o accessibilityContainer] : nil; } @catch (id ex) { c = nil; }
		return c;
	}
	c = [(UIResponder*)o nextResponder];
	if (!c && o == UIApplication.sharedApplication) c = UIApplication.sharedApplication.delegate;
	return c;
}

// The app's own front window for an action without an element: the key window, else the front one with a view
// controller that is not UIKit's keyboard (on iPad the keyboard's / input assistant's windows stay above the app's even
// with a hardware keyboard, and escape / magic tap went to them: "nothing took it")
static UIWindow* app_window(void) {
	NSArray<UIWindow*>* wins = visible_windows();
	for (UIWindow* w in [wins reverseObjectEnumerator])
		if (w.isKeyWindow && w.rootViewController) return w;
	for (UIWindow* w in [wins reverseObjectEnumerator])
		if (w.rootViewController && ![NSStringFromClass([w class]) containsString:@"Keyboard"]) return w;
	return wins.lastObject;
}

static NSDictionary* perform_action(NSDictionary* req) {
	NSString* name = [req[@"name"] isKindOfClass:[NSString class]] ? req[@"name"] : @"activate";
	id rawOid = req[@"oid"];
	NSString* oid = [rawOid isKindOfClass:[NSString class]] ? rawOid : nil;
	id e = nil;
	if (oid.length) {
		NSRange hash = [oid rangeOfString:@"#"];
		if (hash.location != NSNotFound) return @{ @"error": @"web content: no accessibility actions through the DOM (tap it)" };
		e = find_oid(oid);
		if (!e) return @{ @"error": @"element gone" };
	}
	BOOL chain = [name isEqualToString:@"escape"] || [name isEqualToString:@"magic_tap"];
	if (!e && chain) {
		e = first_responder();
		if (!e) e = app_window().rootViewController.view ?: app_window();
	}
	if (!e) return @{ @"error": @"no element (oid)" };
	NSMutableDictionary* r = [NSMutableDictionary dictionaryWithDictionary:@{ @"name": name }];
	BOOL ok = NO;
	NSString* by = nil;
	uint64_t et = 0;
	@try { et = [e accessibilityTraits]; } @catch (id ex) { et = 0; }
	int epriv = simax_input_privacy(e, et);
	if ([name isEqualToString:@"activate"]) {
		ok = [e accessibilityActivate];
		by = NSStringFromClass([e class]);
	} else if ([name isEqualToString:@"increment"] || [name isEqualToString:@"decrement"]) {
		if (!(et & UIAccessibilityTraitAdjustable)) r[@"note"] = @"not adjustable (no adjustable trait): VoiceOver would not offer it";
		NSString* before = epriv == 0 ? str([e accessibilityValue]) : nil;
		if ([name isEqualToString:@"increment"]) [e accessibilityIncrement];
		else [e accessibilityDecrement];
		if (epriv == 0) {
			NSString* after = str([e accessibilityValue]);
			ok = !(before == after || [before isEqualToString:after]);
		} else {
			ok = YES;
		}
		by = NSStringFromClass([e class]);
	} else if ([name isEqualToString:@"scroll"]) {
		NSDictionary* dirs = @{ @"up": @(UIAccessibilityScrollDirectionUp), @"down": @(UIAccessibilityScrollDirectionDown),
			@"left": @(UIAccessibilityScrollDirectionLeft), @"right": @(UIAccessibilityScrollDirectionRight),
			@"next": @(UIAccessibilityScrollDirectionNext), @"previous": @(UIAccessibilityScrollDirectionPrevious) };
		NSNumber* dn = dirs[req[@"dir"] ?: @"down"];
		if (!dn) return @{ @"error": @"dir: up, down, left, right, next or previous" };
		int n = 0;
		for (id o = e; o && n < 60 && !ok; o = up_of(o), n++) {
			if (![o respondsToSelector:@selector(accessibilityScroll:)]) continue;
			@try { ok = [o accessibilityScroll:(UIAccessibilityScrollDirection)dn.integerValue]; } @catch (id ex) { ok = NO; }
			if (ok) by = NSStringFromClass([o class]);
		}
		// no container takes it (UIKit's scroll views do once the accessibility bundles are in): the nearest scroll view
		// moves a page, as VoiceOver's fallback
		if (!ok) {
			for (UIView* p = view_of(e); p; p = p.superview) {
				if (![p isKindOfClass:[UIScrollView class]]) continue;
				UIScrollView* sv = (UIScrollView*)p;
				CGPoint o = sv.contentOffset;
				CGSize b = sv.bounds.size, c = sv.contentSize;
				UIEdgeInsets in = sv.adjustedContentInset;
				switch (dn.integerValue) {
				// VoiceOver's directions are the swipe's: up shows what is below
				case UIAccessibilityScrollDirectionUp: case UIAccessibilityScrollDirectionNext: o.y = MIN(o.y + b.height * 0.8, c.height - b.height + in.bottom); break;
				case UIAccessibilityScrollDirectionDown: case UIAccessibilityScrollDirectionPrevious: o.y = MAX(o.y - b.height * 0.8, -in.top); break;
				case UIAccessibilityScrollDirectionLeft: o.x = MIN(o.x + b.width * 0.8, c.width - b.width + in.right); break;
				default: o.x = MAX(o.x - b.width * 0.8, -in.left); break;
				}
				if (CGPointEqualToPoint(o, sv.contentOffset)) continue;
				[sv setContentOffset:o animated:YES];
				ok = YES;
				by = [NSStringFromClass([sv class]) stringByAppendingString:@" (content offset)"];
				break;
			}
		}
	} else if (chain) {
		BOOL esc = [name isEqualToString:@"escape"];
		SEL s = esc ? @selector(accessibilityPerformEscape) : @selector(accessibilityPerformMagicTap);
		int n = 0;
		for (id o = e; o && n < 80 && !ok; o = up_of(o), n++) {
			if (![o respondsToSelector:s]) continue;
			@try { ok = ((BOOL(*)(id, SEL))objc_msgSend)(o, s); } @catch (id ex) { ok = NO; }
			if (ok) by = NSStringFromClass([o class]);
		}
		// escape on a navigation stack nobody answered for: what UIKit's own handler does (pop, else dismiss). Without a
		// focused element (SwiftUI's NavigationStack): the front window's deepest navigation controller that can go back
		if (!ok && esc && !oid.length) {
			UIViewController* best = nil;
			NSMutableArray* q = [NSMutableArray array];
			UIViewController* root = app_window().rootViewController;
			if (root) [q addObject:root];
			for (int n = 0; q.count && n < 400; n++) {
				UIViewController* c = q[0];
				[q removeObjectAtIndex:0];
				if (c.presentedViewController) [q addObject:c.presentedViewController];
				[q addObjectsFromArray:c.childViewControllers];
				if ([c isKindOfClass:[UINavigationController class]] && ((UINavigationController*)c).viewControllers.count > 1 && c.viewIfLoaded.window)
					best = c;
			}
			if (best) {
				[(UINavigationController*)best popViewControllerAnimated:YES];
				ok = YES;
				by = [NSStringFromClass([best class]) stringByAppendingString:@" (pop)"];
			}
		}
		if (!ok && esc) {
			UIViewController* vc = controller_of(view_of(e));
			UINavigationController* nav = vc.navigationController ?: ([vc isKindOfClass:[UINavigationController class]] ? (UINavigationController*)vc : nil);
			if (vc.presentedViewController == nil && nav && nav.viewControllers.count > 1) {
				[nav popViewControllerAnimated:YES];
				ok = YES;
				by = @"UINavigationController (pop)";
			} else if (vc.presentingViewController) {
				[vc dismissViewControllerAnimated:YES completion:nil];
				ok = YES;
				by = @"UIViewController (dismiss)";
			}
		}
	} else if ([name isEqualToString:@"custom"]) {
		NSString* want = req[@"custom"] ?: @"";
		NSArray* ca = [e respondsToSelector:@selector(accessibilityCustomActions)] ? [e accessibilityCustomActions] : nil;
		UIAccessibilityCustomAction* hit = nil;
		for (int pass = 0; pass < 2 && !hit; pass++)
			for (UIAccessibilityCustomAction* a in ca) {
				NSString* n = names_of(a) ?: @"";
				if (pass == 0 ? [n caseInsensitiveCompare:want] == NSOrderedSame : [n.lowercaseString containsString:want.lowercaseString]) { hit = a; break; }
			}
		NSMutableArray* names = [NSMutableArray array];
		for (id a in ca) { NSString* n = names_of(a); if (n) [names addObject:n]; }
		if (!hit) return @{ @"error": [NSString stringWithFormat:@"no custom action \"%@\" (it has: %@)", want, names.count ? [names componentsJoinedByString:@", "] : @"none"] };
		@try {
			if ([hit respondsToSelector:@selector(actionHandler)] && hit.actionHandler) ok = hit.actionHandler(hit);
			else if (hit.target && hit.selector) {
				NSMethodSignature* sig = [hit.target methodSignatureForSelector:hit.selector];
				if (sig.numberOfArguments > 2) ok = ((BOOL(*)(id, SEL, id))objc_msgSend)(hit.target, hit.selector, hit);
				else ok = ((BOOL(*)(id, SEL))objc_msgSend)(hit.target, hit.selector);
			}
		} @catch (id ex) {
			return @{ @"error": [NSString stringWithFormat:@"the custom action threw: %@", ex] };
		}
		by = names_of(hit);
	} else {
		return @{ @"error": @"name: activate, increment, decrement, scroll, escape, magic_tap or custom" };
	}
	r[@"ok"] = @(ok);
	if (by) r[@"by"] = by;
	if (epriv == 0) {
		@try {
			NSString* v = str([e accessibilityValue]);
			if (v) r[@"value"] = v;
		} @catch (id ex) {
		}
	}
	return r;
}

static void handle(NSDictionary* req, void (^reply)(NSDictionary*)) {
	NSString* op = req[@"op"];
	if ([op isEqualToString:@"tree"]) { tree(req, reply); return; }
	if ([op isEqualToString:@"info"]) { reply(info()); return; }
	if ([op isEqualToString:@"probe"]) {
		// debugging: every scene and window of the process, visible or not
		NSMutableArray* scs = [NSMutableArray array];
		for (UIScene* sc in UIApplication.sharedApplication.connectedScenes)
			[scs addObject:@{ @"class": NSStringFromClass([sc class]), @"state": @(sc.activationState), @"id": sc.session.persistentIdentifier ?: @"" }];
		NSMutableArray* ws = [NSMutableArray array];
		SEL all = NSSelectorFromString(@"allWindowsIncludingInternalWindows:onlyVisibleWindows:");
		NSArray* every = [UIWindow respondsToSelector:all] ? ((NSArray * (*)(id, SEL, BOOL, BOOL)) objc_msgSend)([UIWindow class], all, YES, NO) : @[];
		for (UIWindow* w in every)
			[ws addObject:@{ @"class": NSStringFromClass([w class]), @"hidden": @(w.hidden), @"alpha": @(w.alpha), @"level": @(w.windowLevel),
				@"scene": w.windowScene ? NSStringFromClass([w.windowScene class]) : @"", @"frame": NSStringFromCGRect(w.frame) }];
		reply(@{ @"scenes": scs, @"windows": ws, @"state": app_state() });
		return;
	}
	if ([op isEqualToString:@"ax"]) { load_ax(); reply(@{ @"ax": @YES }); return; }
	if ([op isEqualToString:@"insert_bound"]) {
		@try { insert_bound(req, reply); }
		@catch (id ex) { reply(@{ @"error": @"secure insertion outcome unknown" }); }
		return;
	}
	if ([op isEqualToString:@"type"]) { reply(type_text(req)); return; }
	if ([op isEqualToString:@"action"]) { reply(perform_action(req)); return; }
	if (simax_actions_handle(op, req, reply)) return;   // focus, control, setvalue (simax_actions.m)
	if ([op isEqualToString:@"scrollby"]) {
		// scroll the largest visible scroll view by a part of its height / width (visionOS: no touches reach a window
		// from the host; the content moves as a scroll gesture would move it, without momentum)
		NSString* dir = [req[@"dir"] isKindOfClass:[NSString class]] ? req[@"dir"] : @"down";
		id av = req[@"amount"];
		double amount = [av isKindOfClass:[NSNumber class]] ? [av doubleValue] : 0.5;
		if (!isfinite(amount)) { reply(@{ @"error": @"invalid amount" }); return; }
		UIScrollView* best = nil;
		double area = 0;
		NSMutableArray* stack = [NSMutableArray arrayWithArray:visible_windows()];
		while (stack.count) {
			UIView* v = stack.lastObject;
			[stack removeLastObject];
			if (view_hidden(v)) continue;
			if ([v isKindOfClass:[UIScrollView class]] && v.window) {
				UIScrollView* sv = (UIScrollView*)v;
				BOOL can = [dir isEqualToString:@"down"] || [dir isEqualToString:@"up"] ? sv.contentSize.height > sv.bounds.size.height + 1
					: sv.contentSize.width > sv.bounds.size.width + 1;
				double a = sv.bounds.size.width * sv.bounds.size.height;
				if (can && sv.scrollEnabled && a > area) { best = sv; area = a; }
			}
			[stack addObjectsFromArray:v.subviews];
		}
		if (!best) { reply(@{ @"error": @"no scroll view that scrolls that way" }); return; }
		CGPoint o = best.contentOffset;
		UIEdgeInsets in = best.adjustedContentInset;
		CGSize b = best.bounds.size, c = best.contentSize;
		if ([dir isEqualToString:@"down"]) o.y = MIN(o.y + b.height * amount, c.height - b.height + in.bottom);
		else if ([dir isEqualToString:@"up"]) o.y = MAX(o.y - b.height * amount, -in.top);
		else if ([dir isEqualToString:@"right"]) o.x = MIN(o.x + b.width * amount, c.width - b.width + in.right);
		else o.x = MAX(o.x - b.width * amount, -in.left);
		BOOL moved = !CGPointEqualToPoint(o, best.contentOffset);
		[best setContentOffset:o animated:NO];
		reply(@{ @"ok": @YES, @"moved": @(moved), @"view": NSStringFromClass([best class]) });
		return;
	}
	if ([op isEqualToString:@"scroll"] || [op isEqualToString:@"activate"]) {
		id rawOid = req[@"oid"];
		NSString* oid = [rawOid isKindOfClass:[NSString class]] ? rawOid : nil;
		if (!oid.length) { reply(@{ @"error": @"missing oid" }); return; }
		NSRange hash = [oid rangeOfString:@"#"];
		id e = find_oid(hash.location == NSNotFound ? oid : [oid substringToIndex:hash.location]);
		if (!e) { reply(@{ @"error": @"element gone" }); return; }
		BOOL ok = NO;
		if ([op isEqualToString:@"activate"]) {
			ok = [e accessibilityActivate];
			// what VoiceOver does when an element does not activate itself: a tap at its activation point (SwiftUI's
			// list rows / links). "tap": do that in the process
			if (!ok && [req[@"tap"] boolValue]) {
				UIWindow* win = window_of(e);
				CGPoint sp = [e accessibilityActivationPoint];
				CGPoint wp = sp;
				if (win.windowScene) wp = [win convertPoint:sp fromCoordinateSpace:win.windowScene.coordinateSpace];
				BOOL tapped = win && synth_tap(win, wp);
				reply(@{ @"ok": @(tapped), @"tapped": @(tapped), @"at": @[ @(wp.x), @(wp.y) ] });
				return;
			}
		}
		else {
			SEL s = NSSelectorFromString(@"accessibilityScrollToVisible");
			if ([e respondsToSelector:s]) ok = ((BOOL(*)(id, SEL))objc_msgSend)(e, s);
			if (!ok && [e isKindOfClass:[UIView class]]) {
				// the nearest scroll view brings the view's frame into its bounds
				UIView* v = e;
				for (UIView* p = v.superview; p; p = p.superview)
					if ([p isKindOfClass:[UIScrollView class]]) {
						[(UIScrollView*)p scrollRectToVisible:[v convertRect:v.bounds toView:p] animated:NO];
						ok = YES;
						break;
					}
			}
		}
		reply(@{ @"ok": @(ok) });
		return;
	}
	reply(@{ @"error": [NSString stringWithFormat:@"unknown op %@", op] });
}

// ---------------------------------------------------------------------------------------------------------------------
static bool write_all(int fd, const char* p, size_t n) {
	while (n) {
		ssize_t w = write(fd, p, n);
		if (w < 0 && errno == EINTR) continue;
		if (w <= 0) return false;
		p += w;
		n -= w;
	}
	return true;
}

static void serve(int fd) {
	NSMutableData* buf = [NSMutableData data];
	char tmp[4096];
	for (;;) {
		ssize_t n = read(fd, tmp, sizeof(tmp));
		if (n < 0 && errno == EINTR) continue;
		if (n <= 0) break;
		[buf appendBytes:tmp length:n];
		// a request is one JSON line: past 4 MB without a newline the connection is dropped
		if (buf.length > (4u << 20) && !memchr(buf.bytes, '\n', buf.length)) break;
		for (;;) {
			const char* b = buf.bytes;
			const char* nl = memchr(b, '\n', buf.length);
			if (!nl) break;
			NSData* line = [NSData dataWithBytes:b length:nl - b];
			[buf replaceBytesInRange:NSMakeRange(0, nl - b + 1) withBytes:NULL length:0];
			@autoreleasepool {
				NSDictionary* req = [NSJSONSerialization JSONObjectWithData:line options:0 error:nil];
				if (![req isKindOfClass:[NSDictionary class]]) req = @{ @"op": @"info" };
				// this runs outside the @try below: a timeout that is no number ("timeout": []) must not raise here
				id tv = req[@"timeout"];
				double timeout = [tv isKindOfClass:[NSNumber class]] ? [tv doubleValue] : 5.0;
				if (!(timeout >= 0.05)) timeout = 0.05;
				if (timeout > 600) timeout = 600;
				__block NSData* answer = nil;
				__block volatile int replied = 0;
				dispatch_semaphore_t sem = dispatch_semaphore_create(0);
				void (^finish)(NSData*) = ^(NSData* data) {
					if (!__sync_bool_compare_and_swap(&replied, 0, 1)) return;
					answer = data;
					dispatch_semaphore_signal(sem);
				};
				uint64_t t0 = clock_gettime_nsec_np(CLOCK_MONOTONIC);
				dispatch_async(dispatch_get_main_queue(), ^{
					uint64_t t1 = clock_gettime_nsec_np(CLOCK_MONOTONIC);
					@try {
						// Drop any queued request whose caller already timed out so cold launches do not accumulate stale tree walks.
						if ((t1 - t0) >= (uint64_t)(timeout * (double)NSEC_PER_SEC)) return;
						handle(req, ^(NSDictionary* r) {
							NSData* data = nil;
							@try {
								NSMutableDictionary* m = [r isKindOfClass:[NSDictionary class]] ? [r mutableCopy] : [NSMutableDictionary dictionary];
								m[@"wait_ms"] = @((t1 - t0) / 1000000);
								m[@"ms"] = @((clock_gettime_nsec_np(CLOCK_MONOTONIC) - t0) / 1000000);
								data = [NSJSONSerialization dataWithJSONObject:m options:0 error:nil];
							} @catch (NSException* ex) {
								data = [NSJSONSerialization dataWithJSONObject:@{ @"error": ex.reason ?: ex.name ?: @"simax serialize exception" } options:0 error:nil];
							} @finally {
								finish(data ?: [@"{\"error\":\"simax serialize failed\"}" dataUsingEncoding:NSUTF8StringEncoding]);
							}
						});
					} @catch (NSException* ex) {
						NSData* data = [NSJSONSerialization dataWithJSONObject:@{ @"error": ex.reason ?: ex.name ?: @"simax exception" } options:0 error:nil];
						finish(data ?: [@"{\"error\":\"simax exception\"}" dataUsingEncoding:NSUTF8StringEncoding]);
					}
				});
				NSData* response;
				if (dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(timeout * NSEC_PER_SEC))) != 0)
					response = [NSJSONSerialization dataWithJSONObject:@{ @"error": @"busy: the main thread did not answer in time",
						@"pid": @(getpid()), @"bundle": NSBundle.mainBundle.bundleIdentifier ?: @"" } options:0 error:nil];
				else response = answer ?: [@"{\"error\":\"simax empty reply\"}" dataUsingEncoding:NSUTF8StringEncoding];
				if (!write_all(fd, response.bytes, response.length) || !write_all(fd, "\n", 1)) goto out;
			}
		}
	}
out:
	close(fd);
}

static void* listen_thread(void* arg) {
	int s = (int)(intptr_t)arg;
	if (s < 0) return NULL;
	alog("listening on %s", g_path);
	for (;;) {
		// Darling's accept() needs an address buffer (simhid listen_thread)
		struct sockaddr_un peer;
		socklen_t plen = sizeof(peer);
		int c = accept(s, (struct sockaddr*)&peer, &plen);
		if (c < 0) {
			if (errno == EINTR) continue;
			usleep(100000);
			continue;
		}
		// one client at a time on this thread: the host asks each process once per snapshot, and a thread per
		// connection crashed apps when it exited (arm64jit's pthread_exit thunk, Preferences under the translator)
		struct timeval tv = { 30, 0 };
		setsockopt(c, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
		setsockopt(c, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));
		// x86Sim: a client that times out a slow cold-launch snapshot closes its end; return EPIPE instead of killing the guest app with SIGPIPE
		int nosigpipe = 1;
		setsockopt(c, SOL_SOCKET, SO_NOSIGPIPE, &nosigpipe, sizeof(nosigpipe));
		@autoreleasepool { serve(c); }
	}
	return NULL;
}

// <socket>.fg exists while the process is on screen (an application in the foreground, or inactive under an alert;
// SpringBoard always): the host only talks to those, so a suspended app (whose threads never answer) costs nothing
static char g_fg[260];
static _Atomic bool g_terminating = false;
static void set_fg(bool on) {
	static int cur = -1;
	if (on && atomic_load(&g_terminating)) return;
	// (the host removes the marker of a process FrontBoard suspended: made again when it comes back on screen)
	if (cur == (int)on && (!on || access(g_fg, F_OK) == 0)) return;
	cur = on;
	if (on) {
		int fd = open(g_fg, O_CREAT | O_WRONLY | O_TRUNC, 0644);
		if (fd >= 0) {
			const char* b = NSBundle.mainBundle.bundleIdentifier.UTF8String ?: getprogname();
			write_all(fd, b, strlen(b));
			close(fd);
		}
	} else {
		unlink(g_fg);
	}
}

static void cleanup(void) {
	atomic_store(&g_terminating, true);
	unlink(g_path);
	unlink(g_fg);
}

static void start(void) {
	struct sockaddr_un a = { 0 };
	int s = socket(AF_UNIX, SOCK_STREAM, 0);
	if (s < 0) {
		alog("cannot create socket for %s: errno %d", g_path, errno);
		return;
	}
	a.sun_family = AF_UNIX;
	strlcpy(a.sun_path, g_path, sizeof(a.sun_path));
	unlink(g_path);
	// Bind and listen synchronously before writing .fg so host snapshots never observe a .fg marker before the socket is accepting.
	if (bind(s, (struct sockaddr*)&a, sizeof(a)) != 0 || listen(s, 4) != 0) {
		alog("cannot listen on %s: errno %d", g_path, errno);
		close(s);
		return;
	}
	atexit(cleanup);
	pthread_t t;
	if (pthread_create(&t, NULL, listen_thread, (void*)(intptr_t)s) != 0) {
		alog("cannot spawn listen_thread for %s: errno %d", g_path, errno);
		close(s);
		cleanup();
		return;
	}
	pthread_detach(t);
	NSNotificationCenter* nc = NSNotificationCenter.defaultCenter;
	for (NSString* n in @[ UIApplicationWillEnterForegroundNotification, UIApplicationDidBecomeActiveNotification ])
		[nc addObserverForName:n object:nil queue:nil usingBlock:^(NSNotification* note) { set_fg(true); }];
	[nc addObserverForName:UIApplicationDidEnterBackgroundNotification object:nil queue:nil usingBlock:^(NSNotification* note) {
		set_fg(![app_state() isEqualToString:@"background"]);
	}];
	// a view service's scene / hosted window comes and goes without the application's notifications
	for (NSString* n in @[ UISceneWillEnterForegroundNotification, UISceneDidActivateNotification, UISceneDidEnterBackgroundNotification,
		     UISceneDidDisconnectNotification, UIWindowDidBecomeVisibleNotification, UIWindowDidBecomeHiddenNotification ])
		[nc addObserverForName:n object:nil queue:nil usingBlock:^(NSNotification* note) {
			// after UIKit updated the scene's state
			dispatch_async(dispatch_get_main_queue(), ^{ set_fg(![app_state() isEqualToString:@"background"]); });
		}];
	[nc addObserverForName:UIApplicationWillTerminateNotification object:nil queue:nil usingBlock:^(NSNotification* note) {
		cleanup();
	}];
	set_fg(![app_state() isEqualToString:@"background"]);
}

__attribute__((constructor)) static void simax_init(void) {
	if (getenv("X86SIM_AX_OFF")) return;
	const char* udid = getenv("SIMULATOR_UDID");
	const char* ring = getenv("SIMFB_RING");
	const char* slash = ring ? strrchr(ring, '/') : NULL;
	char dir[200];
	// X86SIM_AX_DIR: the sockets' directory as this process sees it (the same reader injected into Apple's simulator, to
	// compare timings: tests/ax/axfirst_e2e.py)
	if (getenv("X86SIM_AX_DIR")) snprintf(dir, sizeof(dir), "%s", getenv("X86SIM_AX_DIR"));
	else if (slash && !strncmp(ring, kSystemRoot, sizeof(kSystemRoot) - 1)) snprintf(dir, sizeof(dir), "%.*s", (int)(slash - ring), ring);
	else snprintf(dir, sizeof(dir), "%s/run/user/%u", kSystemRoot, (unsigned)getuid());
	int n = snprintf(g_path, sizeof(g_path), "%s/x86sim-ax-%s-%d.sock", dir, udid && *udid ? udid : "phone", getpid());
	if (n <= 0 || n >= (int)sizeof(((struct sockaddr_un*)0)->sun_path)) return;
	snprintf(g_fg, sizeof(g_fg), "%s/x86sim-ax-%s-%d.fg", dir, udid && *udid ? udid : "phone", getpid());
	// loaded into an app that already runs (libsimshim loads it when UIKit comes after launch, as in a Unity app): its
	// launch notification has gone, start now
	if (NSClassFromString(@"UIApplication") && UIApplication.sharedApplication) {
		dispatch_async(dispatch_get_main_queue(), ^{ start(); });
		return;
	}
	// only an application listens: many daemons link UIKit (sharingd, mobileassetd, ...) and never launch one
	static id obs;
	obs = [NSNotificationCenter.defaultCenter addObserverForName:UIApplicationDidFinishLaunchingNotification object:nil
		queue:nil usingBlock:^(NSNotification* note) {
			[NSNotificationCenter.defaultCenter removeObserver:obs];
			obs = nil;
			start();
		}];
}
