// Wave S Virtual Hardware Suite (libsimhw.dylib): unified constructor & late-framework re-hooker.
#import <Foundation/Foundation.h>
#include "simhw_proto.h"
#include <mach-o/dyld.h>
#include <pthread.h>
#include <stdatomic.h>
#include <string.h>

static pthread_mutex_t g_init_mu = PTHREAD_MUTEX_INITIALIZER;
static char g_simhw_root[1024];
static bool g_started;
static atomic_bool g_rehook_scheduled;

static const char* resolve_simhw_dir_locked(const char* override_dir) {
	if (override_dir && override_dir[0]) {
		snprintf(g_simhw_root, sizeof(g_simhw_root), "%s", override_dir);
		return g_simhw_root;
	}
	if (g_simhw_root[0]) return g_simhw_root;
	const char* env = getenv(SIMHW_ENV_DIR);
	if (env && env[0]) {
		snprintf(g_simhw_root, sizeof(g_simhw_root), "%s", env);
		return g_simhw_root;
	}
	const char* home = getenv("HOME");
	if (home && home[0]) {
		snprintf(g_simhw_root, sizeof(g_simhw_root), "%s/tmp/x86sim-simhw", home);
		return g_simhw_root;
	}
	snprintf(g_simhw_root, sizeof(g_simhw_root), "%s", SIMHW_DEFAULT_DIR);
	return g_simhw_root;
}

static void start_all_modules(const char* dir) {
	simcam_start(dir);
	simble_start(dir);
	simstorekit_start(dir);
	simapns_start(dir);
	simauth_start(dir);
	simmotion_start(dir);
}

static void reinstall_all_hooks(void) {
	simcam_install_hooks();
	simble_install_hooks();
	simstorekit_install_hooks();
	simapns_install_hooks();
	simauth_install_hooks();
	simmotion_install_hooks();
}

// Frameworks like AVFoundation, CoreBluetooth, StoreKit, PushKit, CoreMotion, CoreLocation,
// or AuthenticationServices may be loaded lazily via dlopen after constructor time.
// Re-install ONLY idempotent framework hooks — never re-run *_start or reset streams/clocks.
static void simhw_on_image_added(const struct mach_header* mh, intptr_t slide) {
	(void)mh;
	(void)slide;
	bool expected = false;
	if (!atomic_compare_exchange_strong(&g_rehook_scheduled, &expected, true)) return;
	dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
		atomic_store(&g_rehook_scheduled, false);
		reinstall_all_hooks();
	});
}

__attribute__((visibility("default")))
void simhw_start_all(const char* simhw_dir_override) {
	char dir_copy[1024];
	bool first_start = false;
	pthread_mutex_lock(&g_init_mu);
	const char* dir = resolve_simhw_dir_locked(simhw_dir_override);
	snprintf(dir_copy, sizeof(dir_copy), "%s", dir);
	if (!g_started || (simhw_dir_override && simhw_dir_override[0])) {
		g_started = true;
		first_start = true;
	}
	pthread_mutex_unlock(&g_init_mu);

	if (first_start) {
		start_all_modules(dir_copy);
	} else {
		reinstall_all_hooks();
	}
	static dispatch_once_t once;
	dispatch_once(&once, ^{
		_dyld_register_func_for_add_image(simhw_on_image_added);
	});
}

__attribute__((constructor))
static void simhw_auto_init(void) {
	if (getenv("X86SIM_SIMHW_OFF")) return;
	simhw_start_all(NULL);
}
