// x86Sim: CoreSimulator's side of Apple's CoreSimulatorBridge (included by openurl.m). On a Mac, CoreSimulatorService
// asks the device's CoreSimulatorBridge (com.apple.CoreSimulator.host_support, a MIG subsystem from 1000) to launch,
// install, open URLs, ...; the requests are CoreSimulator.framework's host_support_mig_* client stubs (Xcode 27.2,
// CoreSimulator 1174.21). Here Apple's Bridge runs as the device's job (core mksimdevice.rs) and this is its
// client, for cli/libexec/simctl.py: a request {"cmd": "bridge", "routine": <name>, "strings": [...], "object": <JSON>,
// "ints": [...]} answers {"ok", "kr", "ints": [...], "objects": [...]} with the reply's archived objects as JSON.
//
// The wire, as the stubs build it: a request is complex when it carries an object (one OOL descriptor: the object's
// NSKeyedArchiver secure archive, CoreSimulatorUtilities' sim_securelyArchivedDataWithRootObject:), then NDR, then the
// strings (0x800 bytes each, zero filled), then the ints and the OOL's count. A reply: a plain error (0x24: RetCode at
// 0x20) or complex with N OOL descriptors (archives), NDR, ints, and the descriptors' counts. Reply id = request + 100.
//
// Xcode 26's Bridge (CoreSimulator 1051.55, Xcode 26.6) has the same routines without four of Xcode 27's: no
// install_app_with_info (1004), send_signal, app_icon, set_dynamic_island_suppressed (1048-1050), so every routine from
// uninstall_app on is one id lower (1005-1047 -> 1004-1046), and get_ca_debug_option / is_os_feature_enabled answer a
// 32-bit value (reply 0x28). bridgeTable() tells them apart once per process (from the MIG tables' argument counts and
// reply sizes; a request the other table's routine does not take is refused by MIG's size check, MIG_BAD_ARGUMENTS).
#include <mach/mach.h>

extern kern_return_t bootstrap_look_up(mach_port_t, const char*, mach_port_t*);
// marked unavailable in the tvOS / watchOS SDKs' headers; libSystem has it
extern mach_msg_return_t br_mach_msg(mach_msg_header_t*, mach_msg_option_t, mach_msg_size_t, mach_msg_size_t, mach_port_name_t,
	mach_msg_timeout_t, mach_port_name_t) __asm__("_mach_msg");
extern void br_mach_msg_destroy(mach_msg_header_t*) __asm__("_mach_msg_destroy");

// in: the inline arguments in order: s a string (0x800 bytes), i an int, d a double, o an object (an OOL archive,
// whose descriptor comes first and whose count comes last); out: o an OOL archive (descriptors), i an int after NDR,
// q a u64 (a simple reply's value after RetCode). From the stubs' send / receive sizes.
struct routine { const char* name; int id; const char* in; const char* out; };
static const struct routine routines[] = {
	{ "keyboard_layout_set_lang", 1000, "s", "" },
	{ "open_url", 1001, "s", "o" },
	{ "add_photo", 1002, "s", "o" },
	{ "install_app", 1003, "so", "o" },
	{ "install_app_with_info", 1004, "so", "oo" },
	{ "uninstall_app", 1005, "so", "o" },
	{ "launch_app", 1006, "so", "oi" },
	{ "darwin_notification_post", 1007, "s", "" },
	{ "darwin_notification_set_state", 1008, "sq", "" },
	{ "darwin_notification_get_state", 1009, "s", "q" },
	{ "icloud_sync", 1010, "", "o" },
	{ "list_apps", 1011, "", "oo" },
	{ "app_info", 1012, "s", "oo" },
	{ "add_video", 1013, "s", "o" },
	{ "ids_relay_connect", 1014, "s", "o" },
	{ "ids_relay_disconnect", 1015, "s", "o" },
	{ "ids_relay_unpair", 1016, "s", "o" },
	{ "ids_relay_set_active", 1017, "s", "o" },
	{ "ids_relay_remove_unpaired", 1018, "o", "o" },
	{ "terminate_app", 1019, "s", "o" },
	{ "add_media", 1020, "o", "o" },
	{ "boot_status", 1021, "", "oi" },
	{ "get_status_bar_overrides", 1022, "", "o" },
	{ "set_status_bar_overrides", 1023, "o", "o" },
	{ "set_carplay_state", 1024, "i", "o" },
	{ "get_user_interface_style", 1025, "", "o" },
	{ "set_user_interface_style", 1026, "o", "o" },
	{ "send_push_notification", 1027, "o", "o" },
	{ "set_privacy_access", 1028, "ssi", "o" },
	{ "reset_privacy_access", 1029, "ss", "o" },
	{ "add_certificate", 1030, "si", "o" },
	{ "reset_keychain", 1031, "", "o" },
	{ "install_app_data_container", 1032, "s", "o" },
	{ "get_increase_contrast_enabled", 1033, "", "o" },
	{ "set_increase_contrast_enabled", 1034, "o", "o" },
	{ "get_content_size_category", 1035, "", "o" },
	{ "set_content_size_category", 1036, "o", "o" },
	{ "keyboard_set_enabled", 1037, "ii", "o" },
	{ "get_ca_debug_option", 1038, "i", "q" },
	{ "set_ca_debug_option", 1039, "ii", "" },
	{ "get_available_location_scenarios", 1040, "", "o" },
	{ "clear_location", 1041, "", "o" },
	{ "set_location_scenario", 1042, "s", "o" },
	{ "set_location_scenario_path", 1043, "s", "o" },
	{ "set_location_lat_lon", 1044, "dd", "o" },
	{ "set_backlight_active", 1045, "i", "o" },
	{ "set_location_waypoints", 1046, "oddd", "o" },
	{ "is_os_feature_enabled", 1047, "ss", "q" },
	{ "send_signal", 1048, "ii", "o" },
	{ "app_icon", 1049, "so", "oo" },
	{ "set_dynamic_island_suppressed", 1050, "i", "o" },
};

static id jsonable(id o) {
	if (!o || o == (id)kCFNull) return [NSNull null];
	if ([o isKindOfClass:NSString.class] || [o isKindOfClass:NSNumber.class]) return o;
	if ([o isKindOfClass:NSDictionary.class]) {
		NSMutableDictionary* d = [NSMutableDictionary dictionary];
		for (id k in o) d[[k description]] = jsonable(o[k]);
		return d;
	}
	if ([o isKindOfClass:NSArray.class] || [o isKindOfClass:NSSet.class]) {
		NSMutableArray* a = [NSMutableArray array];
		for (id x in o) [a addObject:jsonable(x)];
		return a;
	}
	if ([o isKindOfClass:NSError.class]) {
		NSError* e = o;
		return @{ @"error_domain": e.domain, @"error_code": @(e.code), @"description": e.localizedDescription ?: @"",
			@"userInfo": jsonable(e.userInfo) };
	}
	if ([o isKindOfClass:NSURL.class]) return [o absoluteString];
	if ([o isKindOfClass:NSDate.class]) return @([(NSDate*)o timeIntervalSince1970]);
	if ([o isKindOfClass:NSData.class]) return [o base64EncodedStringWithOptions:0];
	return [o description];
}

static NSSet* archiveClasses(void) {
	return [NSSet setWithObjects:NSDictionary.class, NSArray.class, NSString.class, NSNumber.class, NSError.class, NSData.class,
		NSDate.class, NSURL.class, NSSet.class, NSNull.class, NSUUID.class, nil];
}

static NSDictionary* bridgeCall(NSDictionary* q);

// 27: Xcode 27's routine ids (the table above); 26: Xcode 26's (one lower from 1005, four routines missing); 0: not
// known yet. darwin_notification_get_state ("s" -> q) is 1009 in Xcode 27; in Xcode 26, 1009 is icloud_sync, which
// takes no arguments, so MIG refuses the probe's size there (MIG_BAD_ARGUMENTS) before running anything.
static int bridgeTable(void) {
	static int table;
	if (table) return table;
	NSDictionary* r = bridgeCall(@{ @"routine": @"darwin_notification_get_state", @"strings": @[ @"com.apple.x86sim.bridge-probe" ],
		@"raw_id": @1009, @"timeout": @5 });
	// an answer settles it (whatever the notification's state); no answer (the Bridge not up yet) asks again next time
	if ([r[@"ok"] boolValue]) table = [r[@"kr"] intValue] == -304 /* MIG_BAD_ARGUMENTS */ ? 26 : 27;
	return table ?: 27;
}

static NSDictionary* bridgeCall(NSDictionary* q) {
	const struct routine* r = NULL;
	for (size_t i = 0; i < sizeof routines / sizeof routines[0]; i++)
		if ([q[@"routine"] isEqual:@(routines[i].name)]) r = &routines[i];
	if (!r) return @{ @"ok": @NO, @"error": [NSString stringWithFormat:@"no routine %@", q[@"routine"]] };
	int msgid = r->id;
	if (q[@"raw_id"]) msgid = [q[@"raw_id"] intValue];
	else if (bridgeTable() == 26) {
		if (r->id == 1004 || r->id >= 1048)
			return @{ @"ok": @NO, @"error": [NSString stringWithFormat:@"this CoreSimulatorBridge (Xcode 26) has no %s", r->name] };
		if (r->id >= 1005) msgid = r->id - 1;
	}
	mach_port_t port = MACH_PORT_NULL;
	kern_return_t kr = bootstrap_look_up(bootstrap_port, "com.apple.CoreSimulator.host_support", &port);
	if (kr) return @{ @"ok": @NO, @"error": [NSString stringWithFormat:@"no CoreSimulatorBridge (look up: %d)", kr] };
	const int has_obj = strchr(r->in, 'o') != NULL;
	NSData* arch = nil;
	if (has_obj) {
		NSError* e = nil;
		id obj = q[@"object"] ?: @{};
		arch = [NSKeyedArchiver archivedDataWithRootObject:obj requiringSecureCoding:YES error:&e];
		if (!arch) { mach_port_deallocate(mach_task_self(), port); return @{ @"ok": @NO, @"error": e.description ?: @"archive" }; }
	}
	NSArray* strs = q[@"strings"] ?: @[];
	NSArray* nums = q[@"ints"] ?: @[];
	const size_t cap = 65536;   // the request, then the reply in the same buffer
	uint8_t* m = calloc(1, cap);
	mach_msg_header_t* h = (mach_msg_header_t*)m;
	size_t o = sizeof *h;
	if (has_obj) {
		*(uint32_t*)(m + o) = 1; o += 4;
		mach_msg_ool_descriptor_t* d = (mach_msg_ool_descriptor_t*)(m + o);
		d->address = (void*)arch.bytes; d->size = (mach_msg_size_t)arch.length;
		d->deallocate = 0; d->copy = MACH_MSG_VIRTUAL_COPY; d->type = MACH_MSG_OOL_DESCRIPTOR;
		o += sizeof *d;
	}
	if (*r->in) { memcpy(m + o, &NDR_record, 8); o += 8; }   // a request without arguments is the bare header
	int si = 0, ni = 0;
	for (const char* f = r->in; *f; f++) {
		if (*f == 's') {
			NSString* v = si < (int)strs.count ? [strs[si] description] : @"";
			si++;
			strncpy((char*)m + o, v.UTF8String, 0x7ff);
			o += 0x800;
		} else if (*f == 'i') {
			*(int32_t*)(m + o) = ni < (int)nums.count ? [nums[ni] intValue] : 0; ni++; o += 4;
		} else if (*f == 'q') {
			*(uint64_t*)(m + o) = ni < (int)nums.count ? [nums[ni] unsignedLongLongValue] : 0; ni++; o += 8;
		} else if (*f == 'd') {
			*(double*)(m + o) = ni < (int)nums.count ? [nums[ni] doubleValue] : 0; ni++; o += 8;
		}
	}
	if (has_obj) { *(uint32_t*)(m + o) = (uint32_t)arch.length; o += 4; }
	const size_t size = o;
	mach_port_t reply = mig_get_reply_port();
	h->msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE) | (has_obj ? MACH_MSGH_BITS_COMPLEX : 0);
	h->msgh_size = (mach_msg_size_t)size;
	h->msgh_remote_port = port;
	h->msgh_local_port = reply;
	h->msgh_id = msgid;
	// Split send (capped at 2 s) and receive (timeout_ms) so a full/wedged CoreSimulatorBridge port fails fast
	// and worst-case latency is bounded by 2 s + timeout_ms rather than 2 * timeout_ms (issue #89).
	int timeout_ms = q[@"timeout"] ? [q[@"timeout"] intValue] * 1000 : 25000;
	if (timeout_ms < 1000) timeout_ms = 1000;
	const int send_timeout_ms = timeout_ms < 2000 ? timeout_ms : 2000;
	kr = br_mach_msg(h, MACH_SEND_MSG | MACH_SEND_TIMEOUT, (mach_msg_size_t)size, 0, MACH_PORT_NULL, send_timeout_ms, MACH_PORT_NULL);
	if (kr == MACH_MSG_SUCCESS) {
		kr = br_mach_msg(h, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, (mach_msg_size_t)cap, reply, timeout_ms, MACH_PORT_NULL);
	}
	if (kr != MACH_MSG_SUCCESS) {
		free(m);
		mach_port_deallocate(mach_task_self(), port);
		// Always tear down the cached MIG reply port on ANY send/receive error so a late reply can never poison the next call.
		mig_dealloc_reply_port(reply);
		if (kr == MACH_RCV_TIMED_OUT || kr == MACH_SEND_TIMED_OUT)
			return @{ @"ok": @NO, @"error": @"CoreSimulatorBridge did not answer" };
		return @{ @"ok": @NO, @"error": [NSString stringWithFormat:@"mach_msg 0x%x", kr] };
	}
	mach_port_deallocate(mach_task_self(), port);
	uint8_t* p = m;
	NSMutableDictionary* out = [@{ @"ok": @YES } mutableCopy];
	mach_msg_header_t* rh = (mach_msg_header_t*)p;
	out[@"reply_id"] = @(rh->msgh_id);
	if (rh->msgh_id != msgid + 100) {
		int got_id = rh->msgh_id;
		br_mach_msg_destroy(rh);
		mig_dealloc_reply_port(reply);
		free(m);
		if (got_id == 71 /* MACH_NOTIFY_SEND_ONCE */)
			return @{ @"ok": @NO, @"error": @"CoreSimulatorBridge did not answer (connection lost)" };
		return @{ @"ok": @NO, @"error": [NSString stringWithFormat:@"CoreSimulatorBridge unexpected reply id %d (expected %d)", got_id, msgid + 100] };
	}
	if (!(rh->msgh_bits & MACH_MSGH_BITS_COMPLEX)) {
		if (rh->msgh_size < 0x24 || rh->msgh_size > cap) {
			unsigned got_sz = rh->msgh_size;
			br_mach_msg_destroy(rh);
			mig_dealloc_reply_port(reply);
			free(m);
			return @{ @"ok": @NO, @"error": [NSString stringWithFormat:@"CoreSimulatorBridge short reply (%u bytes)", got_sz] };
		}
		out[@"kr"] = @(*(int32_t*)(p + 0x20));
		// a u64 after RetCode (Xcode 27), or a 32-bit value (Xcode 26's get_ca_debug_option / is_os_feature_enabled)
		if (strchr(r->out, 'q') && rh->msgh_size >= 0x2c) out[@"ints"] = @[ @(*(uint64_t*)(p + 0x24)) ];
		else if (strchr(r->out, 'q') && rh->msgh_size >= 0x28) out[@"ints"] = @[ @(*(uint32_t*)(p + 0x24)) ];
		free(m);
		return out;
	}
	if (rh->msgh_size < sizeof(*rh) + 4 || rh->msgh_size > cap) {
		unsigned got_sz = rh->msgh_size;
		br_mach_msg_destroy(rh);
		mig_dealloc_reply_port(reply);
		free(m);
		return @{ @"ok": @NO, @"error": [NSString stringWithFormat:@"CoreSimulatorBridge invalid complex reply (%u bytes)", got_sz] };
	}
	uint32_t nd = *(uint32_t*)(p + sizeof *rh);
	size_t ro = sizeof *rh + 4;
	size_t max_nd = (rh->msgh_size - ro) / sizeof(mach_msg_ool_descriptor_t);
	if (nd > 64 || nd > max_nd) {
		br_mach_msg_destroy(rh);
		mig_dealloc_reply_port(reply);
		free(m);
		return @{ @"ok": @NO, @"error": [NSString stringWithFormat:@"CoreSimulatorBridge invalid descriptor count %u", nd] };
	}
	for (uint32_t i = 0; i < nd; i++) {
		mach_msg_ool_descriptor_t* d = (mach_msg_ool_descriptor_t*)(p + ro + i * sizeof(*d));
		if (d->type != MACH_MSG_OOL_DESCRIPTOR) {
			br_mach_msg_destroy(rh);
			mig_dealloc_reply_port(reply);
			free(m);
			return @{ @"ok": @NO, @"error": [NSString stringWithFormat:@"CoreSimulatorBridge unexpected descriptor type %u", d->type] };
		}
	}
	NSMutableArray* objs = [NSMutableArray array];
	NSMutableArray* datas = [NSMutableArray array];
	for (uint32_t i = 0; i < nd; i++) {
		mach_msg_ool_descriptor_t* d = (mach_msg_ool_descriptor_t*)(p + ro);
		[datas addObject:d->size && d->address ? [NSData dataWithBytes:d->address length:d->size] : [NSData data]];
		if (d->address && d->size) vm_deallocate(mach_task_self(), (vm_address_t)d->address, d->size);
		ro += sizeof *d;
	}
	ro += 8;   // NDR
	NSMutableArray* ints = [NSMutableArray array];
	for (const char* f = r->out; *f; f++) {
		if (*f == 'i') {
			if (ro + 4 > rh->msgh_size) break;
			[ints addObject:@(*(int32_t*)(p + ro))];
			ro += 4;
		}
	}
	for (NSData* d in datas) {
		id obj = nil;
		if (d.length) {
			NSError* e = nil;
			obj = [NSKeyedUnarchiver unarchivedObjectOfClasses:archiveClasses() fromData:d error:&e];
			if (!obj) obj = @{ @"undecodable": e.description ?: @"", @"bytes": @(d.length) };
		}
		[objs addObject:jsonable(obj)];
	}
	out[@"kr"] = @0;
	out[@"ints"] = ints;
	out[@"objects"] = objs;
	free(m);
	return out;
}

// ---- simctl's app commands on top of the Bridge (the requests x86sim-ctl simctl, x86sim test and the launcher send)

static NSString* flattenLine(id s) {
	NSString* str = [s isKindOfClass:NSString.class] ? s : ([s description] ?: @"");
	return [[str stringByReplacingOccurrencesOfString:@"\r" withString:@" "] stringByReplacingOccurrencesOfString:@"\n" withString:@" "];
}

static NSString* formatNSErrorDict(NSDictionary* o, int depth) {
	NSString* desc = flattenLine(o[@"description"]);
	NSDictionary* ui = [o[@"userInfo"] isKindOfClass:NSDictionary.class] ? o[@"userInfo"] : nil;
	NSString* reason = [ui[@"NSLocalizedFailureReason"] isKindOfClass:NSString.class] ? flattenLine(ui[@"NSLocalizedFailureReason"]) : nil;
	NSMutableString* out = [NSMutableString stringWithFormat:@"%@ (domain=%@, code=%@)", desc, o[@"error_domain"] ?: @"?", o[@"error_code"] ?: @"?"];
	if (reason.length && ![desc containsString:reason]) {
		[out appendFormat:@" [reason: %@]", reason];
	}
	if (depth < 4 && ui) {
		NSDictionary* under = [ui[@"NSUnderlyingError"] isKindOfClass:NSDictionary.class] ? ui[@"NSUnderlyingError"] : nil;
		if (under && under[@"error_domain"]) {
			[out appendFormat:@" [underlying: %@]", formatNSErrorDict(under, depth + 1)];
		}
	}
	return out;
}

static NSString* bridgeError(NSDictionary* r) {
	if (![r[@"ok"] boolValue]) return flattenLine(r[@"error"] ?: @"CoreSimulatorBridge failed");
	if ([r[@"kr"] intValue]) return [NSString stringWithFormat:@"CoreSimulatorBridge: MIG error %@", r[@"kr"]];
	for (id o in r[@"objects"] ?: @[]) {
		if ([o isKindOfClass:NSDictionary.class] && o[@"error_domain"])
			return formatNSErrorDict(o, 0);
		if ([o isKindOfClass:NSDictionary.class] && o[@"undecodable"] && o[@"bytes"] && [(NSDictionary*)o count] == 2)
			return [NSString stringWithFormat:@"CoreSimulatorBridge undecodable reply (%@ bytes): %@", o[@"bytes"], flattenLine(o[@"undecodable"])];
	}
	return nil;
}
static NSDictionary* bridgeFail(NSDictionary* r) {
	NSMutableDictionary* f = [@{ @"ok": @NO, @"error": bridgeError(r) ?: @"?" } mutableCopy];
	for (id o in r[@"objects"] ?: @[]) {
		if ([o isKindOfClass:NSDictionary.class] && o[@"error_domain"]) {
			f[@"nserror"] = o;
			break;
		}
	}
	return f;
}

// an app's properties as the Bridge gives them (propertiesOfApplication / installedApps: URLs as strings), plus the
// paths x86Sim's callers read (Path, DataContainer, GroupContainers as paths) and Apple's own dictionary ("apple")
static NSString* filePath(id u) {
	if (![u isKindOfClass:NSString.class]) return nil;
	NSURL* url = [NSURL URLWithString:u];
	return url.isFileURL ? [url.path stringByStandardizingPath] : u;
}
static NSDictionary* bridgeApp(NSDictionary* a) {
	NSMutableDictionary* m = [a mutableCopy];
	if (a[@"DataContainer"]) m[@"DataContainer"] = filePath(a[@"DataContainer"]);
	if ([a[@"GroupContainers"] isKindOfClass:NSDictionary.class]) {
		NSMutableDictionary* g = [NSMutableDictionary dictionary];
		for (id k in a[@"GroupContainers"]) g[k] = filePath(a[@"GroupContainers"][k]) ?: a[@"GroupContainers"][k];
		m[@"GroupContainers"] = g;
	}
	if (!m[@"Path"] && a[@"Bundle"]) m[@"Path"] = filePath(a[@"Bundle"]);
	m[@"apple"] = a;
	return m;
}

static NSDictionary* bridgeContainer(NSString* bid) {
	NSDictionary* r = bridgeCall(@{ @"routine": @"app_info", @"strings": @[ bid ?: @"" ] });
	if (bridgeError(r)) return bridgeFail(r);
	NSDictionary* a = [r[@"objects"] firstObject];
	if (![a isKindOfClass:NSDictionary.class] || !a.count) return @{ @"ok": @NO, @"error": [NSString stringWithFormat:@"no app %@ installed", bid] };
	return @{ @"ok": @YES, @"app": bridgeApp(a) };
}

static NSDictionary* bridgeListApps(void) {
	NSDictionary* r = bridgeCall(@{ @"routine": @"list_apps" });
	if (bridgeError(r)) return bridgeFail(r);
	NSDictionary* all = [r[@"objects"] firstObject];
	NSMutableDictionary* out = [NSMutableDictionary dictionary];
	if ([all isKindOfClass:NSDictionary.class]) for (id k in all) out[k] = bridgeApp(all[k]);
	return @{ @"ok": @YES, @"apps": out };
}

static BOOL bridgeRunning(NSString* bid) {
	if (![bid isKindOfClass:NSString.class] || !bid.length) return NO;
	dlopen("/System/Library/PrivateFrameworks/RunningBoardServices.framework/RunningBoardServices", RTLD_NOW);
	id pred = MSG(id, id, SEL, id)(NSClassFromString(@"RBSProcessPredicate"), sel_getUid("predicateMatchingBundleIdentifier:"), bid);
	NSError* err = nil;
	return pred && MSG(id, id, SEL, id, NSError* __autoreleasing*)(NSClassFromString(@"RBSProcessHandle"), sel_getUid("handleForPredicate:error:"), pred, &err) != nil;
}

// simctl terminate: terminate_app. The answer waits until RunningBoard no longer has the process (up to 15 s), so a
// launch right after it starts a new one.
// FrontBoard's terminate completion can wedge CoreSimulatorBridge's terminate handler (always on visionOS, and on iOS
// when a foreground launch timed out into a FrontBoard-suspended state), leaving every subsequent Bridge call
// unanswered. Terminate through RunningBoardServices directly (what CoreSimulatorBridge's FrontBoard call ends in).
static NSDictionary* rbsNotFoundError(NSString* bid) {
	return @{ @"ok": @NO, @"error": @"found nothing to terminate",
		@"nserror": @{ @"error_domain": NSPOSIXErrorDomain, @"error_code": @3,
			@"description": [NSString stringWithFormat:@"The request to terminate \"%@\" failed. found nothing to terminate", bid ?: @""],
			@"userInfo": @{ @"NSLocalizedFailureReason": @"found nothing to terminate" } } };
}
static NSDictionary* rbsTerminateApp(NSString* bid) {
	if (!bridgeRunning(bid)) return rbsNotFoundError(bid);
	id pred = MSG(id, id, SEL, id)(NSClassFromString(@"RBSProcessPredicate"), sel_getUid("predicateMatchingBundleIdentifier:"), bid);
	id ctx = MSG(id, id, SEL, id)(MSG(id, id, SEL)(NSClassFromString(@"RBSTerminateContext"), sel_getUid("alloc")),
		sel_getUid("initWithExplanation:"), @"Termination requested by simulator host");
	MSG(void, id, SEL, long)(ctx, sel_getUid("setReportType:"), 0);
	MSG(void, id, SEL, long)(ctx, sel_getUid("setMaximumTerminationResistance:"), 40);
	id req = MSG(id, id, SEL, id, id)(MSG(id, id, SEL)(NSClassFromString(@"RBSTerminateRequest"), sel_getUid("alloc")),
		sel_getUid("initWithPredicate:context:"), pred, ctx);
	NSError* err = nil;
	BOOL ok = req && MSG(BOOL, id, SEL, NSError* __autoreleasing*)(req, sel_getUid("execute:"), &err);
	if (ok) return @{ @"ok": @YES };
	// If the process exited between bridgeRunning() and execute:, preserve simctl's POSIX ESRCH (exit 3) contract.
	if (!bridgeRunning(bid)) return rbsNotFoundError(bid);
	NSMutableDictionary* fail = [@{ @"ok": @NO, @"error": err.description ?: @"RBSTerminateRequest failed" } mutableCopy];
	if (err) fail[@"nserror"] = jsonable(err);
	return fail;
}
static NSDictionary* bridgeTerminate(NSString* bid) {
	// Always terminate via RunningBoardServices directly on every platform (matching bridgeLaunch):
	// CoreSimulatorBridge's terminate_app can wedge inside FrontBoard's terminate completion handler on iOS too,
	// leaving every subsequent Bridge call (such as ui content_size) unanswered (issue #89).
	NSDictionary* v = rbsTerminateApp(bid);
	if (![v[@"ok"] boolValue]) return v;
	for (int i = 0; i < 750 && bridgeRunning(bid); i++) usleep(20000);
	return @{ @"ok": @YES };
}

// simctl launch: launch_app with SimDevice's options (arguments, environment, stdout / stderr paths in the device,
// wait_for_debugger, terminate_running_process); the reply's int is the pid
static NSDictionary* bridgeLaunch(NSDictionary* q) {
	NSString* bid = q[@"bundle"];
	NSMutableDictionary* o = [NSMutableDictionary dictionary];
	o[@"arguments"] = q[@"args"] ?: @[];
	o[@"environment"] = q[@"env"] ?: @{};
	if (q[@"stdout"]) o[@"stdout"] = devPath(q[@"stdout"]);
	if (q[@"stderr"]) o[@"stderr"] = devPath(q[@"stderr"]);
	BOOL waits = [q[@"waitForDebugger"] boolValue];
	if (waits) o[@"wait_for_debugger"] = @YES;
	// x86Sim: in the background (FrontBoard's activate-suspended launch): Xcode 27.2 starts a UI-test runner that way,
	// its scene created inactive and never shown (PineBoard: "[Create Inactive]", running-active-NotVisible), so the
	// app under test coming forward never snapshots it (tvOS's snapshot of a foreground scene fails, logged by the app)
	if ([q[@"suspended"] boolValue]) o[@"activate_suspended"] = @YES;
	// x86Sim: a URL the app is launched with (FrontBoard's PayloadURL, the Bridge's payload_url: an NSURL), as Xcode
	// launches the app for XCUIApplication.open(_:) (x86sim test's IDE session). Opened after a launch instead
	// (open_url), tvOS asks first ("Open in ...?") and the app gets nothing until someone answers
	if ([q[@"url"] isKindOfClass:NSString.class]) {
		NSURL* u = [NSURL URLWithString:q[@"url"]];
		if (!u) return @{ @"ok": @NO, @"error": [NSString stringWithFormat:@"not a URL: %@", q[@"url"]] };
		o[@"payload_url"] = u;
	}
	// Terminate any running copy through RunningBoard directly before calling launch_app (rather than passing
	// terminate_running_process to CoreSimulatorBridge, which can wedge inside FrontBoard's terminate completion
	// handler on both visionOS and suspended iOS apps and block every subsequent openurl request).
	if ([q[@"terminate"] boolValue] && bridgeRunning(bid)) {
		rbsTerminateApp(bid);
		for (int i = 0; i < 500 && bridgeRunning(bid); i++) usleep(20000);
	}
	// Cap launch_app receive at 18 s (worst-case 2 s send + 18 s rcv + 10 s terminate = 30 s < simctl.rs's 50 s
	// client timeout) so openurl always returns a structured error on stall instead of leaving the host hanging.
	NSDictionary* r = bridgeCall(@{ @"routine": @"launch_app", @"strings": @[ bid ?: @"" ], @"object": o, @"timeout": @(waits ? 5 : 18) });
	if (waits && ![r[@"ok"] boolValue]) return @{ @"ok": @YES, @"pid": @(-1), @"waiting": @YES };
	if (bridgeError(r)) return bridgeFail(r);
	return @{ @"ok": @YES, @"pid": [r[@"ints"] firstObject] ?: @(-1) };
}

// simctl push, as -[SimDevice sendPushNotificationForBundleID:jsonPayload:error:]: a payload with aps.content-available
// first launches the app suspended (activate_suspended), then send_push_notification {BundleID, Payload: the payload dictionary}
static NSDictionary* bridgePush(NSString* bid, NSDictionary* payload) {
	NSDictionary* aps = [payload isKindOfClass:NSDictionary.class] ? payload[@"aps"] : nil;
	if ([aps isKindOfClass:NSDictionary.class] && [aps[@"content-available"] isKindOfClass:NSNumber.class] && [aps[@"content-available"] boolValue])
		bridgeCall(@{ @"routine": @"launch_app", @"strings": @[ bid ?: @"" ], @"object": @{ @"activate_suspended": @YES }, @"timeout": @8 });
	NSDictionary* r = bridgeCall(@{ @"routine": @"send_push_notification", @"object": @{ @"BundleID": bid ?: @"", @"Payload": payload ?: @{} }, @"timeout": @18 });
	return bridgeError(r) ? bridgeFail(r) : @{ @"ok": @YES };
}

// install / uninstall / open: structured JSON requests (cmd "install" / "uninstall", issue #91) plus the legacy
// log-line handlers core apps.rs (backward compatibility with older clients) and simtouch wait for.
static NSDictionary* bridgeInstallReq(NSString* path) {
	if (![path isKindOfClass:NSString.class] || !path.length)
		return @{ @"ok": @NO, @"error": @"install: missing path" };
	NSString* full = devPath(path);
	NSString* bid = [[NSBundle bundleWithPath:full] bundleIdentifier];
	// 55 s receive (worst-case 2 s send + 55 s rcv = 57 s < apps.rs's 120 s install timeout).
	NSDictionary* r = bridgeCall(@{ @"routine": @"install_app", @"strings": @[ full ], @"object": @{}, @"timeout": @55 });
	if (bridgeError(r)) return bridgeFail(r);
	return @{ @"ok": @YES, @"bundle_id": bid ?: @"?" };
}
static NSDictionary* bridgeUninstallReq(NSString* bid) {
	if (![bid isKindOfClass:NSString.class] || !bid.length)
		return @{ @"ok": @NO, @"error": @"uninstall: missing bundle identifier" };
	// Terminate any running copy via RunningBoard directly before uninstall_app so CoreSimulatorBridge
	// cannot wedge inside FrontBoard's terminate completion handler (same mechanism as bridgeLaunch, issues #89, #91).
	if (bridgeRunning(bid)) {
		rbsTerminateApp(bid);
		for (int i = 0; i < 250 && bridgeRunning(bid); i++) usleep(20000);
	}
	// 25 s receive (worst-case 2 s send + 25 s rcv = 27 s < apps.rs's 60 s uninstall timeout).
	NSDictionary* r = bridgeCall(@{ @"routine": @"uninstall_app", @"strings": @[ bid ], @"object": @{}, @"timeout": @25 });
	if (bridgeError(r)) return bridgeFail(r);
	return @{ @"ok": @YES };
}
static void bridgeInstall(NSString* path) {
	NSDictionary* r = bridgeInstallReq(path);
	NSString* full = ([path isKindOfClass:NSString.class] && path.length) ? devPath(path) : @"";
	NSString* bid = [r[@"bundle_id"] isKindOfClass:NSString.class] ? r[@"bundle_id"] : (full.length ? [[NSBundle bundleWithPath:full] bundleIdentifier] : nil);
	NSString* e = [r[@"ok"] boolValue] ? nil : (r[@"error"] ?: @"CoreSimulatorBridge failed");
	fprintf(logf_, "install %s (%s): %s\n", full.UTF8String, bid.UTF8String ?: "?", e ? [@"failed " stringByAppendingString:flattenLine(e)].UTF8String : "ok");
	fflush(logf_);
}
static void bridgeUninstall(NSString* bid) {
	NSString* b = bid ?: @"";
	NSDictionary* r = bridgeUninstallReq(b);
	NSString* e = [r[@"ok"] boolValue] ? nil : (r[@"error"] ?: @"CoreSimulatorBridge failed");
	fprintf(logf_, "uninstall %s: %s %s\n", b.UTF8String, e ? "failed" : "ok", e ? flattenLine(e).UTF8String : "");
	fflush(logf_);
}
static void bridgeOpenURL(NSString* u) {
	NSDictionary* r = bridgeCall(@{ @"routine": @"open_url", @"strings": @[ u ], @"timeout": @15 });
	NSString* e = bridgeError(r);
	fprintf(logf_, "openurl %s: %s\n", u.UTF8String, e ? [@"error " stringByAppendingString:e].UTF8String : "ok");
	fflush(logf_);
}
