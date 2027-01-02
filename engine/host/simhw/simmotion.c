// Wave S Virtual Hardware Suite (simmotion): 100 Hz IMU & GPX track sampler
// reading $X86SIM_SIMHW_DIR/motion.json and motion-track.json.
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
static time_t g_cfg_mtime;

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

static void load_track_locked(const char* root) {
	free(g_track);
	g_track = NULL;
	g_track_len = 0;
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
		g_cfg_mtime = 0;
		return;
	}
	if (st.st_mtime == g_cfg_mtime && g_cfg_mtime != 0) return;
	g_cfg_mtime = st.st_mtime;

	char* txt = read_file_text(path);
	if (!txt) {
		g_enabled = false;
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
}

__attribute__((visibility("default")))
void simmotion_start(const char* simhw_dir_override) {
	pthread_mutex_lock(&g_motion_mu);
	if (simhw_dir_override && simhw_dir_override[0]) {
		snprintf(g_motion_dir, sizeof(g_motion_dir), "%s", simhw_dir_override);
	}
	g_cfg_mtime = 0;
	reload_if_changed_locked();
	pthread_mutex_unlock(&g_motion_mu);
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
		// Derive yaw rate (gyro z) and longitudinal accel from 100 Hz GPX delta (dt = 0.01 s).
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
