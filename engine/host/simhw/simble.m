// Wave S Virtual Hardware Suite (simble): virtual CoreBluetooth GATT profile reader &
// runtime hooks (CBCentralManager & CBPeripheral proxy) reading $X86SIM_SIMHW_DIR/ble.json.
#import <Foundation/Foundation.h>
#import <objc/message.h>
#import <objc/runtime.h>
#include "simhw_proto.h"
#include <sys/stat.h>

static NSString* g_ble_dir;
static NSDictionary* g_ble_profile;
static struct timespec g_ble_mtime;
static NSMutableDictionary<NSString*, id>* g_virtual_peripherals;

static NSString* ble_root(void) {
	@synchronized([NSProcessInfo class]) {
		if (!g_ble_dir.length) {
			const char* env = getenv(SIMHW_ENV_DIR);
			g_ble_dir = (env && env[0]) ? [NSString stringWithUTF8String:env] : @SIMHW_DEFAULT_DIR;
		}
		return [g_ble_dir copy];
	}
}

static int hex_nibble(char c) {
	if (c >= '0' && c <= '9') return c - '0';
	if (c >= 'a' && c <= 'f') return c - 'a' + 10;
	if (c >= 'A' && c <= 'F') return c - 'A' + 10;
	return -1;
}

static NSData* decode_hex_string(NSString* hex) {
	if (![hex isKindOfClass:NSString.class] || (hex.length & 1u) != 0) return nil;
	const char* s = hex.UTF8String;
	size_t n = strlen(s);
	NSMutableData* out = [NSMutableData dataWithCapacity:n / 2];
	for (size_t i = 0; i < n; i += 2) {
		int hi = hex_nibble(s[i]);
		int lo = hex_nibble(s[i + 1]);
		if (hi < 0 || lo < 0) return nil;
		uint8_t byte = (uint8_t)((hi << 4) | lo);
		[out appendBytes:&byte length:1];
	}
	return out;
}

static id make_cbuuid(NSString* s) {
	Class cls = NSClassFromString(@"CBUUID");
	SEL sel = NSSelectorFromString(@"UUIDWithString:");
	if (cls && [cls respondsToSelector:sel] && s.length) {
		@try {
			return ((id (*)(id, SEL, id))objc_msgSend)(cls, sel, s);
		} @catch (NSException* e) {
			(void)e;
		}
	}
	return s;
}

static NSString* uuid_string_of(id u) {
	if (!u) return @"";
	if ([u isKindOfClass:NSString.class]) return (NSString*)u;
	SEL sel = NSSelectorFromString(@"UUIDString");
	if ([u respondsToSelector:sel]) {
		return ((id (*)(id, SEL))objc_msgSend)(u, sel) ?: @"";
	}
	return [u description] ?: @"";
}

// ---- Virtual CBCharacteristic / CBService / CBPeripheral proxies ----

@interface X86SimCBCharacteristic : NSObject
@property (strong) id UUID;
@property (copy) NSString* uuidString;
@property (weak) id service;
@property (strong) NSData* value;
@property (assign) NSUInteger properties;
@property (assign) BOOL isNotifying;
@property (assign) uint64_t notifyIntervalMs;
@property (strong) dispatch_source_t notifyTimer;
@end

@implementation X86SimCBCharacteristic
- (void)dealloc {
	if (self.notifyTimer) {
		dispatch_source_cancel(self.notifyTimer);
		self.notifyTimer = nil;
	}
}
@end

@interface X86SimCBService : NSObject
@property (strong) id UUID;
@property (copy) NSString* uuidString;
@property (weak) id peripheral;
@property (assign) BOOL isPrimary;
@property (strong) NSArray<X86SimCBCharacteristic*>* characteristics;
@end

@implementation X86SimCBService
@end

@interface X86SimCBPeripheral : NSObject
@property (strong) NSUUID* identifier;
@property (copy) NSString* rawId;
@property (copy) NSString* name;
@property (assign) NSInteger state; // 0=disconnected, 1=connecting, 2=connected
@property (assign) NSInteger rssi;
@property (weak) id delegate;
@property (strong) NSArray<X86SimCBService*>* services;
@property (strong) NSArray* advertisedServiceUUIDs;
@end

@implementation X86SimCBPeripheral
- (void)discoverServices:(NSArray*)serviceUUIDs {
	(void)serviceUUIDs;
	id del = self.delegate;
	SEL sel = NSSelectorFromString(@"peripheral:didDiscoverServices:");
	if (del && [del respondsToSelector:sel]) {
		dispatch_async(dispatch_get_main_queue(), ^{
			((void (*)(id, SEL, id, id))objc_msgSend)(del, sel, self, nil);
		});
	}
}

- (void)discoverCharacteristics:(NSArray*)characteristicUUIDs forService:(X86SimCBService*)service {
	(void)characteristicUUIDs;
	id del = self.delegate;
	SEL sel = NSSelectorFromString(@"peripheral:didDiscoverCharacteristicsForService:error:");
	if (del && [del respondsToSelector:sel]) {
		dispatch_async(dispatch_get_main_queue(), ^{
			((void (*)(id, SEL, id, id, id))objc_msgSend)(del, sel, self, service, nil);
		});
	}
}

- (void)readValueForCharacteristic:(X86SimCBCharacteristic*)ch {
	id del = self.delegate;
	SEL sel = NSSelectorFromString(@"peripheral:didUpdateValueForCharacteristic:error:");
	if (del && [del respondsToSelector:sel]) {
		dispatch_async(dispatch_get_main_queue(), ^{
			((void (*)(id, SEL, id, id, id))objc_msgSend)(del, sel, self, ch, nil);
		});
	}
}

- (void)writeValue:(NSData*)data forCharacteristic:(X86SimCBCharacteristic*)ch type:(NSInteger)type {
	if ([ch isKindOfClass:X86SimCBCharacteristic.class]) {
		ch.value = [data copy];
	}
	if (type == 0) { // CBCharacteristicWriteWithResponse
		id del = self.delegate;
		SEL sel = NSSelectorFromString(@"peripheral:didWriteValueForCharacteristic:error:");
		if (del && [del respondsToSelector:sel]) {
			dispatch_async(dispatch_get_main_queue(), ^{
				((void (*)(id, SEL, id, id, id))objc_msgSend)(del, sel, self, ch, nil);
			});
		}
	}
}

- (void)setNotifyValue:(BOOL)enabled forCharacteristic:(X86SimCBCharacteristic*)ch {
	if (![ch isKindOfClass:X86SimCBCharacteristic.class]) return;
	ch.isNotifying = enabled;
	if (ch.notifyTimer) {
		dispatch_source_cancel(ch.notifyTimer);
		ch.notifyTimer = nil;
	}
	id del = self.delegate;
	SEL stateSel = NSSelectorFromString(@"peripheral:didUpdateNotificationStateForCharacteristic:error:");
	if (del && [del respondsToSelector:stateSel]) {
		dispatch_async(dispatch_get_main_queue(), ^{
			((void (*)(id, SEL, id, id, id))objc_msgSend)(del, stateSel, self, ch, nil);
		});
	}
	if (enabled && ch.notifyIntervalMs >= 10) {
		dispatch_source_t t = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, dispatch_get_main_queue());
		uint64_t ns = ch.notifyIntervalMs * NSEC_PER_MSEC;
		dispatch_source_set_timer(t, dispatch_time(DISPATCH_TIME_NOW, (int64_t)ns), ns, ns / 10);
		__weak X86SimCBPeripheral* weakP = self;
		__weak X86SimCBCharacteristic* weakC = ch;
		dispatch_source_set_event_handler(t, ^{
			X86SimCBPeripheral* sp = weakP;
			X86SimCBCharacteristic* sc = weakC;
			if (!sp || !sc || !sc.isNotifying) return;
			id d = sp.delegate;
			SEL valSel = NSSelectorFromString(@"peripheral:didUpdateValueForCharacteristic:error:");
			if (d && [d respondsToSelector:valSel]) {
				((void (*)(id, SEL, id, id, id))objc_msgSend)(d, valSel, sp, sc, nil);
			}
		});
		ch.notifyTimer = t;
		dispatch_resume(t);
	}
}
@end

static NSUInteger parse_cb_properties(NSArray* props) {
	NSUInteger mask = 0;
	if (![props isKindOfClass:NSArray.class]) return 0x02; // Read
	for (NSString* p in props) {
		if (![p isKindOfClass:NSString.class]) continue;
		if ([p isEqualToString:@"broadcast"]) mask |= 0x01;
		else if ([p isEqualToString:@"read"]) mask |= 0x02;
		else if ([p isEqualToString:@"writeWithoutResponse"]) mask |= 0x04;
		else if ([p isEqualToString:@"write"]) mask |= 0x08;
		else if ([p isEqualToString:@"notify"]) mask |= 0x10;
		else if ([p isEqualToString:@"indicate"]) mask |= 0x20;
		else if ([p isEqualToString:@"authenticatedSignedWrites"]) mask |= 0x40;
	}
	return mask;
}

static NSArray<X86SimCBPeripheral*>* build_virtual_peripherals(NSDictionary* prof) {
	if (!prof || ![prof[@"enabled"] boolValue]) return @[];
	NSArray* list = [prof[@"peripherals"] isKindOfClass:NSArray.class] ? prof[@"peripherals"] : nil;
	if (!list.count) return @[];
	NSMutableArray* out = [NSMutableArray arrayWithCapacity:list.count];
	@synchronized([X86SimCBPeripheral class]) {
		if (!g_virtual_peripherals) g_virtual_peripherals = [NSMutableDictionary dictionary];
		for (NSDictionary* p in list) {
			if (![p isKindOfClass:NSDictionary.class]) continue;
			NSString* rawId = [p[@"id"] isKindOfClass:NSString.class] ? p[@"id"] : @"simble-0";
			X86SimCBPeripheral* periph = g_virtual_peripherals[rawId];
			if (!periph) {
				periph = [X86SimCBPeripheral new];
				periph.rawId = rawId;
				periph.identifier = [[NSUUID alloc] initWithUUIDString:rawId] ?: [NSUUID UUID];
				g_virtual_peripherals[rawId] = periph;
			}
			periph.name = [p[@"name"] isKindOfClass:NSString.class] ? p[@"name"] : @"SimBLE";
			periph.rssi = [p[@"rssi"] isKindOfClass:NSNumber.class] ? [p[@"rssi"] integerValue] : -55;
			NSMutableArray* adv = [NSMutableArray array];
			if ([p[@"advertised_services"] isKindOfClass:NSArray.class]) {
				for (NSString* u in p[@"advertised_services"]) {
					if ([u isKindOfClass:NSString.class]) [adv addObject:make_cbuuid(u)];
				}
			}
			periph.advertisedServiceUUIDs = adv;
			NSMutableArray* svcs = [NSMutableArray array];
			if ([p[@"services"] isKindOfClass:NSArray.class]) {
				for (NSDictionary* s in p[@"services"]) {
					if (![s isKindOfClass:NSDictionary.class]) continue;
					X86SimCBService* svc = [X86SimCBService new];
					svc.uuidString = [s[@"uuid"] isKindOfClass:NSString.class] ? s[@"uuid"] : @"";
					svc.UUID = make_cbuuid(svc.uuidString);
					svc.peripheral = periph;
					svc.isPrimary = s[@"primary"] ? [s[@"primary"] boolValue] : YES;
					NSMutableArray* chs = [NSMutableArray array];
					if ([s[@"characteristics"] isKindOfClass:NSArray.class]) {
						for (NSDictionary* c in s[@"characteristics"]) {
							if (![c isKindOfClass:NSDictionary.class]) continue;
							X86SimCBCharacteristic* ch = [X86SimCBCharacteristic new];
							ch.uuidString = [c[@"uuid"] isKindOfClass:NSString.class] ? c[@"uuid"] : @"";
							ch.UUID = make_cbuuid(ch.uuidString);
							ch.service = svc;
							ch.properties = parse_cb_properties(c[@"properties"]);
							if ([c[@"value_hex"] isKindOfClass:NSString.class]) {
								ch.value = decode_hex_string(c[@"value_hex"]);
							} else if ([c[@"value_utf8"] isKindOfClass:NSString.class]) {
								ch.value = [c[@"value_utf8"] dataUsingEncoding:NSUTF8StringEncoding];
							} else {
								ch.value = [NSData data];
							}
							if ([c[@"notify_interval_ms"] isKindOfClass:NSNumber.class]) {
								ch.notifyIntervalMs = [c[@"notify_interval_ms"] unsignedLongLongValue];
							}
							[chs addObject:ch];
						}
					}
					svc.characteristics = chs;
					[svcs addObject:svc];
				}
			}
			periph.services = svcs;
			[out addObject:periph];
		}
	}
	return out;
}

__attribute__((visibility("default")))
NSDictionary* simble_load_profile(void) {
	NSString* path = [ble_root() stringByAppendingPathComponent:@SIMHW_FILE_BLE_JSON];
	@synchronized([NSProcessInfo class]) {
		struct stat st;
		if (stat(path.fileSystemRepresentation, &st) != 0) {
			g_ble_profile = nil;
			memset(&g_ble_mtime, 0, sizeof(g_ble_mtime));
			return nil;
		}
		if (g_ble_profile &&
		    st.st_mtimespec.tv_sec == g_ble_mtime.tv_sec &&
		    st.st_mtimespec.tv_nsec == g_ble_mtime.tv_nsec) {
			return g_ble_profile;
		}
		g_ble_mtime = st.st_mtimespec;
		NSData* d = [NSData dataWithContentsOfFile:path];
		id o = d.length ? [NSJSONSerialization JSONObjectWithData:d options:0 error:nil] : nil;
		g_ble_profile = [o isKindOfClass:NSDictionary.class] ? o : nil;
		return g_ble_profile;
	}
}

__attribute__((visibility("default")))
NSData* simble_read_characteristic(NSString* peripheralId, NSString* serviceUuid, NSString* charUuid) {
	NSDictionary* prof = simble_load_profile();
	if (!prof || ![prof[@"enabled"] boolValue]) return nil;
	NSArray* peripherals = [prof[@"peripherals"] isKindOfClass:NSArray.class] ? prof[@"peripherals"] : nil;
	for (NSDictionary* p in peripherals) {
		if (![p isKindOfClass:NSDictionary.class]) continue;
		if (peripheralId.length && ![p[@"id"] isEqualToString:peripheralId]) continue;
		NSArray* services = [p[@"services"] isKindOfClass:NSArray.class] ? p[@"services"] : nil;
		for (NSDictionary* s in services) {
			if (![s isKindOfClass:NSDictionary.class]) continue;
			if (serviceUuid.length && [s[@"uuid"] caseInsensitiveCompare:serviceUuid] != NSOrderedSame) continue;
			NSArray* chars = [s[@"characteristics"] isKindOfClass:NSArray.class] ? s[@"characteristics"] : nil;
			for (NSDictionary* c in chars) {
				if (![c isKindOfClass:NSDictionary.class]) continue;
				if ([c[@"uuid"] caseInsensitiveCompare:charUuid] != NSOrderedSame) continue;
				if ([c[@"value_hex"] isKindOfClass:NSString.class]) return decode_hex_string(c[@"value_hex"]);
				if ([c[@"value_utf8"] isKindOfClass:NSString.class]) return [c[@"value_utf8"] dataUsingEncoding:NSUTF8StringEncoding];
				return [NSData data];
			}
		}
	}
	return nil;
}

static void install_corebluetooth_hooks(void) {
	static NSMutableSet<NSValue*>* hooked;
	@synchronized([X86SimCBPeripheral class]) {
		if (!hooked) hooked = [NSMutableSet set];
		Class cmCls = NSClassFromString(@"CBCentralManager");
		if (!cmCls) return;

		Method mState = class_getInstanceMethod(cmCls, NSSelectorFromString(@"state"));
		if (mState && ![hooked containsObject:[NSValue valueWithPointer:mState]]) {
			[hooked addObject:[NSValue valueWithPointer:mState]];
			NSInteger (*orig)(id, SEL) = (NSInteger (*)(id, SEL))method_getImplementation(mState);
			method_setImplementation(mState, imp_implementationWithBlock(^NSInteger(id self) {
				NSDictionary* prof = simble_load_profile();
				if (prof && [prof[@"enabled"] boolValue]) return 5; // CBManagerStatePoweredOn
				return orig ? orig(self, NSSelectorFromString(@"state")) : 0;
			}));
		}

		Method mScan = class_getInstanceMethod(cmCls, NSSelectorFromString(@"scanForPeripheralsWithServices:options:"));
		if (mScan && ![hooked containsObject:[NSValue valueWithPointer:mScan]]) {
			[hooked addObject:[NSValue valueWithPointer:mScan]];
			void (*orig)(id, SEL, id, id) = (void (*)(id, SEL, id, id))method_getImplementation(mScan);
			method_setImplementation(mScan, imp_implementationWithBlock(^(id self, NSArray* filterUUIDs, NSDictionary* opts) {
				NSDictionary* prof = simble_load_profile();
				NSArray<X86SimCBPeripheral*>* peripherals = build_virtual_peripherals(prof);
				if (peripherals.count) {
					id del = [self respondsToSelector:NSSelectorFromString(@"delegate")]
						? ((id (*)(id, SEL))objc_msgSend)(self, NSSelectorFromString(@"delegate")) : nil;
					SEL discSel = NSSelectorFromString(@"centralManager:didDiscoverPeripheral:advertisementData:RSSI:");
					if (del && [del respondsToSelector:discSel]) {
						NSMutableSet* filterSet = nil;
						if (filterUUIDs.count) {
							filterSet = [NSMutableSet set];
							for (id fu in filterUUIDs) [filterSet addObject:uuid_string_of(fu).uppercaseString];
						}
						for (X86SimCBPeripheral* p in peripherals) {
							if (filterSet) {
								BOOL matched = NO;
								for (id au in p.advertisedServiceUUIDs) {
									if ([filterSet containsObject:uuid_string_of(au).uppercaseString]) { matched = YES; break; }
								}
								if (!matched) continue;
							}
							NSDictionary* adv = @{
								@"kCBAdvDataLocalName": p.name ?: @"SimBLE",
								@"kCBAdvDataIsConnectable": @YES,
								@"kCBAdvDataServiceUUIDs": p.advertisedServiceUUIDs ?: @[],
							};
							NSNumber* rssi = @(p.rssi);
							dispatch_async(dispatch_get_main_queue(), ^{
								((void (*)(id, SEL, id, id, id, id))objc_msgSend)(del, discSel, self, p, adv, rssi);
							});
						}
					}
					return;
				}
				if (orig) orig(self, NSSelectorFromString(@"scanForPeripheralsWithServices:options:"), filterUUIDs, opts);
			}));
		}

		Method mConn = class_getInstanceMethod(cmCls, NSSelectorFromString(@"connectPeripheral:options:"));
		if (mConn && ![hooked containsObject:[NSValue valueWithPointer:mConn]]) {
			[hooked addObject:[NSValue valueWithPointer:mConn]];
			void (*orig)(id, SEL, id, id) = (void (*)(id, SEL, id, id))method_getImplementation(mConn);
			method_setImplementation(mConn, imp_implementationWithBlock(^(id self, id periph, NSDictionary* opts) {
				if ([periph isKindOfClass:X86SimCBPeripheral.class]) {
					X86SimCBPeripheral* vp = (X86SimCBPeripheral*)periph;
					vp.state = 2; // CBPeripheralStateConnected
					id del = [self respondsToSelector:NSSelectorFromString(@"delegate")]
						? ((id (*)(id, SEL))objc_msgSend)(self, NSSelectorFromString(@"delegate")) : nil;
					SEL connSel = NSSelectorFromString(@"centralManager:didConnectPeripheral:");
					if (del && [del respondsToSelector:connSel]) {
						dispatch_async(dispatch_get_main_queue(), ^{
							((void (*)(id, SEL, id, id))objc_msgSend)(del, connSel, self, vp);
						});
					}
					return;
				}
				if (orig) orig(self, NSSelectorFromString(@"connectPeripheral:options:"), periph, opts);
			}));
		}

		Method mDisconn = class_getInstanceMethod(cmCls, NSSelectorFromString(@"cancelPeripheralConnection:"));
		if (mDisconn && ![hooked containsObject:[NSValue valueWithPointer:mDisconn]]) {
			[hooked addObject:[NSValue valueWithPointer:mDisconn]];
			void (*orig)(id, SEL, id) = (void (*)(id, SEL, id))method_getImplementation(mDisconn);
			method_setImplementation(mDisconn, imp_implementationWithBlock(^(id self, id periph) {
				if ([periph isKindOfClass:X86SimCBPeripheral.class]) {
					X86SimCBPeripheral* vp = (X86SimCBPeripheral*)periph;
					vp.state = 0; // CBPeripheralStateDisconnected
					id del = [self respondsToSelector:NSSelectorFromString(@"delegate")]
						? ((id (*)(id, SEL))objc_msgSend)(self, NSSelectorFromString(@"delegate")) : nil;
					SEL disSel = NSSelectorFromString(@"centralManager:didDisconnectPeripheral:error:");
					if (del && [del respondsToSelector:disSel]) {
						dispatch_async(dispatch_get_main_queue(), ^{
							((void (*)(id, SEL, id, id, id))objc_msgSend)(del, disSel, self, vp, nil);
						});
					}
					return;
				}
				if (orig) orig(self, NSSelectorFromString(@"cancelPeripheralConnection:"), periph);
			}));
		}
	}
}

__attribute__((visibility("default")))
void simble_install_hooks(void) {
	install_corebluetooth_hooks();
}

__attribute__((visibility("default")))
void simble_start(const char* simhw_dir_override) {
	if (simhw_dir_override && simhw_dir_override[0]) {
		NSString* dir = [NSString stringWithUTF8String:simhw_dir_override];
		@synchronized([NSProcessInfo class]) {
			g_ble_dir = [dir copy];
		}
	}
	install_corebluetooth_hooks();
}
