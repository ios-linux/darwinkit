// Wave S Virtual Hardware Suite (simmotion): 100 Hz IMU & GPX 1.1 track sampler with
// CoreMotion (CMMotionManager) and CoreLocation (CLLocationManager) runtime hooks
// reading $X86SIM_SIMHW_DIR/motion.json and motion-track.json.
#import <Foundation/Foundation.h>
#import <objc/message.h>
#import <objc/runtime.h>
#include "simhw_jws.h"
#include "simhw_proto.h"

#include <math.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>

static pthread_mutex_t g_motion_mu = PTHREAD_MUTEX_INITIALIZER;
static char g_motion_dir[512];
static bool g_enabled;
static bool g_loop_route;
static bool g_is_gpx;
static uint32_t g_rate_hz = 100;
static const simhw_imu_sample_t kDefaultImu = {
	.t_s = 0.0,
	.accel = { 0.0, -1.0, 0.0 },
	.gyro = { 0.0, 0.0, 0.0 },
	.mag = { 0.0, 25.0, -40.0 },
	.attitude_quat = { 0.0, 0.0, 0.0, 1.0 },
};
static simhw_imu_sample_t g_static_imu = {
	.t_s = 0.0,
	.accel = { 0.0, -1.0, 0.0 },
	.gyro = { 0.0, 0.0, 0.0 },
	.mag = { 0.0, 25.0, -40.0 },
	.attitude_quat = { 0.0, 0.0, 0.0, 1.0 },
};
static simhw_gpx_point_t* g_track;
static size_t g_track_len;
static double g_start_mono_s;
// MEDIUM-3: track full stat identity (sec, nsec, ino, size) to detect sub-second atomic rewrites.
static struct timespec g_cfg_mtime;
static ino_t g_cfg_ino;
static off_t g_cfg_size;
static bool g_cfg_loaded;

static double mono_now_s(void) {
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC, &ts);
	return (double)ts.tv_sec + (double)ts.tv_nsec * 1e-9;
}

static const char* motion_root(void) {
	if (g_motion_dir[0]) return g_motion_dir;
	const char* env = getenv(SIMHW_ENV_DIR);
	return (env && env[0]) ? env : SIMHW_DEFAULT_DIR;
}

static char* read_file_text(const char* path) {
	FILE* f = fopen(path, "rb");
	if (!f) return NULL;
	if (fseek(f, 0, SEEK_END) != 0) { fclose(f); return NULL; }
	long sz = ftell(f);
	if (sz <= 0 || sz > 16 * 1024 * 1024) { fclose(f); return NULL; }
	rewind(f);
	char* buf = (char*)malloc((size_t)sz + 1);
	if (!buf) { fclose(f); return NULL; }
	size_t n = fread(buf, 1, (size_t)sz, f);
	fclose(f);
	buf[n] = '\0';
	return buf;
}

static bool parse_json_number_after(const char* json, const char* key, double* out) {
	char needle[64];
	snprintf(needle, sizeof(needle), "\"%s\"", key);
	const char* p = strstr(json, needle);
	if (!p) return false;
	p = strchr(p + strlen(needle), ':');
	if (!p) return false;
	char* end = NULL;
	double v = strtod(p + 1, &end);
	if (end == p + 1 || !isfinite(v)) return false;
	*out = v;
	return true;
}

static bool parse_json_vec3(const char* json, const char* key, double out[3]) {
	char needle[64];
	snprintf(needle, sizeof(needle), "\"%s\"", key);
	const char* p = strstr(json, needle);
	if (!p) return false;
	p = strchr(p + strlen(needle), '[');
	if (!p) return false;
	double a = 0, b = 0, c = 0;
	if (sscanf(p + 1, " %lf , %lf , %lf", &a, &b, &c) != 3) return false;
	if (!isfinite(a) || !isfinite(b) || !isfinite(c)) return false;
	out[0] = a; out[1] = b; out[2] = c;
	return true;
}

static void free_track_locked(void) {
	free(g_track);
	g_track = NULL;
	g_track_len = 0;
}

static void load_track_locked(const char* root) {
	free_track_locked();
	char path[768];
	snprintf(path, sizeof(path), "%s/%s", root, SIMHW_FILE_MOTION_TRACK);
	char* txt = read_file_text(path);
	if (!txt) return;

	size_t cap = 64;
	g_track = (simhw_gpx_point_t*)malloc(cap * sizeof(simhw_gpx_point_t));
	if (!g_track) { free(txt); return; }

	const char* p = txt;
	while ((p = strchr(p, '{')) != NULL) {
		const char* end = strchr(p, '}');
		if (!end) break;
		size_t len = (size_t)(end - p + 1);
		char* obj = (char*)malloc(len + 1);
		if (!obj) break;
		memcpy(obj, p, len);
		obj[len] = '\0';
		simhw_gpx_point_t pt = { 0, 0, 0, 0 };
		bool ok = parse_json_number_after(obj, "lat", &pt.lat) &&
		          parse_json_number_after(obj, "lon", &pt.lon) &&
		          parse_json_number_after(obj, "t_s", &pt.t_s);
		(void)parse_json_number_after(obj, "ele", &pt.ele);
		free(obj);
		if (ok) {
			if (g_track_len == cap) {
				size_t next_cap = cap * 2;
				simhw_gpx_point_t* grown = (simhw_gpx_point_t*)realloc(g_track, next_cap * sizeof(simhw_gpx_point_t));
				if (!grown) break;
				g_track = grown;
				cap = next_cap;
			}
			g_track[g_track_len++] = pt;
		}
		p = end + 1;
	}
	free(txt);
}

static void reload_if_changed_locked(void) {
	const char* root = motion_root();
	char path[768];
	snprintf(path, sizeof(path), "%s/%s", root, SIMHW_FILE_MOTION_JSON);
	struct stat st;
	if (stat(path, &st) != 0) {
		g_enabled = false;
		g_is_gpx = false;
		g_loop_route = false;
		g_rate_hz = 100;
		g_static_imu = kDefaultImu;
		free_track_locked();
		memset(&g_cfg_mtime, 0, sizeof(g_cfg_mtime));
		g_cfg_ino = 0;
		g_cfg_size = 0;
		g_cfg_loaded = false;
		return;
	}
	if (g_cfg_loaded &&
	    st.st_mtimespec.tv_sec == g_cfg_mtime.tv_sec &&
	    st.st_mtimespec.tv_nsec == g_cfg_mtime.tv_nsec &&
	    st.st_ino == g_cfg_ino &&
	    st.st_size == g_cfg_size) {
		return;
	}
	g_cfg_mtime = st.st_mtimespec;
	g_cfg_ino = st.st_ino;
	g_cfg_size = st.st_size;
	g_cfg_loaded = true;

	// Reset defaults before parsing so removed fields never inherit stale values.
	g_enabled = false;
	g_loop_route = false;
	g_is_gpx = false;
	g_rate_hz = 100;
	g_static_imu = kDefaultImu;

	char* txt = read_file_text(path);
	if (!txt) {
		free_track_locked();
		return;
	}
	g_enabled = strstr(txt, "\"enabled\": true") != NULL || strstr(txt, "\"enabled\":true") != NULL;
	g_loop_route = strstr(txt, "\"loop_route\": true") != NULL || strstr(txt, "\"loop_route\":true") != NULL;
	char mode[32] = { 0 };
	g_is_gpx = simhw_json_find_string(txt, "mode", mode, sizeof(mode)) && strcmp(mode, "gpx") == 0;
	double rate = 100.0;
	if (parse_json_number_after(txt, "rate_hz", &rate) && rate >= 1.0 && rate <= 1000.0) {
		g_rate_hz = (uint32_t)rate;
	}
	(void)parse_json_vec3(txt, "accel", g_static_imu.accel);
	(void)parse_json_vec3(txt, "gyro", g_static_imu.gyro);
	(void)parse_json_vec3(txt, "mag", g_static_imu.mag);
	free(txt);

	g_start_mono_s = mono_now_s();
	if (g_is_gpx) load_track_locked(root);
	else free_track_locked();
}

__attribute__((visibility("default")))
bool simmotion_read_gpx(simhw_gpx_sample_t* out) {
	if (!out) return false;
	pthread_mutex_lock(&g_motion_mu);
	reload_if_changed_locked();
	bool ok = false;
	if (g_enabled && g_is_gpx && g_track_len > 0) {
		double elapsed = mono_now_s() - g_start_mono_s;
		if (elapsed < 0.0) elapsed = 0.0;
		ok = simhw_gpx_sample_at(g_track, g_track_len, elapsed, g_loop_route, out);
	}
	pthread_mutex_unlock(&g_motion_mu);
	return ok;
}

__attribute__((visibility("default")))
bool simmotion_read_imu(simhw_imu_sample_t* out) {
	if (!out) return false;
	pthread_mutex_lock(&g_motion_mu);
	reload_if_changed_locked();
	if (!g_enabled) {
		pthread_mutex_unlock(&g_motion_mu);
		return false;
	}
	*out = g_static_imu;
	double elapsed = mono_now_s() - g_start_mono_s;
	if (elapsed < 0.0) elapsed = 0.0;
	out->t_s = elapsed;
	if (g_is_gpx && g_track_len > 1) {
		simhw_gpx_sample_t s0, s1;
		double dt = 1.0 / (double)(g_rate_hz > 0 ? g_rate_hz : 100);
		if (simhw_gpx_sample_at(g_track, g_track_len, elapsed, g_loop_route, &s0) &&
		    simhw_gpx_sample_at(g_track, g_track_len, elapsed + dt, g_loop_route, &s1)) {
			double db = s1.bearing_deg - s0.bearing_deg;
			if (db > 180.0) db -= 360.0;
			if (db < -180.0) db += 360.0;
			out->gyro[2] = (db * (3.14159265358979323846 / 180.0)) / dt;
			out->accel[2] = (s1.speed_mps - s0.speed_mps) / (dt * 9.80665);
		}
	}
	pthread_mutex_unlock(&g_motion_mu);
	return true;
}

// ---- CoreMotion & CoreLocation runtime hooks ----

typedef struct { double x, y, z; } SimVec3;
typedef struct { double x, y, z, w; } SimQuat;
typedef struct { double latitude, longitude; } SimCoord2D;

@interface X86SimAccelerometerData : NSObject
@property (assign) SimVec3 acceleration;
@property (assign) NSTimeInterval timestamp;
@end
@implementation X86SimAccelerometerData @end

@interface X86SimGyroData : NSObject
@property (assign) SimVec3 rotationRate;
@property (assign) NSTimeInterval timestamp;
@end
@implementation X86SimGyroData @end

@interface X86SimAttitude : NSObject
@property (assign) SimQuat quaternion;
@end
@implementation X86SimAttitude @end

@interface X86SimDeviceMotion : NSObject
@property (assign) SimVec3 gravity;
@property (assign) SimVec3 userAcceleration;
@property (assign) SimVec3 rotationRate;
@property (strong) X86SimAttitude* attitude;
@property (assign) NSTimeInterval timestamp;
@end
@implementation X86SimDeviceMotion @end

static X86SimAccelerometerData* make_accel_data(const simhw_imu_sample_t* s) {
	X86SimAccelerometerData* d = [X86SimAccelerometerData new];
	d.acceleration = (SimVec3){ s->accel[0], s->accel[1], s->accel[2] };
	d.timestamp = s->t_s;
	return d;
}

static X86SimGyroData* make_gyro_data(const simhw_imu_sample_t* s) {
	X86SimGyroData* d = [X86SimGyroData new];
	d.rotationRate = (SimVec3){ s->gyro[0], s->gyro[1], s->gyro[2] };
	d.timestamp = s->t_s;
	return d;
}

static X86SimDeviceMotion* make_device_motion(const simhw_imu_sample_t* s) {
	X86SimDeviceMotion* m = [X86SimDeviceMotion new];
	m.gravity = (SimVec3){ 0.0, -1.0, 0.0 };
	m.userAcceleration = (SimVec3){ s->accel[0], s->accel[1] + 1.0, s->accel[2] };
	m.rotationRate = (SimVec3){ s->gyro[0], s->gyro[1], s->gyro[2] };
	X86SimAttitude* att = [X86SimAttitude new];
	att.quaternion = (SimQuat){ s->attitude_quat[0], s->attitude_quat[1], s->attitude_quat[2], s->attitude_quat[3] };
	m.attitude = att;
	m.timestamp = s->t_s;
	return m;
}

static id make_cl_location(const simhw_gpx_sample_t* g) {
	Class locCls = NSClassFromString(@"CLLocation");
	if (!locCls) return nil;
	SimCoord2D coord = { g->lat, g->lon };
	SEL fullSel = NSSelectorFromString(@"initWithCoordinate:altitude:horizontalAccuracy:verticalAccuracy:course:speed:timestamp:");
	if ([locCls instancesRespondToSelector:fullSel]) {
		return (__bridge_transfer id)((void* (*)(void*, SEL, SimCoord2D, double, double, double, double, double, id))objc_msgSend)(
			(__bridge_retained void*)[locCls alloc], fullSel, coord, g->ele, 5.0, 5.0, g->bearing_deg, g->speed_mps, [NSDate date]);
	}
	SEL simpleSel = NSSelectorFromString(@"initWithLatitude:longitude:");
	if ([locCls instancesRespondToSelector:simpleSel]) {
		return (__bridge_transfer id)((void* (*)(void*, SEL, double, double))objc_msgSend)(
			(__bridge_retained void*)[locCls alloc], simpleSel, g->lat, g->lon);
	}
	return nil;
}

// RAII dispatch_source_t timer wrapper: cancels timer automatically when owning
// CMMotionManager or CLLocationManager deallocates without calling stop*.
@interface X86SimMotionOwnedTimer : NSObject
@property (strong) dispatch_source_t timer;
@end
@implementation X86SimMotionOwnedTimer
- (void)cancel {
	dispatch_source_t t = self.timer;
	self.timer = nil;
	if (t) dispatch_source_cancel(t);
}
- (void)dealloc {
	[self cancel];
}
@end

static char kAccelTimerKey;
static char kGyroTimerKey;
static char kMotionTimerKey;
static char kLocTimerKey;

static uint64_t interval_ns_for_hz(void) {
	pthread_mutex_lock(&g_motion_mu);
	uint32_t hz = g_rate_hz > 0 ? g_rate_hz : 100u;
	pthread_mutex_unlock(&g_motion_mu);
	return NSEC_PER_SEC / hz;
}

static void cancel_timer_on(id obj, const void* key) {
	X86SimMotionOwnedTimer* prev = objc_getAssociatedObject(obj, key);
	if (prev) {
		[prev cancel];
		objc_setAssociatedObject(obj, key, nil, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
	}
}

static void install_motion_location_hooks(void) {
	static NSMutableSet<NSValue*>* hooked;
	@synchronized([X86SimAccelerometerData class]) {
		if (!hooked) hooked = [NSMutableSet set];

		// 1. CMMotionManager hooks
		Class mmCls = NSClassFromString(@"CMMotionManager");
		if (mmCls) {
			const char* availSels[] = { "isAccelerometerAvailable", "isGyroAvailable", "isDeviceMotionAvailable", NULL };
			for (int i = 0; availSels[i]; i++) {
				SEL sel = NSSelectorFromString([NSString stringWithUTF8String:availSels[i]]);
				Method m = class_getInstanceMethod(mmCls, sel);
				if (m && ![hooked containsObject:[NSValue valueWithPointer:m]]) {
					[hooked addObject:[NSValue valueWithPointer:m]];
					BOOL (*orig)(id, SEL) = (BOOL (*)(id, SEL))method_getImplementation(m);
					method_setImplementation(m, imp_implementationWithBlock(^BOOL(id self) {
						simhw_imu_sample_t s;
						if (simmotion_read_imu(&s)) return YES;
						return orig ? orig(self, sel) : NO;
					}));
				}
			}

			Method mAccStart = class_getInstanceMethod(mmCls, NSSelectorFromString(@"startAccelerometerUpdatesToQueue:withHandler:"));
			if (mAccStart && ![hooked containsObject:[NSValue valueWithPointer:mAccStart]]) {
				[hooked addObject:[NSValue valueWithPointer:mAccStart]];
				void (*orig)(id, SEL, NSOperationQueue*, void (^)(id, NSError*)) =
					(void (*)(id, SEL, NSOperationQueue*, void (^)(id, NSError*)))method_getImplementation(mAccStart);
				method_setImplementation(mAccStart, imp_implementationWithBlock(^(id self, NSOperationQueue* q, void (^handler)(id, NSError*)) {
					simhw_imu_sample_t probe;
					if (handler && simmotion_read_imu(&probe)) {
						cancel_timer_on(self, &kAccelTimerKey);
						uint64_t ns = interval_ns_for_hz();
						dispatch_source_t t = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, dispatch_get_global_queue(QOS_CLASS_USER_INTERACTIVE, 0));
						dispatch_source_set_timer(t, dispatch_time(DISPATCH_TIME_NOW, 0), ns, ns / 10);
						X86SimMotionOwnedTimer* owned = [X86SimMotionOwnedTimer new];
						owned.timer = t;
						void (^cb)(id, NSError*) = [handler copy];
						__weak id weakSelf = self;
						__weak X86SimMotionOwnedTimer* weakOwned = owned;
						dispatch_source_set_event_handler(t, ^{
							if (!weakSelf) { [weakOwned cancel]; return; }
							simhw_imu_sample_t s;
							if (!simmotion_read_imu(&s)) return;
							X86SimAccelerometerData* d = make_accel_data(&s);
							if (q) [q addOperationWithBlock:^{ cb(d, nil); }];
							else cb(d, nil);
						});
						objc_setAssociatedObject(self, &kAccelTimerKey, owned, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
						dispatch_resume(t);
						return;
					}
					if (orig) orig(self, NSSelectorFromString(@"startAccelerometerUpdatesToQueue:withHandler:"), q, handler);
				}));
			}
			Method mAccStop = class_getInstanceMethod(mmCls, NSSelectorFromString(@"stopAccelerometerUpdates"));
			if (mAccStop && ![hooked containsObject:[NSValue valueWithPointer:mAccStop]]) {
				[hooked addObject:[NSValue valueWithPointer:mAccStop]];
				void (*orig)(id, SEL) = (void (*)(id, SEL))method_getImplementation(mAccStop);
				method_setImplementation(mAccStop, imp_implementationWithBlock(^(id self) {
					cancel_timer_on(self, &kAccelTimerKey);
					if (orig) orig(self, NSSelectorFromString(@"stopAccelerometerUpdates"));
				}));
			}

			Method mGyroStart = class_getInstanceMethod(mmCls, NSSelectorFromString(@"startGyroUpdatesToQueue:withHandler:"));
			if (mGyroStart && ![hooked containsObject:[NSValue valueWithPointer:mGyroStart]]) {
				[hooked addObject:[NSValue valueWithPointer:mGyroStart]];
				void (*orig)(id, SEL, NSOperationQueue*, void (^)(id, NSError*)) =
					(void (*)(id, SEL, NSOperationQueue*, void (^)(id, NSError*)))method_getImplementation(mGyroStart);
				method_setImplementation(mGyroStart, imp_implementationWithBlock(^(id self, NSOperationQueue* q, void (^handler)(id, NSError*)) {
					simhw_imu_sample_t probe;
					if (handler && simmotion_read_imu(&probe)) {
						cancel_timer_on(self, &kGyroTimerKey);
						uint64_t ns = interval_ns_for_hz();
						dispatch_source_t t = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, dispatch_get_global_queue(QOS_CLASS_USER_INTERACTIVE, 0));
						dispatch_source_set_timer(t, dispatch_time(DISPATCH_TIME_NOW, 0), ns, ns / 10);
						X86SimMotionOwnedTimer* owned = [X86SimMotionOwnedTimer new];
						owned.timer = t;
						void (^cb)(id, NSError*) = [handler copy];
						__weak id weakSelf = self;
						__weak X86SimMotionOwnedTimer* weakOwned = owned;
						dispatch_source_set_event_handler(t, ^{
							if (!weakSelf) { [weakOwned cancel]; return; }
							simhw_imu_sample_t s;
							if (!simmotion_read_imu(&s)) return;
							X86SimGyroData* d = make_gyro_data(&s);
							if (q) [q addOperationWithBlock:^{ cb(d, nil); }];
							else cb(d, nil);
						});
						objc_setAssociatedObject(self, &kGyroTimerKey, owned, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
						dispatch_resume(t);
						return;
					}
					if (orig) orig(self, NSSelectorFromString(@"startGyroUpdatesToQueue:withHandler:"), q, handler);
				}));
			}
			Method mGyroStop = class_getInstanceMethod(mmCls, NSSelectorFromString(@"stopGyroUpdates"));
			if (mGyroStop && ![hooked containsObject:[NSValue valueWithPointer:mGyroStop]]) {
				[hooked addObject:[NSValue valueWithPointer:mGyroStop]];
				void (*orig)(id, SEL) = (void (*)(id, SEL))method_getImplementation(mGyroStop);
				method_setImplementation(mGyroStop, imp_implementationWithBlock(^(id self) {
					cancel_timer_on(self, &kGyroTimerKey);
					if (orig) orig(self, NSSelectorFromString(@"stopGyroUpdates"));
				}));
			}

			Method mDMStart = class_getInstanceMethod(mmCls, NSSelectorFromString(@"startDeviceMotionUpdatesToQueue:withHandler:"));
			if (mDMStart && ![hooked containsObject:[NSValue valueWithPointer:mDMStart]]) {
				[hooked addObject:[NSValue valueWithPointer:mDMStart]];
				void (*orig)(id, SEL, NSOperationQueue*, void (^)(id, NSError*)) =
					(void (*)(id, SEL, NSOperationQueue*, void (^)(id, NSError*)))method_getImplementation(mDMStart);
				method_setImplementation(mDMStart, imp_implementationWithBlock(^(id self, NSOperationQueue* q, void (^handler)(id, NSError*)) {
					simhw_imu_sample_t probe;
					if (handler && simmotion_read_imu(&probe)) {
						cancel_timer_on(self, &kMotionTimerKey);
						uint64_t ns = interval_ns_for_hz();
						dispatch_source_t t = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, dispatch_get_global_queue(QOS_CLASS_USER_INTERACTIVE, 0));
						dispatch_source_set_timer(t, dispatch_time(DISPATCH_TIME_NOW, 0), ns, ns / 10);
						X86SimMotionOwnedTimer* owned = [X86SimMotionOwnedTimer new];
						owned.timer = t;
						void (^cb)(id, NSError*) = [handler copy];
						__weak id weakSelf = self;
						__weak X86SimMotionOwnedTimer* weakOwned = owned;
						dispatch_source_set_event_handler(t, ^{
							if (!weakSelf) { [weakOwned cancel]; return; }
							simhw_imu_sample_t s;
							if (!simmotion_read_imu(&s)) return;
							X86SimDeviceMotion* dm = make_device_motion(&s);
							if (q) [q addOperationWithBlock:^{ cb(dm, nil); }];
							else cb(dm, nil);
						});
						objc_setAssociatedObject(self, &kMotionTimerKey, owned, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
						dispatch_resume(t);
						return;
					}
					if (orig) orig(self, NSSelectorFromString(@"startDeviceMotionUpdatesToQueue:withHandler:"), q, handler);
				}));
			}
			Method mDMStop = class_getInstanceMethod(mmCls, NSSelectorFromString(@"stopDeviceMotionUpdates"));
			if (mDMStop && ![hooked containsObject:[NSValue valueWithPointer:mDMStop]]) {
				[hooked addObject:[NSValue valueWithPointer:mDMStop]];
				void (*orig)(id, SEL) = (void (*)(id, SEL))method_getImplementation(mDMStop);
				method_setImplementation(mDMStop, imp_implementationWithBlock(^(id self) {
					cancel_timer_on(self, &kMotionTimerKey);
					if (orig) orig(self, NSSelectorFromString(@"stopDeviceMotionUpdates"));
				}));
			}
		}

		// 2. CLLocationManager hooks for 100 Hz / 10 Hz GPX 1.1 route playback
		Class clCls = NSClassFromString(@"CLLocationManager");
		if (clCls) {
			Method mLoc = class_getInstanceMethod(clCls, NSSelectorFromString(@"location"));
			if (mLoc && ![hooked containsObject:[NSValue valueWithPointer:mLoc]]) {
				[hooked addObject:[NSValue valueWithPointer:mLoc]];
				id (*orig)(id, SEL) = (id (*)(id, SEL))method_getImplementation(mLoc);
				method_setImplementation(mLoc, imp_implementationWithBlock(^id(id self) {
					simhw_gpx_sample_t g;
					if (simmotion_read_gpx(&g)) {
						id loc = make_cl_location(&g);
						if (loc) return loc;
					}
					return orig ? orig(self, NSSelectorFromString(@"location")) : nil;
				}));
			}
			Method mStartLoc = class_getInstanceMethod(clCls, NSSelectorFromString(@"startUpdatingLocation"));
			if (mStartLoc && ![hooked containsObject:[NSValue valueWithPointer:mStartLoc]]) {
				[hooked addObject:[NSValue valueWithPointer:mStartLoc]];
				void (*orig)(id, SEL) = (void (*)(id, SEL))method_getImplementation(mStartLoc);
				method_setImplementation(mStartLoc, imp_implementationWithBlock(^(id self) {
					if (orig) orig(self, NSSelectorFromString(@"startUpdatingLocation"));
					simhw_gpx_sample_t probe;
					if (!simmotion_read_gpx(&probe)) return;
					cancel_timer_on(self, &kLocTimerKey);
					dispatch_source_t t = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, dispatch_get_main_queue());
					dispatch_source_set_timer(t, dispatch_time(DISPATCH_TIME_NOW, 0), 100 * NSEC_PER_MSEC, 10 * NSEC_PER_MSEC);
					X86SimMotionOwnedTimer* owned = [X86SimMotionOwnedTimer new];
					owned.timer = t;
					__weak id weakSelf = self;
					__weak X86SimMotionOwnedTimer* weakOwned = owned;
					dispatch_source_set_event_handler(t, ^{
						id strongSelf = weakSelf;
						if (!strongSelf) { [weakOwned cancel]; return; }
						simhw_gpx_sample_t g;
						if (!simmotion_read_gpx(&g)) return;
						id loc = make_cl_location(&g);
						if (!loc) return;
						id del = [strongSelf respondsToSelector:NSSelectorFromString(@"delegate")]
							? ((id (*)(id, SEL))objc_msgSend)(strongSelf, NSSelectorFromString(@"delegate")) : nil;
						SEL updSel = NSSelectorFromString(@"locationManager:didUpdateLocations:");
						if (del && [del respondsToSelector:updSel]) {
							((void (*)(id, SEL, id, id))objc_msgSend)(del, updSel, strongSelf, @[ loc ]);
						}
					});
					objc_setAssociatedObject(self, &kLocTimerKey, owned, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
					dispatch_resume(t);
				}));
			}
			Method mStopLoc = class_getInstanceMethod(clCls, NSSelectorFromString(@"stopUpdatingLocation"));
			if (mStopLoc && ![hooked containsObject:[NSValue valueWithPointer:mStopLoc]]) {
				[hooked addObject:[NSValue valueWithPointer:mStopLoc]];
				void (*orig)(id, SEL) = (void (*)(id, SEL))method_getImplementation(mStopLoc);
				method_setImplementation(mStopLoc, imp_implementationWithBlock(^(id self) {
					cancel_timer_on(self, &kLocTimerKey);
					if (orig) orig(self, NSSelectorFromString(@"stopUpdatingLocation"));
				}));
			}
		}
	}
}

__attribute__((visibility("default")))
void simmotion_install_hooks(void) {
	install_motion_location_hooks();
}

__attribute__((visibility("default")))
void simmotion_start(const char* simhw_dir_override) {
	pthread_mutex_lock(&g_motion_mu);
	if (simhw_dir_override && simhw_dir_override[0]) {
		if (strcmp(g_motion_dir, simhw_dir_override) != 0) {
			snprintf(g_motion_dir, sizeof(g_motion_dir), "%s", simhw_dir_override);
			g_cfg_loaded = false;
		}
	}
	reload_if_changed_locked();
	pthread_mutex_unlock(&g_motion_mu);
	install_motion_location_hooks();
}
