// Wave S Virtual Hardware Suite (libsimhw.dylib): unified constructor & late-framework re-hooker.
#import <Foundation/Foundation.h>
#include "simhw_proto.h"
#include <mach-o/dyld.h>
#include <stdatomic.h>
#include <string.h>

static char g_simhw_root[1024];
static atomic_bool g_rehook_scheduled;

static const char* resolve_simhw_dir(const char* override_dir) {
	if (override_dir && override_dir[0]) {
		snprintf(g_simhw_root, sizeof(g_simhw_root), "%s", override_dir);
		return g_simhw_root;
	}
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

static void install_all_hooks(const char* dir) {
	simcam_start(dir);
	simble_start(dir);
	simstorekit_start(dir);
	simapns_start(dir);
	simauth_start(dir);
	simmotion_start(dir);
}

// Frameworks like AVFoundation, CoreBluetooth, StoreKit, PushKit, CoreMotion, CoreLocation,
// or AuthenticationServices may be loaded lazily via dlopen after constructor time.
static void simhw_on_image_added(const struct mach_header* mh, intptr_t slide) {
	(void)mh;
	(void)slide;
	bool expected = false;
	if (!atomic_compare_exchange_strong(&g_rehook_scheduled, &expected, true)) return;
	dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
		atomic_store(&g_rehook_scheduled, false);
		if (g_simhw_root[0]) install_all_hooks(g_simhw_root);
	});
}

__attribute__((visibility("default")))
void simhw_start_all(const char* simhw_dir_override) {
	const char* dir = resolve_simhw_dir(simhw_dir_override);
	install_all_hooks(dir);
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
