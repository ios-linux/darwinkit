// Wave S Virtual Hardware Suite (simhw, FEAT-S-HW, #135): shared protocol constants,
// Seam C Mach service registry, and C11 data structures shared between host tools,
// guest shims, and unit tests.
#ifndef X86SIM_SIMHW_PROTO_H
#define X86SIM_SIMHW_PROTO_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#define SIMHW_ENV_DIR "X86SIM_SIMHW_DIR"
#define SIMHW_DEFAULT_DIR "/tmp/x86sim-simhw"

// File layout inside $X86SIM_SIMHW_DIR
#define SIMHW_FILE_CAM_JSON       "cam.json"
#define SIMHW_FILE_BLE_JSON       "ble.json"
#define SIMHW_FILE_APNS_QUEUE     "apns-queue.jsonl"
#define SIMHW_FILE_AUTH_JSON      "auth.json"
#define SIMHW_FILE_AUTH_CERTS_DIR "auth-certs"
#define SIMHW_FILE_MOTION_JSON    "motion.json"
#define SIMHW_FILE_MOTION_TRACK   "motion-track.json"
#define SIMHW_FILE_STOREKIT_CERT  "storekit/StoreKitTestCertificate.der"
#define SIMHW_FILE_STOREKIT_STATE "storekit/storekit-local.json"

// Seam C contract (simhw <-> simstubd): real iOS Simulator Mach services that MUST stay live
// (never parked by simstubd) when <device>/simhw.json is present.
#define SIMHW_MACH_STOREKITD      "com.apple.storekitd"
#define SIMHW_MACH_BLUETOOTHD     "com.apple.bluetoothd"
#define SIMHW_MACH_APSD           "com.apple.apsd"
#define SIMHW_MACH_LOCATIOND      "com.apple.locationd"
#define SIMHW_MACH_USERNOTIFD     "com.apple.usernotificationsd"
#define SIMHW_MACH_COREAUTH       "com.apple.CoreAuthentication.daemon"
#define SIMHW_MACH_LOCALAUTH_UI   "com.apple.LocalAuthenticationUIService"
#define SIMHW_MACH_CAMERACAPTURED "com.apple.cameracaptured"
#define SIMHW_MACH_CMIO_REG       "com.apple.cmio.registerassistantservice"
#define SIMHW_MACH_EP_CAM         "com.x86sim.simhw.cam"
#define SIMHW_MACH_EP_BLE         "com.x86sim.simhw.ble"
#define SIMHW_MACH_EP_STOREKIT    "com.x86sim.simhw.storekit"
#define SIMHW_MACH_EP_APNS        "com.x86sim.simhw.apns"
#define SIMHW_MACH_EP_AUTH        "com.x86sim.simhw.auth"
#define SIMHW_MACH_EP_MOTION      "com.x86sim.simhw.motion"

typedef struct simhw_imu_sample {
	double t_s;
	double accel[3];         // G (resting portrait: 0, -1, 0)
	double gyro[3];          // rad/s
	double mag[3];           // microtesla
	double attitude_quat[4]; // x, y, z, w
} simhw_imu_sample_t;

typedef struct simhw_gpx_point {
	double lat;
	double lon;
	double ele;
	double t_s;
} simhw_gpx_point_t;

typedef struct simhw_gpx_sample {
	double t_s;
	double lat;
	double lon;
	double ele;
	double speed_mps;
	double bearing_deg;
} simhw_gpx_sample_t;

#ifdef __cplusplus
extern "C" {
#endif

void simhw_start_all(const char* simhw_dir_override);
void simcam_start(const char* simhw_dir_override);
void simble_start(const char* simhw_dir_override);
void simstorekit_start(const char* simhw_dir_override);
void simapns_start(const char* simhw_dir_override);
void simauth_start(const char* simhw_dir_override);
void simmotion_start(const char* simhw_dir_override);

// Idempotent hook re-installers invoked on late dyld image loads without resetting
// runtime state, sequence counters, GPX playback clocks, or ARC directory globals.
void simcam_install_hooks(void);
void simble_install_hooks(void);
void simstorekit_install_hooks(void);
void simapns_install_hooks(void);
void simauth_install_hooks(void);
void simmotion_install_hooks(void);

bool simmotion_read_imu(simhw_imu_sample_t* out);
bool simmotion_read_gpx(simhw_gpx_sample_t* out);

#ifdef __cplusplus
}
#endif

#endif // X86SIM_SIMHW_PROTO_H
