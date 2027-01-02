// x86Sim: simax's action requests for agents (agent tools round 2; host side tools/launcher/core/src/axact.rs, protocol
// docs/protocols/SIMAX.md). Kept apart from simax.m, which calls simax_actions_handle() from its request dispatch.
//
//   focus                  the first responder: oid, class, kind (textfield / securefield / searchfield / textview / web /
//                          keyinput / other), its frame on the screen, value, placeholder, and the oids of the views it
//                          is inside (the host matches a tapped element against them)
//   control, setvalue      controls: simax_controls.m
#include <TargetConditionals.h>
#if TARGET_OS_WATCH
#include <AvailabilityInternal.h>
#undef __API_UNAVAILABLE_PLATFORM_watchos
#define __API_UNAVAILABLE_PLATFORM_watchos watchos,introduced=2.0
#endif
#import <UIKit/UIKit.h>
#import <objc/runtime.h>
#import <objc/message.h>
#include <dlfcn.h>
#include <math.h>
#include <unistd.h>

// from simax.m
id simax_find_oid(NSString* oid);
UIResponder* simax_first_responder(void);
NSString* simax_hex(id o);
NSString* simax_input_binding(UIResponder* r, NSString* oid, int* verifiedPrivacy, const char** missOut);
int simax_input_privacy(id e, uint64_t t);
CGRect simax_view_screen_frame(UIView* v);

static BOOL isa_(id o, NSString* cls) {
	Class c = NSClassFromString(cls);
	return c && [o isKindOfClass:c];
}

static NSString* s_(id v) {
	if (!v) return nil;
	if ([v isKindOfClass:[NSString class]]) return [(NSString*)v length] ? v : nil;
	if ([v isKindOfClass:[NSAttributedString class]]) { NSString* s = [v string]; return s.length ? s : nil; }
	if ([v respondsToSelector:@selector(stringValue)]) return [v stringValue];
	return nil;
}

static id kv(id o, NSString* k) {
	@try { return [o valueForKey:k]; } @catch (id ex) { return nil; }
}

static NSArray* rect_a(CGRect f) {
	return @[ @(round(f.origin.x * 10) / 10), @(round(f.origin.y * 10) / 10), @(round(f.size.width * 10) / 10), @(round(f.size.height * 10) / 10) ];
}

// ---------------------------------------------------------------------------------------------------------------------
// focus
static NSDictionary* focus_info(NSString* expected) {
	UIResponder* r = simax_first_responder();
	if (!r) return @{ @"focused": @NO };
	NSMutableDictionary* d = [NSMutableDictionary dictionary];
	NSString* cls = NSStringFromClass([r class]);
	d[@"focused"] = @YES;
	d[@"pid"] = @(getpid());
	d[@"oid"] = simax_hex(r);
	d[@"class"] = cls;
	BOOL input = [r conformsToProtocol:@protocol(UIKeyInput)];
	d[@"text_input"] = @(input);
	NSString* kind = @"other";
	uint64_t rt = 0;
	@try { rt = [r accessibilityTraits]; } @catch (id ex) { rt = 0; }
	int privacy = simax_input_privacy(r, rt);
	const char* bindMiss = NULL;
	NSString* binding = expected ? simax_input_binding(r, expected, &privacy, &bindMiss) : nil;
	if (binding) {
		input = YES;
		d[@"text_input"] = @YES;
		d[@"input_binding"] = binding;
		d[@"expected_oid"] = expected;
	} else if (bindMiss) {
		d[@"binding_miss"] = @(bindMiss);
	}
	BOOL secure = (privacy == 1);
	if ([cls containsString:@"WKContentView"]) {
		kind = @"web";
		if (privacy == 0) privacy = 2;  // DOM password state is owned by JS, not UIKit
	}
	else if (secure) kind = @"securefield";
	else if (isa_(r, @"UISearchTextField")) kind = @"searchfield";
	else if (isa_(r, @"UITextField")) kind = @"textfield";
	else if (isa_(r, @"UITextView")) kind = @"textview";
	else if (input) kind = @"keyinput";
	d[@"kind"] = kind;
	d[@"privacy"] = privacy == 1 ? @"secure" : (privacy == 2 ? @"unknown" : @"plain");
	if ([r isKindOfClass:[UIView class]]) {
		UIView* v = (UIView*)r;
		if (v.window) d[@"frame"] = rect_a(simax_view_screen_frame(v));
		NSMutableArray* up = [NSMutableArray array];
		for (UIView* p = v.superview; p && up.count < 40; p = p.superview) [up addObject:simax_hex(p)];
		d[@"inside"] = up;
	}
	if (![kind isEqualToString:@"web"] && ![kind isEqualToString:@"other"]) {
		if (privacy == 0) {
			NSString* t = s_(kv(r, @"text"));
			if (t) d[@"value"] = t;
		}
		NSString* ph = nil;
		@try {
			ph = [r respondsToSelector:@selector(placeholder)] ? s_(((id(*)(id, SEL))objc_msgSend)(r, @selector(placeholder))) : nil;
		} @catch (id ex) { ph = nil; }
		if (ph) d[@"placeholder"] = ph;
		NSString* l = nil;
		@try { l = s_([r accessibilityLabel]); } @catch (id ex) { l = nil; }
		if (l) d[@"label"] = l;
		NSString* i = s_(kv(r, @"accessibilityIdentifier"));
		if (i) d[@"id"] = i;
	}
	return d;
}

// ---------------------------------------------------------------------------------------------------------------------
// audio_state & audio_interrupt (public AVAudioSession + MPNowPlayingInfoCenter, zero extra framework link deps)
static NSDictionary* audio_state_info(void) {
	NSMutableDictionary* d = [NSMutableDictionary dictionary];
	d[@"ok"] = @YES;
	d[@"pid"] = @(getpid());

	Class avCls = NSClassFromString(@"AVAudioSession");
	id session = avCls ? ((id (*)(id, SEL))objc_msgSend)((id)avCls, @selector(sharedInstance)) : nil;
	if (session) {
		NSMutableDictionary* av = [NSMutableDictionary dictionary];
		NSString* cat = s_(kv(session, @"category"));
		if (cat) av[@"category"] = cat;
		NSString* mode = s_(kv(session, @"mode"));
		if (mode) av[@"mode"] = mode;
		if ([session respondsToSelector:@selector(sampleRate)]) {
			double rate = ((double (*)(id, SEL))objc_msgSend)(session, @selector(sampleRate));
			if (isfinite(rate) && rate >= 0.0) av[@"sample_rate"] = @(rate);
		}
		if ([session respondsToSelector:@selector(outputNumberOfChannels)]) {
			NSInteger ch = ((NSInteger (*)(id, SEL))objc_msgSend)(session, @selector(outputNumberOfChannels));
			if (ch >= 0) av[@"output_channels"] = @(ch);
		}
		id route = [session respondsToSelector:@selector(currentRoute)]
			? ((id (*)(id, SEL))objc_msgSend)(session, @selector(currentRoute))
			: nil;
		id outs = route ? kv(route, @"outputs") : nil;
		if ([outs isKindOfClass:[NSArray class]]) {
			NSMutableArray* ports = [NSMutableArray array];
			for (id port in (NSArray*)outs) {
				NSMutableDictionary* pd = [NSMutableDictionary dictionary];
				NSString* pt = s_(kv(port, @"portType"));
				NSString* pn = s_(kv(port, @"portName"));
				if (pt) pd[@"port_type"] = pt;
				if (pn) pd[@"port_name"] = pn;
				if (pd.count) [ports addObject:pd];
			}
			av[@"outputs"] = ports;
		}
		d[@"audio_session"] = av;
	}

	Class npCls = NSClassFromString(@"MPNowPlayingInfoCenter");
	id center = npCls ? ((id (*)(id, SEL))objc_msgSend)((id)npCls, @selector(defaultCenter)) : nil;
	if (center) {
		NSMutableDictionary* np = [NSMutableDictionary dictionary];
		if ([center respondsToSelector:@selector(playbackState)]) {
			NSUInteger st = ((NSUInteger (*)(id, SEL))objc_msgSend)(center, @selector(playbackState));
			np[@"playback_state"] = @(st);
		}
		id info = kv(center, @"nowPlayingInfo");
		if ([info isKindOfClass:[NSDictionary class]]) {
			NSDictionary* map = (NSDictionary*)info;
			NSDictionary* strKeys = @{
				@"title": @"title",
				@"artist": @"artist",
				@"albumTitle": @"album",
			};
			for (NSString* k in strKeys) {
				id v = map[k];
				if ([v isKindOfClass:[NSString class]]) np[strKeys[k]] = v;
			}
			NSDictionary* numKeys = @{
				@"playbackDuration": @"duration_s",
				@"MPNowPlayingInfoPropertyElapsedPlaybackTime": @"elapsed_s",
				@"MPNowPlayingInfoPropertyPlaybackRate": @"playback_rate",
			};
			for (NSString* k in numKeys) {
				id v = map[k];
				if ([v isKindOfClass:[NSNumber class]]) {
					double x = [(NSNumber*)v doubleValue];
					if (isfinite(x)) np[numKeys[k]] = @(x);
				}
			}
		}
		d[@"now_playing"] = np;
	}

	Class rcCls = NSClassFromString(@"MPRemoteCommandCenter");
	id rcCenter = rcCls ? ((id (*)(id, SEL))objc_msgSend)((id)rcCls, @selector(sharedCommandCenter)) : nil;
	if (rcCenter) {
		NSMutableDictionary* rc = [NSMutableDictionary dictionary];
		NSDictionary* cmds = @{
			@"playCommand": @"play",
			@"pauseCommand": @"pause",
			@"togglePlayPauseCommand": @"toggle_play_pause",
			@"nextTrackCommand": @"next",
			@"previousTrackCommand": @"previous",
			@"changePlaybackPositionCommand": @"seek",
		};
		for (NSString* prop in cmds) {
			id cmdObj = kv(rcCenter, prop);
			if (cmdObj && [cmdObj respondsToSelector:@selector(isEnabled)]) {
				BOOL en = ((BOOL (*)(id, SEL))objc_msgSend)(cmdObj, @selector(isEnabled));
				rc[cmds[prop]] = @(en);
			}
		}
		d[@"remote_commands"] = rc;
	}
	return d;
}

static NSDictionary* remote_command_deliver(NSDictionary* req) {
	NSString* cmd = [req[@"command"] isKindOfClass:[NSString class]] ? req[@"command"] : nil;
	uint32_t mrCmd = 0;
	if ([cmd isEqualToString:@"play"]) mrCmd = 0;
	else if ([cmd isEqualToString:@"pause"]) mrCmd = 1;
	else if ([cmd isEqualToString:@"toggle_play_pause"]) mrCmd = 2;
	else if ([cmd isEqualToString:@"next"]) mrCmd = 4;
	else if ([cmd isEqualToString:@"previous"]) mrCmd = 5;
	else return @{ @"ok": @NO, @"error": @"invalid_command" };

	typedef Boolean (*MRSendFn)(uint32_t, CFDictionaryRef);
	static MRSendFn sendFn = NULL;
	static BOOL triedLoad = NO;
	if (!triedLoad) {
		triedLoad = YES;
		void* h = dlopen("/System/Library/PrivateFrameworks/MediaRemote.framework/MediaRemote", RTLD_LAZY);
		if (h) sendFn = (MRSendFn)dlsym(h, "MRMediaRemoteSendCommand");
	}
	if (!sendFn) {
		return @{ @"ok": @NO, @"error": @"media_remote_unavailable" };
	}
	Boolean sent = sendFn(mrCmd, NULL);
	if (!sent) {
		return @{ @"ok": @NO, @"error": @"media_remote_send_failed", @"command": cmd };
	}
	return @{ @"ok": @YES, @"pid": @(getpid()), @"command": cmd, @"via": @"MediaRemote" };
}

static NSDictionary* audio_interrupt_deliver(NSDictionary* req) {
	NSString* phase = [req[@"phase"] isKindOfClass:[NSString class]] ? req[@"phase"] : nil;
	BOOL began = [phase isEqualToString:@"began"];
	BOOL ended = [phase isEqualToString:@"ended"];
	if (!began && !ended) {
		return @{ @"ok": @NO, @"error": @"invalid_phase" };
	}
	Class avCls = NSClassFromString(@"AVAudioSession");
	id session = avCls ? ((id (*)(id, SEL))objc_msgSend)((id)avCls, @selector(sharedInstance)) : nil;
	if (!session) {
		return @{ @"ok": @NO, @"error": @"av_audio_session_unavailable" };
	}
	BOOL shouldResume = ended && [req[@"should_resume"] isKindOfClass:[NSNumber class]] && [req[@"should_resume"] boolValue];
	NSDictionary* userInfo = began
		? @{ @"AVAudioSessionInterruptionTypeKey": @(1), @"AVAudioSessionInterruptionReasonKey": @(0) }
		: @{ @"AVAudioSessionInterruptionTypeKey": @(0), @"AVAudioSessionInterruptionOptionKey": @(shouldResume ? 1 : 0) };
	[[NSNotificationCenter defaultCenter] postNotificationName:@"AVAudioSessionInterruptionNotification"
	                                                    object:session
	                                                  userInfo:userInfo];
	return @{ @"ok": @YES, @"pid": @(getpid()), @"phase": phase, @"should_resume": @(shouldResume) };
}

BOOL simax_controls_handle(NSString* op, NSDictionary* req, void (^reply)(NSDictionary*));

BOOL simax_actions_handle(NSString* op, NSDictionary* req, void (^reply)(NSDictionary*)) {
	if ([op isEqualToString:@"focus"]) { reply(focus_info(req[@"expected_oid"])); return YES; }
	if ([op isEqualToString:@"audio_state"]) { reply(audio_state_info()); return YES; }
	if ([op isEqualToString:@"audio_interrupt"]) { reply(audio_interrupt_deliver(req)); return YES; }
	if ([op isEqualToString:@"remote_command"]) { reply(remote_command_deliver(req)); return YES; }
	return simax_controls_handle(op, req, reply);   // control, setvalue (simax_controls.m)
}
