// Wave S Virtual Hardware Suite (simcam): virtual camera frame synthesizer, media decoder,
// and AVFoundation runtime hooks (AVCaptureDevice, AVCaptureDeviceDiscoverySession,
// AVCaptureVideoDataOutput, AVCaptureSession) reading $X86SIM_SIMHW_DIR/cam.json.
#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <ImageIO/ImageIO.h>
#import <objc/message.h>
#import <objc/runtime.h>
#include "simhw_jws.h"
#include "simhw_proto.h"
#include <dlfcn.h>
#include <fcntl.h>
#include <stdatomic.h>
#include <sys/stat.h>
#include <unistd.h>

static NSString* g_cam_dir;
static NSDictionary* g_cam_cfg;
static struct timespec g_cam_mtime;
static NSData* g_cached_png_bgra;
static uint32_t g_cached_w, g_cached_h;
static int g_raw_feed_fd = -1;
static NSString* g_raw_feed_path;
static id g_av_reader;
static id g_av_output;
static NSString* g_av_asset_path;
static atomic_uint_fast64_t g_frame_seq;

// Dynamic CoreVideo / CoreMedia typedefs (resolved via dlsym so libsimhw stays portable across SDKs)
typedef void* SimCVPixelBufferRef;
typedef void* SimCMFormatDescriptionRef;
typedef void* SimCMSampleBufferRef;
typedef struct { int64_t value; int32_t timescale; uint32_t flags; int64_t epoch; } SimCMTime;
typedef struct { SimCMTime duration; SimCMTime presentationTimeStamp; SimCMTime decodeTimeStamp; } SimCMSampleTimingInfo;

static int (*fn_CVPixelBufferCreate)(CFAllocatorRef, size_t, size_t, uint32_t, CFDictionaryRef, SimCVPixelBufferRef*);
static int (*fn_CVPixelBufferLockBaseAddress)(SimCVPixelBufferRef, uint64_t);
static int (*fn_CVPixelBufferUnlockBaseAddress)(SimCVPixelBufferRef, uint64_t);
static void* (*fn_CVPixelBufferGetBaseAddress)(SimCVPixelBufferRef);
static size_t (*fn_CVPixelBufferGetBytesPerRow)(SimCVPixelBufferRef);
static size_t (*fn_CVPixelBufferGetWidth)(SimCVPixelBufferRef);
static size_t (*fn_CVPixelBufferGetHeight)(SimCVPixelBufferRef);
static void (*fn_CVPixelBufferRelease)(SimCVPixelBufferRef);
static int (*fn_CMVideoFormatDescCreateForImageBuffer)(CFAllocatorRef, SimCVPixelBufferRef, SimCMFormatDescriptionRef*);
static int (*fn_CMSampleBufferCreateReadyWithImageBuffer)(CFAllocatorRef, SimCVPixelBufferRef, SimCMFormatDescriptionRef, const SimCMSampleTimingInfo*, SimCMSampleBufferRef*);
static SimCVPixelBufferRef (*fn_CMSampleBufferGetImageBuffer)(SimCMSampleBufferRef);

static void resolve_cv_cm(void) {
	static dispatch_once_t once;
	dispatch_once(&once, ^{
		fn_CVPixelBufferCreate = dlsym(RTLD_DEFAULT, "CVPixelBufferCreate");
		fn_CVPixelBufferLockBaseAddress = dlsym(RTLD_DEFAULT, "CVPixelBufferLockBaseAddress");
		fn_CVPixelBufferUnlockBaseAddress = dlsym(RTLD_DEFAULT, "CVPixelBufferUnlockBaseAddress");
		fn_CVPixelBufferGetBaseAddress = dlsym(RTLD_DEFAULT, "CVPixelBufferGetBaseAddress");
		fn_CVPixelBufferGetBytesPerRow = dlsym(RTLD_DEFAULT, "CVPixelBufferGetBytesPerRow");
		fn_CVPixelBufferGetWidth = dlsym(RTLD_DEFAULT, "CVPixelBufferGetWidth");
		fn_CVPixelBufferGetHeight = dlsym(RTLD_DEFAULT, "CVPixelBufferGetHeight");
		fn_CVPixelBufferRelease = dlsym(RTLD_DEFAULT, "CVPixelBufferRelease");
		fn_CMVideoFormatDescCreateForImageBuffer = dlsym(RTLD_DEFAULT, "CMVideoFormatDescriptionCreateForImageBuffer");
		fn_CMSampleBufferCreateReadyWithImageBuffer = dlsym(RTLD_DEFAULT, "CMSampleBufferCreateReadyWithImageBuffer");
		fn_CMSampleBufferGetImageBuffer = dlsym(RTLD_DEFAULT, "CMSampleBufferGetImageBuffer");
	});
}

static NSString* cam_root(void) {
	@synchronized([NSProcessInfo class]) {
		if (!g_cam_dir.length) {
			const char* env = getenv(SIMHW_ENV_DIR);
			g_cam_dir = (env && env[0]) ? [NSString stringWithUTF8String:env] : @SIMHW_DEFAULT_DIR;
		}
		return [g_cam_dir copy];
	}
}

// MEDIUM-4: reject any staged filename containing path separators or '..' traversal.
static bool is_safe_asset_name(NSString* name) {
	if (![name isKindOfClass:NSString.class] || !name.length) return false;
	if ([name containsString:@"/"] || [name containsString:@"\\"] || [name containsString:@".."]) return false;
	if ([name hasPrefix:@"."]) return false;
	return true;
}

static void reset_feed_readers_locked(void) {
	if (g_raw_feed_fd >= 0) {
		close(g_raw_feed_fd);
		g_raw_feed_fd = -1;
	}
	g_raw_feed_path = nil;
	g_av_reader = nil;
	g_av_output = nil;
	g_av_asset_path = nil;
}

static NSDictionary* load_cam_config(void) {
	NSString* path = [cam_root() stringByAppendingPathComponent:@SIMHW_FILE_CAM_JSON];
	@synchronized([NSProcessInfo class]) {
		struct stat st;
		if (stat(path.fileSystemRepresentation, &st) != 0) {
			g_cam_cfg = nil;
			g_cached_png_bgra = nil;
			reset_feed_readers_locked();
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
		reset_feed_readers_locked();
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

// Reads one raw BGRA8 frame from a sequential frame file or FIFO (loops regular files at EOF).
static bool read_raw_bgra_frame_locked(NSString* path, uint8_t* dst_bgra, uint32_t width, uint32_t height) {
	if (!path.length) return false;
	if (![g_raw_feed_path isEqualToString:path] || g_raw_feed_fd < 0) {
		if (g_raw_feed_fd >= 0) close(g_raw_feed_fd);
		g_raw_feed_fd = open(path.fileSystemRepresentation, O_RDONLY | O_NONBLOCK | O_CLOEXEC);
		g_raw_feed_path = [path copy];
		if (g_raw_feed_fd < 0) return false;
	}
	size_t frame_bytes = (size_t)width * height * 4u;
	size_t got = 0;
	for (int pass = 0; pass < 2 && got < frame_bytes; pass++) {
		ssize_t n = read(g_raw_feed_fd, dst_bgra + got, frame_bytes - got);
		if (n > 0) {
			got += (size_t)n;
			continue;
		}
		if (n == 0) {
			if (lseek(g_raw_feed_fd, 0, SEEK_SET) == 0 && got == 0) continue;
		}
		break;
	}
	return got == frame_bytes;
}

// Decodes next video frame from an MP4 file using AVAssetReader (looping at EOF),
// falling back to raw BGRA8 sequence reads if the file is raw frame data.
static bool read_mp4_frame_locked(NSString* assetPath, uint8_t* dst_bgra, uint32_t width, uint32_t height) {
	resolve_cv_cm();
	Class assetCls = NSClassFromString(@"AVURLAsset");
	Class readerCls = NSClassFromString(@"AVAssetReader");
	Class outCls = NSClassFromString(@"AVAssetReaderTrackOutput");
	if (assetCls && readerCls && outCls && fn_CMSampleBufferGetImageBuffer &&
	    fn_CVPixelBufferLockBaseAddress && fn_CVPixelBufferUnlockBaseAddress &&
	    fn_CVPixelBufferGetBaseAddress && fn_CVPixelBufferGetBytesPerRow) {
		for (int attempt = 0; attempt < 2; attempt++) {
			if (!g_av_output || ![g_av_asset_path isEqualToString:assetPath]) {
				g_av_reader = nil;
				g_av_output = nil;
				g_av_asset_path = [assetPath copy];
				NSURL* url = [NSURL fileURLWithPath:assetPath];
				id asset = ((id (*)(id, SEL, id, id))objc_msgSend)(assetCls, NSSelectorFromString(@"URLAssetWithURL:options:"), url, nil);
				NSArray* tracks = asset ? ((id (*)(id, SEL, id))objc_msgSend)(asset, NSSelectorFromString(@"tracksWithMediaType:"), @"vide") : nil;
				id track = tracks.firstObject;
				if (track) {
					NSError* err = nil;
					id reader = (__bridge_transfer id)((void* (*)(void*, SEL, id, NSError**))objc_msgSend)(
						(__bridge_retained void*)[readerCls alloc], NSSelectorFromString(@"initWithAsset:error:"), asset, &err);
					NSDictionary* settings = @{ @"PixelFormatType": @(0x42475241u /* kCVPixelFormatType_32BGRA */) };
					id output = reader ? (__bridge_transfer id)((void* (*)(void*, SEL, id, id))objc_msgSend)(
						(__bridge_retained void*)[outCls alloc], NSSelectorFromString(@"initWithTrack:outputSettings:"), track, settings) : nil;
					if (output && ((BOOL (*)(id, SEL, id))objc_msgSend)(reader, NSSelectorFromString(@"canAddOutput:"), output)) {
						((void (*)(id, SEL, id))objc_msgSend)(reader, NSSelectorFromString(@"addOutput:"), output);
						if (((BOOL (*)(id, SEL))objc_msgSend)(reader, NSSelectorFromString(@"startReading"))) {
							g_av_reader = reader;
							g_av_output = output;
						}
					}
				}
			}
			if (!g_av_output) break;
			SimCMSampleBufferRef sbuf = ((SimCMSampleBufferRef (*)(id, SEL))objc_msgSend)(g_av_output, NSSelectorFromString(@"copyNextSampleBuffer"));
			if (!sbuf) {
				// EOF: restart reader for seamless looping.
				g_av_reader = nil;
				g_av_output = nil;
				continue;
			}
			SimCVPixelBufferRef pb = fn_CMSampleBufferGetImageBuffer(sbuf);
			bool ok = false;
			if (pb && fn_CVPixelBufferLockBaseAddress(pb, 1) == 0) {
				const uint8_t* base = fn_CVPixelBufferGetBaseAddress(pb);
				size_t stride = fn_CVPixelBufferGetBytesPerRow(pb);
				size_t sw = fn_CVPixelBufferGetWidth ? fn_CVPixelBufferGetWidth(pb) : width;
				size_t sh = fn_CVPixelBufferGetHeight ? fn_CVPixelBufferGetHeight(pb) : height;
				if (base && sw > 0 && sh > 0 && stride > 0) {
					size_t copy_w = (sw < width ? sw : width) * 4u;
					if (copy_w > stride) copy_w = stride;
					size_t copy_h = sh < height ? sh : height;
					memset(dst_bgra, 0, (size_t)width * height * 4u);
					for (size_t y = 0; y < copy_h; y++) {
						memcpy(dst_bgra + y * (size_t)width * 4u, base + y * stride, copy_w);
					}
					ok = true;
				}
				fn_CVPixelBufferUnlockBaseAddress(pb, 1);
			}
			CFRelease(sbuf);
			if (ok) return true;
		}
	}
	return read_raw_bgra_frame_locked(assetPath, dst_bgra, width, height);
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

	@synchronized([NSProcessInfo class]) {
		if (is_safe_asset_name(staged) && ([srcKind isEqualToString:@"png"] || [srcKind isEqualToString:@"qrcode"])) {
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
		} else if (is_safe_asset_name(staged) && [srcKind isEqualToString:@"mp4"]) {
			NSString* assetPath = [cam_root() stringByAppendingPathComponent:staged];
			rendered_asset = read_mp4_frame_locked(assetPath, dst_bgra, width, height);
		} else if ([srcKind isEqualToString:@"webcam"]) {
			NSString* feed = [cfg[@"path_or_payload"] isKindOfClass:NSString.class] ? cfg[@"path_or_payload"] : nil;
			if (feed.length) rendered_asset = read_raw_bgra_frame_locked(feed, dst_bgra, width, height);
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

// ---- AVFoundation virtual camera proxy & capture session frame pump ----

@interface X86SimCaptureDevice : NSObject
@property (copy) NSString* uniqueID;
@property (copy) NSString* localizedName;
@property (copy) NSString* modelID;
@property (assign) NSInteger position;
@end

@implementation X86SimCaptureDevice
- (BOOL)hasMediaType:(NSString*)mediaType { return [mediaType isEqualToString:@"vide"]; }
- (BOOL)isConnected { return YES; }
- (BOOL)isSuspended { return NO; }
- (BOOL)lockForConfiguration:(NSError**)err { (void)err; return YES; }
- (void)unlockForConfiguration {}
@end

static X86SimCaptureDevice* virtual_camera_device(void) {
	static X86SimCaptureDevice* dev;
	static dispatch_once_t once;
	dispatch_once(&once, ^{
		dev = [X86SimCaptureDevice new];
		dev.uniqueID = @"com.x86sim.simhw.cam.back";
		dev.localizedName = @"x86Sim Virtual Camera";
		dev.modelID = @"x86Sim Virtual Camera";
		dev.position = 1; // AVCaptureDevicePositionBack
	});
	return dev;
}

// Zeroing-weak holder for AVCaptureVideoDataOutput delegate (prevents OBJC_ASSOCIATION_ASSIGN UAF).
@interface X86SimCamWeakBox : NSObject
@property (weak) id target;
@end
@implementation X86SimCamWeakBox
@end

// RAII dispatch_source_t timer wrapper: cancels timer automatically when owning AVCaptureSession deallocates.
@interface X86SimCamOwnedTimer : NSObject
@property (strong) dispatch_source_t timer;
@end
@implementation X86SimCamOwnedTimer
- (void)cancel {
	dispatch_source_t t = self.timer;
	self.timer = nil;
	if (t) dispatch_source_cancel(t);
}
- (void)dealloc {
	[self cancel];
}
@end

static char kVideoDelegateKey;
static char kVideoQueueKey;
static char kSessionTimerKey;
static NSHashTable* g_video_outputs;

static void pump_session_frame(id session) {
	resolve_cv_cm();
	NSDictionary* cfg = load_cam_config();
	if (!cfg || ![cfg[@"enabled"] boolValue]) return;
	uint32_t w = [cfg[@"width"] unsignedIntValue] ?: 1280u;
	uint32_t h = [cfg[@"height"] unsignedIntValue] ?: 720u;
	if (w < 16u) w = 16u;
	if (w > 7680u) w = 7680u;
	if (h < 16u) h = 16u;
	if (h > 4320u) h = 4320u;

	if (!fn_CVPixelBufferCreate || !fn_CVPixelBufferLockBaseAddress || !fn_CVPixelBufferUnlockBaseAddress ||
	    !fn_CVPixelBufferGetBaseAddress || !fn_CVPixelBufferGetBytesPerRow ||
	    !fn_CMVideoFormatDescCreateForImageBuffer || !fn_CMSampleBufferCreateReadyWithImageBuffer) {
		return;
	}
	SimCVPixelBufferRef pb = NULL;
	if (fn_CVPixelBufferCreate(kCFAllocatorDefault, w, h, 0x42475241u /* 32BGRA */, NULL, &pb) != 0 || !pb) return;
	bool ok = false;
	if (fn_CVPixelBufferLockBaseAddress(pb, 0) == 0) {
		uint8_t* base = fn_CVPixelBufferGetBaseAddress(pb);
		size_t stride = fn_CVPixelBufferGetBytesPerRow(pb);
		size_t row_bytes = (size_t)w * 4u;
		if (base && stride == row_bytes) {
			ok = simcam_render_frame(base, w, h, NULL, NULL);
		} else if (base && stride >= row_bytes) {
			NSMutableData* tmp = [NSMutableData dataWithLength:(NSUInteger)row_bytes * h];
			if (simcam_render_frame(tmp.mutableBytes, w, h, NULL, NULL)) {
				for (uint32_t y = 0; y < h; y++) {
					memcpy(base + y * stride, (const uint8_t*)tmp.bytes + (size_t)y * row_bytes, row_bytes);
				}
				ok = true;
			}
		}
		fn_CVPixelBufferUnlockBaseAddress(pb, 0);
	}
	if (!ok) {
		if (fn_CVPixelBufferRelease) fn_CVPixelBufferRelease(pb);
		return;
	}
	SimCMFormatDescriptionRef fmt = NULL;
	SimCMSampleBufferRef sbuf = NULL;
	uint64_t seq = atomic_load(&g_frame_seq);
	uint32_t fps = [cfg[@"fps"] unsignedIntValue] ?: 30u;
	SimCMSampleTimingInfo timing = {
		.duration = { 1, (int32_t)fps, 1, 0 },
		.presentationTimeStamp = { (int64_t)seq, (int32_t)fps, 1, 0 },
		.decodeTimeStamp = { 0, 0, 0, 0 },
	};
	if (fn_CMVideoFormatDescCreateForImageBuffer(kCFAllocatorDefault, pb, &fmt) == 0 && fmt) {
		(void)fn_CMSampleBufferCreateReadyWithImageBuffer(kCFAllocatorDefault, pb, fmt, &timing, &sbuf);
		CFRelease(fmt);
	}
	if (fn_CVPixelBufferRelease) fn_CVPixelBufferRelease(pb);
	if (!sbuf) return;

	NSArray* outputs = nil;
	if ([session respondsToSelector:NSSelectorFromString(@"outputs")]) {
		outputs = ((id (*)(id, SEL))objc_msgSend)(session, NSSelectorFromString(@"outputs"));
	}
	if (!outputs.count) {
		@synchronized([X86SimCaptureDevice class]) {
			outputs = g_video_outputs.allObjects;
		}
	}
	SEL deliverSel = NSSelectorFromString(@"captureOutput:didOutputSampleBuffer:fromConnection:");
	for (id outObj in outputs) {
		X86SimCamWeakBox* box = objc_getAssociatedObject(outObj, &kVideoDelegateKey);
		id del = box.target;
		dispatch_queue_t q = objc_getAssociatedObject(outObj, &kVideoQueueKey);
		if (!del || ![del respondsToSelector:deliverSel]) continue;
		CFRetain(sbuf);
		dispatch_async(q ?: dispatch_get_main_queue(), ^{
			((void (*)(id, SEL, id, SimCMSampleBufferRef, id))objc_msgSend)(del, deliverSel, outObj, sbuf, nil);
			CFRelease(sbuf);
		});
	}
	CFRelease(sbuf);
}

static void install_avfoundation_hooks(void) {
	static NSMutableSet<NSValue*>* hooked;
	@synchronized([X86SimCaptureDevice class]) {
		if (!hooked) hooked = [NSMutableSet set];
		if (!g_video_outputs) g_video_outputs = [NSHashTable weakObjectsHashTable];

		Class devCls = NSClassFromString(@"AVCaptureDevice");
		if (devCls) {
			Method mDevs = class_getClassMethod(devCls, NSSelectorFromString(@"devices"));
			if (mDevs && ![hooked containsObject:[NSValue valueWithPointer:mDevs]]) {
				[hooked addObject:[NSValue valueWithPointer:mDevs]];
				NSArray* (*orig)(id, SEL) = (NSArray* (*)(id, SEL))method_getImplementation(mDevs);
				method_setImplementation(mDevs, imp_implementationWithBlock(^NSArray*(id self) {
					NSArray* r = orig ? orig(self, NSSelectorFromString(@"devices")) : @[];
					NSDictionary* cfg = load_cam_config();
					if (cfg && [cfg[@"enabled"] boolValue] && !r.count) return @[ virtual_camera_device() ];
					return r;
				}));
			}
			Method mDevsMedia = class_getClassMethod(devCls, NSSelectorFromString(@"devicesWithMediaType:"));
			if (mDevsMedia && ![hooked containsObject:[NSValue valueWithPointer:mDevsMedia]]) {
				[hooked addObject:[NSValue valueWithPointer:mDevsMedia]];
				NSArray* (*orig)(id, SEL, id) = (NSArray* (*)(id, SEL, id))method_getImplementation(mDevsMedia);
				method_setImplementation(mDevsMedia, imp_implementationWithBlock(^NSArray*(id self, NSString* media) {
					NSArray* r = orig ? orig(self, NSSelectorFromString(@"devicesWithMediaType:"), media) : @[];
					NSDictionary* cfg = load_cam_config();
					if (cfg && [cfg[@"enabled"] boolValue] && !r.count && [media isEqualToString:@"vide"])
						return @[ virtual_camera_device() ];
					return r;
				}));
			}
			Method mDef = class_getClassMethod(devCls, NSSelectorFromString(@"defaultDeviceWithMediaType:"));
			if (mDef && ![hooked containsObject:[NSValue valueWithPointer:mDef]]) {
				[hooked addObject:[NSValue valueWithPointer:mDef]];
				id (*orig)(id, SEL, id) = (id (*)(id, SEL, id))method_getImplementation(mDef);
				method_setImplementation(mDef, imp_implementationWithBlock(^id(id self, NSString* media) {
					id r = orig ? orig(self, NSSelectorFromString(@"defaultDeviceWithMediaType:"), media) : nil;
					NSDictionary* cfg = load_cam_config();
					if (!r && cfg && [cfg[@"enabled"] boolValue] && [media isEqualToString:@"vide"])
						return virtual_camera_device();
					return r;
				}));
			}
			Method mAuth = class_getClassMethod(devCls, NSSelectorFromString(@"authorizationStatusForMediaType:"));
			if (mAuth && ![hooked containsObject:[NSValue valueWithPointer:mAuth]]) {
				[hooked addObject:[NSValue valueWithPointer:mAuth]];
				NSInteger (*orig)(id, SEL, id) = (NSInteger (*)(id, SEL, id))method_getImplementation(mAuth);
				method_setImplementation(mAuth, imp_implementationWithBlock(^NSInteger(id self, NSString* media) {
					NSDictionary* cfg = load_cam_config();
					if (cfg && [cfg[@"enabled"] boolValue] && [media isEqualToString:@"vide"]) return 3; // Authorized
					return orig ? orig(self, NSSelectorFromString(@"authorizationStatusForMediaType:"), media) : 0;
				}));
			}
		}

		Class discCls = NSClassFromString(@"AVCaptureDeviceDiscoverySession");
		if (discCls) {
			Method mDisc = class_getInstanceMethod(discCls, NSSelectorFromString(@"devices"));
			if (mDisc && ![hooked containsObject:[NSValue valueWithPointer:mDisc]]) {
				[hooked addObject:[NSValue valueWithPointer:mDisc]];
				NSArray* (*orig)(id, SEL) = (NSArray* (*)(id, SEL))method_getImplementation(mDisc);
				method_setImplementation(mDisc, imp_implementationWithBlock(^NSArray*(id self) {
					NSArray* r = orig ? orig(self, NSSelectorFromString(@"devices")) : @[];
					NSDictionary* cfg = load_cam_config();
					if (cfg && [cfg[@"enabled"] boolValue] && !r.count) return @[ virtual_camera_device() ];
					return r;
				}));
			}
		}

		Class outCls = NSClassFromString(@"AVCaptureVideoDataOutput");
		if (outCls) {
			Method mSetDel = class_getInstanceMethod(outCls, NSSelectorFromString(@"setSampleBufferDelegate:queue:"));
			if (mSetDel && ![hooked containsObject:[NSValue valueWithPointer:mSetDel]]) {
				[hooked addObject:[NSValue valueWithPointer:mSetDel]];
				void (*orig)(id, SEL, id, dispatch_queue_t) = (void (*)(id, SEL, id, dispatch_queue_t))method_getImplementation(mSetDel);
				method_setImplementation(mSetDel, imp_implementationWithBlock(^(id self, id del, dispatch_queue_t q) {
					X86SimCamWeakBox* box = del ? [X86SimCamWeakBox new] : nil;
					box.target = del;
					objc_setAssociatedObject(self, &kVideoDelegateKey, box, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
					objc_setAssociatedObject(self, &kVideoQueueKey, q, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
					@synchronized([X86SimCaptureDevice class]) { [g_video_outputs addObject:self]; }
					if (orig) orig(self, NSSelectorFromString(@"setSampleBufferDelegate:queue:"), del, q);
				}));
			}
		}

		Class sessCls = NSClassFromString(@"AVCaptureSession");
		if (sessCls) {
			Method mStart = class_getInstanceMethod(sessCls, NSSelectorFromString(@"startRunning"));
			if (mStart && ![hooked containsObject:[NSValue valueWithPointer:mStart]]) {
				[hooked addObject:[NSValue valueWithPointer:mStart]];
				void (*orig)(id, SEL) = (void (*)(id, SEL))method_getImplementation(mStart);
				method_setImplementation(mStart, imp_implementationWithBlock(^(id self) {
					if (orig) orig(self, NSSelectorFromString(@"startRunning"));
					NSDictionary* cfg = load_cam_config();
					if (!cfg || ![cfg[@"enabled"] boolValue]) return;
					X86SimCamOwnedTimer* prev = objc_getAssociatedObject(self, &kSessionTimerKey);
					[prev cancel];
					uint32_t fps = [cfg[@"fps"] unsignedIntValue] ?: 30u;
					if (fps > 120u) fps = 120u;
					dispatch_queue_t pq = dispatch_queue_create("com.x86sim.simcam.pump", DISPATCH_QUEUE_SERIAL);
					dispatch_source_t t = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, pq);
					uint64_t interval_ns = NSEC_PER_SEC / fps;
					dispatch_source_set_timer(t, dispatch_time(DISPATCH_TIME_NOW, 0), interval_ns, interval_ns / 10);
					X86SimCamOwnedTimer* owned = [X86SimCamOwnedTimer new];
					owned.timer = t;
					__weak id weakSess = self;
					__weak X86SimCamOwnedTimer* weakOwned = owned;
					dispatch_source_set_event_handler(t, ^{
						id strongSess = weakSess;
						if (!strongSess) {
							[weakOwned cancel];
							return;
						}
						pump_session_frame(strongSess);
					});
					objc_setAssociatedObject(self, &kSessionTimerKey, owned, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
					dispatch_resume(t);
				}));
			}
			Method mStop = class_getInstanceMethod(sessCls, NSSelectorFromString(@"stopRunning"));
			if (mStop && ![hooked containsObject:[NSValue valueWithPointer:mStop]]) {
				[hooked addObject:[NSValue valueWithPointer:mStop]];
				void (*orig)(id, SEL) = (void (*)(id, SEL))method_getImplementation(mStop);
				method_setImplementation(mStop, imp_implementationWithBlock(^(id self) {
					X86SimCamOwnedTimer* prev = objc_getAssociatedObject(self, &kSessionTimerKey);
					if (prev) {
						[prev cancel];
						objc_setAssociatedObject(self, &kSessionTimerKey, nil, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
					}
					if (orig) orig(self, NSSelectorFromString(@"stopRunning"));
				}));
			}
		}
	}
}

__attribute__((visibility("default")))
void simcam_install_hooks(void) {
	install_avfoundation_hooks();
}

__attribute__((visibility("default")))
void simcam_start(const char* simhw_dir_override) {
	if (simhw_dir_override && simhw_dir_override[0]) {
		NSString* dir = [NSString stringWithUTF8String:simhw_dir_override];
		@synchronized([NSProcessInfo class]) {
			g_cam_dir = [dir copy];
		}
	}
	install_avfoundation_hooks();
}
