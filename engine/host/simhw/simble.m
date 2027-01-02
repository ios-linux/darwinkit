// Wave S Virtual Hardware Suite (simble): virtual CoreBluetooth GATT profile reader &
// characteristic value responder reading $X86SIM_SIMHW_DIR/ble.json.
#import <Foundation/Foundation.h>
#include "simhw_proto.h"
#include <sys/stat.h>

static NSString* g_ble_dir;
static NSDictionary* g_ble_profile;
static struct timespec g_ble_mtime;

static NSString* ble_root(void) {
	if (g_ble_dir.length) return g_ble_dir;
	const char* env = getenv(SIMHW_ENV_DIR);
	g_ble_dir = (env && env[0]) ? [NSString stringWithUTF8String:env] : @SIMHW_DEFAULT_DIR;
	return g_ble_dir;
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

__attribute__((visibility("default")))
void simble_start(const char* simhw_dir_override) {
	if (simhw_dir_override && simhw_dir_override[0]) {
		g_ble_dir = [NSString stringWithUTF8String:simhw_dir_override];
	}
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
				if ([c[@"value_hex"] isKindOfClass:NSString.class]) {
					return decode_hex_string(c[@"value_hex"]);
				}
				if ([c[@"value_utf8"] isKindOfClass:NSString.class]) {
					return [c[@"value_utf8"] dataUsingEncoding:NSUTF8StringEncoding];
				}
				return [NSData data];
			}
		}
	}
	return nil;
}
