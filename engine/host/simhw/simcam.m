// Wave S Virtual Hardware Suite (simcam): virtual camera frame generator & asset loader
// reading $X86SIM_SIMHW_DIR/cam.json (supports BGRA8, NV12, testpattern, PNG, QR code PNG).
#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <ImageIO/ImageIO.h>
#include "simhw_jws.h"
#include "simhw_proto.h"
#include <stdatomic.h>
#include <sys/stat.h>

static NSString* g_cam_dir;
static NSDictionary* g_cam_cfg;
static struct timespec g_cam_mtime;
static NSData* g_cached_png_bgra;
static uint32_t g_cached_w, g_cached_h;
static atomic_uint_fast64_t g_frame_seq;

static NSString* cam_root(void) {
	if (g_cam_dir.length) return g_cam_dir;
	const char* env = getenv(SIMHW_ENV_DIR);
	g_cam_dir = (env && env[0]) ? [NSString stringWithUTF8String:env] : @SIMHW_DEFAULT_DIR;
	return g_cam_dir;
}

static NSDictionary* load_cam_config(void) {
	NSString* path = [cam_root() stringByAppendingPathComponent:@SIMHW_FILE_CAM_JSON];
	@synchronized([NSProcessInfo class]) {
		struct stat st;
		if (stat(path.fileSystemRepresentation, &st) != 0) {
			g_cam_cfg = nil;
			g_cached_png_bgra = nil;
			memset(&g_cam_mtime, 0, sizeof(g_cam_mtime));
			return nil;
		}
		if (g_cam_cfg &&
		    st.st_mtimespec.tv_sec == g_cam_mtime.tv_sec &&
		    st.st_mtimespec.tv_nsec == g_cam_mtime.tv_nsec) {
			return g_cam_cfg;
		}
		g_cam_mtime = st.st_mtimespec;
		g_cached_png_bgra = nil;
		NSData* d = [NSData dataWithContentsOfFile:path];
		id o = d.length ? [NSJSONSerialization JSONObjectWithData:d options:0 error:nil] : nil;
		g_cam_cfg = [o isKindOfClass:NSDictionary.class] ? o : nil;
		return g_cam_cfg;
	}
}

static NSData* decode_png_to_bgra(NSString* assetPath, uint32_t width, uint32_t height) {
	NSData* raw = [NSData dataWithContentsOfFile:assetPath];
	if (!raw.length) return nil;
	CGImageSourceRef src = CGImageSourceCreateWithData((__bridge CFDataRef)raw, NULL);
	if (!src) return nil;
	CGImageRef img = CGImageSourceCreateImageAtIndex(src, 0, NULL);
	CFRelease(src);
	if (!img) return nil;

	NSMutableData* out = [NSMutableData dataWithLength:(NSUInteger)width * height * 4u];
	CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
	CGBitmapInfo info = kCGBitmapByteOrder32Little | kCGImageAlphaPremultipliedFirst; // BGRA8
	CGContextRef ctx = CGBitmapContextCreate(out.mutableBytes, width, height, 8, (size_t)width * 4u, cs, info);
	CGColorSpaceRelease(cs);
	if (ctx) {
		CGContextDrawImage(ctx, CGRectMake(0, 0, width, height), img);
		CGContextRelease(ctx);
	} else {
		out = nil;
	}
	CGImageRelease(img);
	return out;
}

__attribute__((visibility("default")))
void simcam_start(const char* simhw_dir_override) {
	if (simhw_dir_override && simhw_dir_override[0]) {
		g_cam_dir = [NSString stringWithUTF8String:simhw_dir_override];
	}
	atomic_store(&g_frame_seq, 0);
}

// Renders one frame into `dst_bgra` (must hold `width * height * 4` bytes).
// Optionally converts to NV12 into `dst_y` / `dst_uv` when non-NULL.
__attribute__((visibility("default")))
bool simcam_render_frame(uint8_t* dst_bgra, uint32_t width, uint32_t height, uint8_t* dst_y, uint8_t* dst_uv) {
	if (!dst_bgra || width == 0 || height == 0) return false;
	NSDictionary* cfg = load_cam_config();
	if (!cfg || ![cfg[@"enabled"] boolValue]) return false;

	NSString* srcKind = [cfg[@"source"] isKindOfClass:NSString.class] ? cfg[@"source"] : @"testpattern";
	NSString* staged = [cfg[@"staged_asset"] isKindOfClass:NSString.class] ? cfg[@"staged_asset"] : nil;
	bool rendered_asset = false;

	if (staged.length && ([srcKind isEqualToString:@"png"] || [srcKind isEqualToString:@"qrcode"])) {
		@synchronized([NSProcessInfo class]) {
			if (!g_cached_png_bgra || g_cached_w != width || g_cached_h != height) {
				NSString* assetPath = [cam_root() stringByAppendingPathComponent:staged];
				g_cached_png_bgra = decode_png_to_bgra(assetPath, width, height);
				g_cached_w = width;
				g_cached_h = height;
			}
			if (g_cached_png_bgra.length == (NSUInteger)width * height * 4u) {
				memcpy(dst_bgra, g_cached_png_bgra.bytes, g_cached_png_bgra.length);
				rendered_asset = true;
			}
		}
	}

	if (!rendered_asset) {
		uint64_t seq = atomic_fetch_add(&g_frame_seq, 1);
		simhw_fill_bgra_testpattern(dst_bgra, width, height, seq);
	}
	if (dst_y && dst_uv) {
		return simhw_bgra_to_nv12(dst_bgra, width, height, dst_y, dst_uv);
	}
	return true;
}
