// x86Sim: libsimaudio.dylib, the simulator's audio devices on a Linux host.
//
// On a Mac the simulator's CoreAudio is only a HAL *client*: HALC_ProxySystem looks up the host's coreaudiod
// (bootstrap_look_up2 "com.apple.audio.audiohald", forwarded by launchd_sim to the Mac's bootstrap) and every
// device, IOProc and IO cycle is the Mac's (AudioHardwareStartServer is an empty stub in the simulator's
// CoreAudio). Linux has no coreaudiod and its MIG protocol is private, so this library stands in for the host HAL
// inside each process instead: it interposes CoreAudio's public HAL API (AudioObject*, AudioDevice*, the only
// entry points AudioToolbox/AVFAudio use) and presents one output and one input device. Their IO
// thread runs the clients' IOProcs on a clock and moves PCM over a Unix socket to x86sim-ctl simaudio on Linux,
// which plays it on PipeWire/PulseAudio (pw-cat) and records the microphone from there.
// It is the whole HAL of the process: nothing falls through to CoreAudio's own HAL client (HALC), which has no server
// here and answered every call with "[AMCP] HALC_ProxyObjectMap::_CreateSystemObject: there is no system object" (once a
// second, its retry) and no objects. Callers inside the dyld shared cache reach these replacements too: every CoreAudio
// export another cache image uses (all of them public HAL API, the deprecated AudioDevice/AudioHardware*Property ones
// included) has patch-table entries, and dyld rebinds those uses to an inserted library's __interpose tuples.
//
// Socket: $X86SIM_AUDIO_SOCKET (Darling path). Per stream one connection: a 16-byte header
//   "x86A" | u32 direction (0 output, 1 input) | u32 sample rate | u32 channels
// then raw float32 interleaved frames (output: sim -> Linux; input: Linux -> sim).
// Linked flat-namespace with weak references: a process that does not load CoreAudio is left untouched.
// X86SIM_AUDIO_LOG=1: log calls on our objects and unknown properties to stderr.
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sys/file.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <mach/mach_time.h>
#include <dispatch/dispatch.h>
#include <Block.h>
#include <CoreFoundation/CoreFoundation.h>
#include <os/object.h>
#include <os/workgroup.h>

typedef int32_t OSStatus;
typedef uint32_t UInt32;
typedef uint32_t AudioObjectID;
typedef struct { UInt32 mSelector, mScope, mElement; } AudioObjectPropertyAddress;
typedef struct { double mSampleRate; UInt32 mFormatID, mFormatFlags, mBytesPerPacket, mFramesPerPacket, mBytesPerFrame,
	mChannelsPerFrame, mBitsPerChannel, mReserved; } ASBD;
typedef struct { double mMinimum, mMaximum; } AudioValueRange;
typedef struct { ASBD mFormat; AudioValueRange mSampleRateRange; } ASRD;
typedef struct { UInt32 mNumberChannels, mDataByteSize; void* mData; } AudioBuffer;
typedef struct { UInt32 mNumberBuffers; AudioBuffer mBuffers[1]; } AudioBufferList;
typedef struct { int16_t mSubframes, mSubframeDivisor; UInt32 mCounter, mType, mFlags; int16_t mHours, mMinutes,
	mSeconds, mFrames; } SMPTETime;
typedef struct { double mSampleTime; uint64_t mHostTime; double mRateScalar; uint64_t mWordClockTime; SMPTETime mSMPTETime;
	UInt32 mFlags, mReserved; } AudioTimeStamp;
typedef OSStatus (*AudioObjectPropertyListenerProc)(AudioObjectID, UInt32, const AudioObjectPropertyAddress*, void*);
typedef void (^AudioObjectPropertyListenerBlock)(UInt32, const AudioObjectPropertyAddress*);
typedef OSStatus (*AudioDeviceIOProc)(AudioObjectID, const AudioTimeStamp*, const AudioBufferList*, const AudioTimeStamp*,
	AudioBufferList*, const AudioTimeStamp*, void*);
typedef void (^AudioDeviceIOBlock)(const AudioTimeStamp*, const AudioBufferList*, const AudioTimeStamp*, AudioBufferList*,
	const AudioTimeStamp*);
typedef AudioDeviceIOProc AudioDeviceIOProcID;

#define FCC(s) ((UInt32)(s)[0] << 24 | (UInt32)(s)[1] << 16 | (UInt32)(s)[2] << 8 | (UInt32)(s)[3])
enum { kSys = 1, kOutDev = 0x5801, kInDev = 0x5802, kOutStream = 0x5803, kInStream = 0x5804, kOutAgg = 0x5805, kInAgg = 0x5806, kIOAgg = 0x5807 };
#define ERR_UNKNOWN FCC("who?")
#define ERR_SIZE FCC("!siz")
#define ERR_OBJ FCC("!obj")
#define ERR_UNSUP FCC("unop")
#define ERR_ILLEGAL FCC("nope")
#define ERR_NOTRUNNING FCC("stop")
#define ERR_DEV FCC("!dev")
#define TS_SAMPLE 1
#define TS_HOST 2
#define TS_RATE 4

// ---- the original entry points (weak: absent when the process has no CoreAudio) ----
#define W __attribute__((weak_import))
extern OSStatus AudioObjectGetPropertyData(AudioObjectID, const AudioObjectPropertyAddress*, UInt32, const void*, UInt32*, void*) W;
extern OSStatus AudioObjectGetPropertyDataSize(AudioObjectID, const AudioObjectPropertyAddress*, UInt32, const void*, UInt32*) W;
extern Boolean AudioObjectHasProperty(AudioObjectID, const AudioObjectPropertyAddress*) W;
extern OSStatus AudioObjectIsPropertySettable(AudioObjectID, const AudioObjectPropertyAddress*, Boolean*) W;
extern OSStatus AudioObjectSetPropertyData(AudioObjectID, const AudioObjectPropertyAddress*, UInt32, const void*, UInt32, const void*) W;
extern OSStatus AudioObjectAddPropertyListener(AudioObjectID, const AudioObjectPropertyAddress*, AudioObjectPropertyListenerProc, void*) W;
extern OSStatus AudioObjectAddPropertyListenerInternal(AudioObjectID, const AudioObjectPropertyAddress*, AudioObjectPropertyListenerProc, void*, uintptr_t) W;
extern OSStatus AudioObjectRemovePropertyListener(AudioObjectID, const AudioObjectPropertyAddress*, AudioObjectPropertyListenerProc, void*) W;
extern OSStatus AudioObjectAddPropertyListenerBlock(AudioObjectID, const AudioObjectPropertyAddress*, dispatch_queue_t, AudioObjectPropertyListenerBlock) W;
extern OSStatus AudioObjectRemovePropertyListenerBlock(AudioObjectID, const AudioObjectPropertyAddress*, dispatch_queue_t, AudioObjectPropertyListenerBlock) W;
extern Boolean AudioObjectExists(AudioObjectID) W;
extern void AudioObjectShow(AudioObjectID) W;
extern OSStatus AudioDeviceCreateIOProcID(AudioObjectID, AudioDeviceIOProc, void*, AudioDeviceIOProcID*) W;
extern OSStatus AudioDeviceCreateIOProcIDWithBlock(AudioDeviceIOProcID*, AudioObjectID, dispatch_queue_t, AudioDeviceIOBlock) W;
extern OSStatus AudioDeviceDestroyIOProcID(AudioObjectID, AudioDeviceIOProcID) W;
extern OSStatus AudioDeviceStart(AudioObjectID, AudioDeviceIOProcID) W;
extern OSStatus AudioDeviceStartAtTime(AudioObjectID, AudioDeviceIOProcID, AudioTimeStamp*, UInt32) W;
extern OSStatus AudioDeviceStop(AudioObjectID, AudioDeviceIOProcID) W;
extern OSStatus AudioDeviceGetCurrentTime(AudioObjectID, AudioTimeStamp*) W;
extern OSStatus AudioDeviceTranslateTime(AudioObjectID, const AudioTimeStamp*, AudioTimeStamp*) W;
extern OSStatus AudioDeviceGetNearestStartTime(AudioObjectID, AudioTimeStamp*, UInt32) W;
extern OSStatus AudioHardwareCreateAggregateDevice(CFDictionaryRef, AudioObjectID*) W;
extern OSStatus AudioHardwareDestroyAggregateDevice(AudioObjectID) W;
// the deprecated API (AudioToolbox, CoreMedia, ... in the cache still call some of it)
extern OSStatus AudioDeviceGetProperty(AudioObjectID, UInt32, Boolean, UInt32, UInt32*, void*) W;
extern OSStatus AudioDeviceGetPropertyInfo(AudioObjectID, UInt32, Boolean, UInt32, UInt32*, Boolean*) W;
extern OSStatus AudioDeviceSetProperty(AudioObjectID, const AudioTimeStamp*, UInt32, Boolean, UInt32, UInt32, const void*) W;
extern OSStatus AudioHardwareGetProperty(UInt32, UInt32*, void*) W;
extern OSStatus AudioHardwareGetPropertyInfo(UInt32, UInt32*, Boolean*) W;
extern OSStatus AudioHardwareSetProperty(UInt32, UInt32, const void*) W;
extern OSStatus AudioDeviceAddPropertyListener(AudioObjectID, UInt32, Boolean, UInt32, void*, void*) W;
extern OSStatus AudioDeviceRemovePropertyListener(AudioObjectID, UInt32, Boolean, UInt32, void*) W;
extern OSStatus AudioHardwareAddPropertyListener(UInt32, void*, void*) W;
extern OSStatus AudioHardwareRemovePropertyListener(UInt32, void*) W;
extern OSStatus AudioDeviceAddIOProc(AudioObjectID, AudioDeviceIOProc, void*) W;
extern OSStatus AudioDeviceRemoveIOProc(AudioObjectID, AudioDeviceIOProc) W;
extern OSStatus AudioDeviceDuck(AudioObjectID, float, const AudioTimeStamp*, float) W;
extern OSStatus AudioHardwareUnload(void) W;

static int logon;
#define LOG(...) do { if (logon) { fprintf(stderr, "simaudio[%d]: ", getpid()); fprintf(stderr, __VA_ARGS__); fputc('\n', stderr); } } while (0)
static const char* fcc(UInt32 v, char* b) { for (int i = 0; i < 4; i++) { char c = (char)(v >> (24 - 8 * i)); b[i] = c >= 32 && c < 127 ? c : '.'; } b[4] = 0; return b; }

// The HAL client's start, as CoreAudio's own does it at the first HAL call of a process (HALSystem::InitializeDevices ->
// Create_HALC_ShellPlugIn): the shell plug-in registers its instance with CFPlugInAddInstanceForFactory, passing the
// HAL plug-in *type* UUID (F8BB1C28-BAE8-11D6-9C31-00039315CD46), for which no factory exists, so CoreFoundation logs
// "[plugin] AddInstanceForFactory: No factory registered for id ..." in every process that uses audio on Apple's
// simulator. CoreAudio's HAL client is never started here (it has no server), so this is that one call of its start.
static pthread_once_t halonce = PTHREAD_ONCE_INIT;
static void halstart(void) {
	CFUUIDRef t = CFUUIDGetConstantUUIDWithBytes(NULL, 0xF8, 0xBB, 0x1C, 0x28, 0xBA, 0xE8, 0x11, 0xD6, 0x9C, 0x31, 0x00, 0x03,
		0x93, 0x15, 0xCD, 0x46);
	CFPlugInAddInstanceForFactory(t);
}
#define HAL() pthread_once(&halonce, halstart)
static int ours(AudioObjectID o) { return o == kOutDev || o == kInDev || o == kOutStream || o == kInStream || o == kOutAgg || o == kInAgg || o == kIOAgg; }
// a device object: one of ours, or the aggregate over it (my_CreateAggregateDevice)
static int isagg(AudioObjectID o) { return o == kOutAgg || o == kInAgg || o == kIOAgg; }

// ---- device state ----
#define MAXPROCS 8
struct ioproc { AudioDeviceIOProc proc; void* data; AudioDeviceIOBlock block; dispatch_queue_t queue; int running; int id; int duplex; };
struct dev {
	AudioObjectID id, stream; int input; UInt32 channels;
	double rate; UInt32 frames;
	struct ioproc procs[MAXPROCS];
	pthread_t thread; int threadrun;
	pthread_t reader_thread; int reader_run;
	int sock;                     // Linux connection
	int active_lock_fd;           // flock'd marker for RunningBoard active-audio gating (output only)
	uint64_t t0; double sample0;  // host time at sample time sample0 (anchor of the clock)
	double cur_sample;            // continuous sample cursor across dynamic frame-size changes
	float* ring; size_t ringcap, ringr, ringw;   // input: frames read from Linux
	uint8_t* out_pend; size_t out_pend_cap, out_pend_off, out_pend_len; // partial O_NONBLOCK output frame tail
	int in_io;                    // non-zero while iothread is invoking IOProcs
	pthread_t io_tid;             // thread id owning current in_io cycle (avoids DestroyIOProcID self-deadlock)
	pthread_cond_t io_cond;       // signalled when an IO cycle finishes (guards DestroyIOProcID)
	pthread_mutex_t lock;
	float volume; int mute;
	float appvol; int appmute;    // the process's own volume / mute ('appv' / 'appm', AudioSession sets it from sim_volume)
};
static struct dev devs[2] = {
	{ kOutDev, kOutStream, 0, 2, 48000, 512, .sock = -1, .active_lock_fd = -1, .io_cond = PTHREAD_COND_INITIALIZER, .lock = PTHREAD_MUTEX_INITIALIZER, .volume = 1, .appvol = 1 },
	{ kInDev, kInStream, 1, 1, 48000, 512, .sock = -1, .active_lock_fd = -1, .io_cond = PTHREAD_COND_INITIALIZER, .lock = PTHREAD_MUTEX_INITIALIZER, .volume = 1, .appvol = 1 },
};
static struct dev* devof(AudioObjectID o) {
	if (o == kOutDev || o == kOutStream || o == kOutAgg || o == kIOAgg) return &devs[0];
	if (o == kInDev || o == kInStream || o == kInAgg) return &devs[1];
	return NULL;
}
static int nextprocid = 1;
// kAudioDevicePropertyIOThreadOSWorkgroup ('oswg'): the IO thread's workgroup, one per device, made once. AudioToolbox's
// out-of-process AU host (AUOOPWorkgroupManager_AddRemoteIOWorkgroup) copies its port for its own render threads:
// unanswered, it took the port of a NULL workgroup and libdispatch trapped (AVAudioEngine output, PHASE).
// os_workgroup_interval_create is libdispatch's private constructor (its header is not in every SDK).
extern void* x86sim_wg_interval_create(const char* name, uint32_t clock, void* attr) __asm__("_os_workgroup_interval_create");
static os_workgroup_t devwg[2];
static pthread_mutex_t wglock = PTHREAD_MUTEX_INITIALIZER;
static os_workgroup_t dev_workgroup(int input) {
	pthread_mutex_lock(&wglock);
	if (!devwg[input]) {
		struct os_workgroup_attr_opaque_s attr;
		memset(&attr, 0, sizeof(attr));
		attr.sig = _OS_WORKGROUP_ATTR_SIG_DEFAULT_INIT;
		devwg[input] = (os_workgroup_t)x86sim_wg_interval_create(input ? "x86sim audio input" : "x86sim audio output",
			32 /* OS_CLOCK_MACH_ABSOLUTE_TIME */, &attr);
	}
	os_workgroup_t wg = devwg[input];
	pthread_mutex_unlock(&wglock);
	return wg;
}
// Platforms 2: the composition of the last aggregate answered with each device (my_CreateAggregateDevice), for 'acom';
// [2]: the duplex one (kIOAgg: microphone and speaker)
static CFDictionaryRef aggdesc[3];
static int aggindex(AudioObjectID o) { return o == kIOAgg ? 2 : o == kInAgg; }
static pthread_mutex_t agglock = PTHREAD_MUTEX_INITIALIZER;

static double ticks_per_sec;
static void timebase(void) {
	if (ticks_per_sec) return;
	mach_timebase_info_data_t tb; mach_timebase_info(&tb);
	ticks_per_sec = 1e9 * tb.denom / tb.numer;
}

// ---- listeners ----
#define MAXL 64
struct listener { AudioObjectID obj; AudioObjectPropertyAddress addr; AudioObjectPropertyListenerProc proc; void* data;
	AudioObjectPropertyListenerBlock block; dispatch_queue_t queue; int used; };
static struct listener listeners[MAXL];
static pthread_mutex_t llock = PTHREAD_MUTEX_INITIALIZER;
static int addrmatch(const AudioObjectPropertyAddress* l, UInt32 sel) {
	return l->mSelector == sel || l->mSelector == FCC("****");
}
static void notify(AudioObjectID obj, UInt32 sel, UInt32 scope) {
	AudioObjectPropertyAddress a = { sel, scope, 0 };
	pthread_mutex_lock(&llock);
	for (int i = 0; i < MAXL; i++) {
		struct listener* l = &listeners[i];
		if (!l->used || l->obj != obj || !addrmatch(&l->addr, sel)) continue;
		if (l->proc) {
			AudioObjectPropertyListenerProc p = l->proc; void* d = l->data;
			dispatch_async(dispatch_get_global_queue(0, 0), ^{ AudioObjectPropertyAddress aa = a; p(obj, 1, &aa, d); });
		} else if (l->block) {
			AudioObjectPropertyListenerBlock b = l->block;
			dispatch_async(l->queue ? l->queue : dispatch_get_global_queue(0, 0), ^{ AudioObjectPropertyAddress aa = a; b(1, &aa); });
		}
	}
	pthread_mutex_unlock(&llock);
}

// ---- Linux connection ----
static int write_all_eintr(int fd, const void* data, size_t len) {
	const uint8_t* p = (const uint8_t*)data;
	while (len > 0) {
		ssize_t w = write(fd, p, len);
		if (w < 0) {
			if (errno == EINTR) continue;
			return -1;
		}
		if (w == 0) return -1;
		p += (size_t)w;
		len -= (size_t)w;
	}
	return 0;
}

static int connect_linux(struct dev* d) {
	const char* path = getenv("X86SIM_AUDIO_SOCKET");
	if (!path || !*path) return -1;
	int s = socket(AF_UNIX, SOCK_STREAM, 0);
	if (s < 0) return -1;
	int one = 1;
	if (setsockopt(s, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof(one)) != 0) {
		LOG("SO_NOSIGPIPE: %s", strerror(errno));
		close(s);
		return -1;
	}
	struct sockaddr_un a = { 0 }; a.sun_family = AF_UNIX;
	snprintf(a.sun_path, sizeof(a.sun_path), "%s", path);
	if (connect(s, (struct sockaddr*)&a, sizeof(a)) != 0) { LOG("connect %s: %s", path, strerror(errno)); close(s); return -1; }
	uint32_t hdr[4] = { 0, (uint32_t)d->input, (uint32_t)d->rate, d->channels };
	memcpy(hdr, "x86A", 4);
	if (write_all_eintr(s, hdr, sizeof(hdr)) != 0) { close(s); return -1; }
	if (!d->input) {
		int fl = fcntl(s, F_GETFL);
		if (fl >= 0) fcntl(s, F_SETFL, fl | O_NONBLOCK);
	}
	LOG("%s stream to Linux: %.0f Hz, %u ch", d->input ? "input" : "output", d->rate, d->channels);
	return s;
}

static void* input_reader(void* arg) {
	struct dev* d = arg;
	pthread_mutex_lock(&d->lock);
	int s = d->sock;
	size_t frame_bytes = (size_t)(d->channels ? d->channels : 1u) * sizeof(float);
	if (frame_bytes > 64u) frame_bytes = sizeof(float);
	pthread_mutex_unlock(&d->lock);
	uint8_t raw[4096 + 64];
	size_t carry = 0;
	for (;;) {
		ssize_t n;
		do {
			n = read(s, raw + carry, sizeof(raw) - carry);
		} while (n < 0 && errno == EINTR);
		if (n <= 0) break;
		size_t total = carry + (size_t)n;
		size_t aligned = (total / frame_bytes) * frame_bytes;
		size_t nf = aligned / sizeof(float);
		if (nf > 0) {
			pthread_mutex_lock(&d->lock);
			if (d->ring && d->ringcap > 0) {
				for (size_t i = 0; i < nf; i++) {
					float sample;
					memcpy(&sample, raw + i * sizeof(float), sizeof(float));
					d->ring[d->ringw % d->ringcap] = sample;
					d->ringw++;
					if (d->ringw - d->ringr > d->ringcap) d->ringr = d->ringw - d->ringcap;
				}
			}
			pthread_mutex_unlock(&d->lock);
		}
		carry = total - aligned;
		if (carry > 0) memmove(raw, raw + aligned, carry);
	}
	return NULL;
}

// ---- IO thread ----
static int anyrunning_locked(struct dev* d) { for (int i = 0; i < MAXPROCS; i++) if (d->procs[i].running) return 1; return 0; }
static int anyduplex_locked(struct dev* d) { for (int i = 0; i < MAXPROCS; i++) if (d->procs[i].running && d->procs[i].duplex) return 1; return 0; }
static int anyrunning(struct dev* d) { pthread_mutex_lock(&d->lock); int r = anyrunning_locked(d); pthread_mutex_unlock(&d->lock); return r; }
static int anyduplex(struct dev* d) { pthread_mutex_lock(&d->lock); int r = anyduplex_locked(d); pthread_mutex_unlock(&d->lock); return r; }
// x86Sim: the duplex aggregate (kIOAgg: AURemoteIO with input and output, AVAudioRecorder / AVAudioEngine's input node /
// AudioQueue input in .playAndRecord) runs its IOProcs on the output's IO thread with the microphone's frames as input:
// the input device's Linux stream and ring run without its own IO thread while a duplex IOProc runs
static int dupcap;

static void input_stream_start(struct dev* in) {
	pthread_mutex_lock(&in->lock);
	if (!in->ring) {
		in->ringcap = 48000 * 2;
		in->ring = calloc(in->ringcap, sizeof(float));
	}
	if (in->reader_run) {
		pthread_mutex_unlock(&in->lock);
		return;
	}
	in->ringr = in->ringw = 0;
	int s = connect_linux(in);
	if (s >= 0) {
		in->sock = s;
		if (pthread_create(&in->reader_thread, NULL, input_reader, in) == 0) {
			in->reader_run = 1;
		} else {
			close(s);
			in->sock = -1;
		}
	}
	pthread_mutex_unlock(&in->lock);
}

static void input_stream_stop_if_unused(struct dev* in) {
	pthread_mutex_lock(&in->lock);
	if (in->threadrun || dupcap || !in->reader_run) {
		pthread_mutex_unlock(&in->lock);
		return;
	}
	int s = in->sock;
	pthread_t rt = in->reader_thread;
	in->reader_run = 0;
	in->sock = -1;
	if (s >= 0) shutdown(s, SHUT_RDWR);
	pthread_mutex_unlock(&in->lock);
	pthread_join(rt, NULL);
	if (s >= 0) close(s);
}

static void capture_start(void) {
	struct dev* in = &devs[1];
	pthread_mutex_lock(&in->lock);
	dupcap = 1;
	pthread_mutex_unlock(&in->lock);
	input_stream_start(in);
}
static void capture_stop(void) {
	struct dev* in = &devs[1];
	pthread_mutex_lock(&in->lock);
	if (!dupcap) { pthread_mutex_unlock(&in->lock); return; }
	dupcap = 0;
	pthread_mutex_unlock(&in->lock);
	input_stream_stop_if_unused(in);
}
// up to n samples of the microphone's ring into buf (the rest silence)
static void ring_read(struct dev* in, float* buf, size_t n) {
	memset(buf, 0, n * 4);
	pthread_mutex_lock(&in->lock);
	if (!in->ring || in->ringcap == 0) { pthread_mutex_unlock(&in->lock); return; }
	size_t avail = in->ringw - in->ringr;
	// keep the latency bounded: skip what piled up beyond two buffers (aligned to channels)
	size_t ch = in->channels ? in->channels : 1u;
	if (avail > n * 3) {
		size_t keep = ((n * 2) / ch) * ch;
		in->ringr = in->ringw - keep;
		avail = keep;
	}
	for (size_t i = 0; i < n && i < avail; i++) buf[i] = in->ring[(in->ringr + i) % in->ringcap] * (in->mute ? 0 : in->volume);
	in->ringr += n < avail ? n : avail;
	pthread_mutex_unlock(&in->lock);
}

static void stamp_from(double sample0, uint64_t t0, double rate, double sample, AudioTimeStamp* t) {
	memset(t, 0, sizeof(*t));
	t->mSampleTime = sample;
	double delta = sample - sample0;
	if (delta < 0.0) delta = 0.0;
	double r = rate > 0.0 ? rate : 48000.0;
	t->mHostTime = t0 + (uint64_t)(delta / r * ticks_per_sec);
	t->mRateScalar = 1.0;
	t->mFlags = TS_SAMPLE | TS_HOST | TS_RATE;
}

static void stamp(struct dev* d, double sample, AudioTimeStamp* t) {
	pthread_mutex_lock(&d->lock);
	double sample0 = d->sample0;
	uint64_t t0 = d->t0;
	double rate = d->rate;
	pthread_mutex_unlock(&d->lock);
	stamp_from(sample0, t0, rate, sample, t);
}

static void audio_lock_acquire(struct dev* d);
static void audio_lock_release(struct dev* d);

// Writes a full float32 PCM frame buffer to a non-blocking Unix stream socket without
// ever tearing a frame boundary. If a previous cycle left a partial frame tail, flushes
// the tail first and drops the new whole frame on EAGAIN rather than interleaving bytes.
static void output_write_framed(struct dev* d, const float* mix, size_t bytes) {
	if (d->sock < 0) {
		d->out_pend_off = 0;
		d->out_pend_len = 0;
		d->sock = connect_linux(d);
	}
	if (d->sock < 0) return;

	if (d->out_pend_len > 0) {
		while (d->out_pend_off < d->out_pend_len) {
			ssize_t w;
			do {
				w = write(d->sock, d->out_pend + d->out_pend_off, d->out_pend_len - d->out_pend_off);
			} while (w < 0 && errno == EINTR);
			if (w > 0) {
				d->out_pend_off += (size_t)w;
			} else if (w < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
				// Still congested on the prior partial frame; drop this whole frame cleanly.
				return;
			} else {
				close(d->sock);
				d->sock = -1;
				d->out_pend_off = 0;
				d->out_pend_len = 0;
				return;
			}
		}
		d->out_pend_off = 0;
		d->out_pend_len = 0;
	}

	const uint8_t* src = (const uint8_t*)mix;
	size_t sent = 0;
	while (sent < bytes) {
		ssize_t w;
		do {
			w = write(d->sock, src + sent, bytes - sent);
		} while (w < 0 && errno == EINTR);
		if (w > 0) {
			sent += (size_t)w;
		} else if (w < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
			if (sent == 0) {
				// Whole frame dropped before any byte was written -> stream stays frame-aligned.
				return;
			}
			// Partial frame written -> buffer exact remaining bytes to complete on next tick.
			size_t rem = bytes - sent;
			if (rem > d->out_pend_cap) {
				uint8_t* nb = realloc(d->out_pend, rem);
				if (!nb) {
					close(d->sock);
					d->sock = -1;
					d->out_pend_off = 0;
					d->out_pend_len = 0;
					return;
				}
				d->out_pend = nb;
				d->out_pend_cap = rem;
			}
			memcpy(d->out_pend, src + sent, rem);
			d->out_pend_off = 0;
			d->out_pend_len = rem;
			return;
		} else {
			close(d->sock);
			d->sock = -1;
			d->out_pend_off = 0;
			d->out_pend_len = 0;
			return;
		}
	}
}

static void* iothread(void* arg) {
	struct dev* d = arg;
	pthread_setname_np(d->input ? "com.x86sim.simaudio.input" : "com.x86sim.simaudio.output");
	// x86Sim: a time-constraint thread as the HAL's IO thread would be
	struct sched_param sp = { .sched_priority = 47 }; pthread_setschedparam(pthread_self(), SCHED_RR, &sp);
	UInt32 ch = d->channels;
	float *mix = NULL, *buf = NULL, *in = NULL, *din = NULL; size_t cap = 0, dcap = 0;
	uint64_t silent_frames = 0;
	pthread_mutex_lock(&d->lock);
	d->cur_sample = d->sample0;
	pthread_mutex_unlock(&d->lock);
	while (1) {
		pthread_mutex_lock(&d->lock);
		int run = d->threadrun;
		UInt32 frames = d->frames;
		double rate = d->rate;
		double sample = d->cur_sample;
		double sample0 = d->sample0;
		uint64_t t0 = d->t0;
		pthread_mutex_unlock(&d->lock);
		if (!run) break;
		size_t need = (size_t)frames * ch;
		if (need > cap) {
			cap = need;
			mix = realloc(mix, cap * 4);
			buf = realloc(buf, cap * 4);
			in = realloc(in, cap * 4);
		}
		AudioTimeStamp now, intime, outtime;
		stamp_from(sample0, t0, rate, sample, &now);
		uint64_t wake = now.mHostTime + (uint64_t)(frames / rate * ticks_per_sec);
		mach_wait_until(wake);
		pthread_mutex_lock(&d->lock);
		run = d->threadrun;
		if (!run) { pthread_mutex_unlock(&d->lock); break; }
		sample0 = d->sample0;
		t0 = d->t0;
		rate = d->rate;
		struct ioproc snap[MAXPROCS];
		int nsnap = 0;
		for (int i = 0; i < MAXPROCS; i++) {
			if (!d->procs[i].running) continue;
			snap[nsnap] = d->procs[i];
			if (snap[nsnap].block) snap[nsnap].block = Block_copy(snap[nsnap].block);
			nsnap++;
		}
		d->io_tid = pthread_self();
		d->in_io = 1;
		pthread_mutex_unlock(&d->lock);

		stamp_from(sample0, t0, rate, sample + frames, &now);
		stamp_from(sample0, t0, rate, sample, &intime);
		stamp_from(sample0, t0, rate, sample + 2.0 * frames, &outtime);
		memset(mix, 0, need * 4);
		AudioBufferList inl = { 1, { { ch, (UInt32)(need * 4), in } } };
		if (d->input) ring_read(d, in, need);
		// the duplex aggregate's input: the microphone's frames for this cycle (its own channel count)
		UInt32 dch = devs[1].channels; size_t dneed = (size_t)frames * dch;
		AudioBufferList dinl = { 1, { { dch, (UInt32)(dneed * 4), NULL } } };
		int have_duplex = 0;
		for (int i = 0; i < nsnap; i++) if (snap[i].duplex) { have_duplex = 1; break; }
		if (!d->input && have_duplex && devs[1].ring) {
			if (dneed > dcap) { dcap = dneed; din = realloc(din, dcap * 4); }
			ring_read(&devs[1], din, dneed);
			dinl.mBuffers[0].mData = din;
		}
		for (int i = 0; i < nsnap; i++) {
			struct ioproc* p = &snap[i];
			AudioBufferList outl = { 1, { { ch, (UInt32)(need * 4), buf } } };
			memset(buf, 0, need * 4);
			const AudioBufferList* ip = d->input ? &inl : p->duplex && dinl.mBuffers[0].mData ? &dinl : NULL;
			AudioBufferList* op = d->input ? NULL : &outl;
			static AudioBufferList empty = { 0 };
			if (!ip) ip = &empty;
			if (!op) op = (AudioBufferList*)&empty;
			if (p->proc) p->proc(p->duplex ? kIOAgg : d->id, &now, ip, &intime, op, &outtime, p->data);
			else if (p->block) p->block(&now, ip, &intime, op, &outtime);
			if (p->block) Block_release(p->block);
			if (!d->input) for (size_t k = 0; k < need; k++) mix[k] += buf[k];
		}
		pthread_mutex_lock(&d->lock);
		d->in_io = 0;
		int still_run = d->threadrun;
		pthread_cond_broadcast(&d->io_cond);
		pthread_mutex_unlock(&d->lock);

		if (!d->input && still_run) {
			// CoreAudio's in-process AQMEIO_HAL keeps the output IOProc pumping all-zero PCM
			// across AVAudioEngine.stop()/reset()/AVAudioSession.setActive(false). Release the
			// RunningBoard active-audio flock after 2.0s of pure silence and re-acquire immediately
			// when non-zero audio resumes, so paused background-audio apps suspend cleanly.
			int active_pcm = 0;
			for (size_t k = 0; k < need; k++) {
				float v = mix[k];
				if (v > 1e-6f || v < -1e-6f) { active_pcm = 1; break; }
			}
			if (active_pcm) {
				silent_frames = 0;
				if (d->active_lock_fd < 0) audio_lock_acquire(d);
			} else {
				silent_frames += frames;
				uint64_t silence_limit = (uint64_t)(2.0 * rate);
				if (silence_limit < (uint64_t)frames) silence_limit = (uint64_t)frames;
				if (silent_frames >= silence_limit && d->active_lock_fd >= 0) {
					audio_lock_release(d);
				}
			}
			float g = d->mute || d->appmute ? 0 : d->volume * d->appvol;
			if (g != 1) for (size_t k = 0; k < need; k++) mix[k] *= g;
			pthread_mutex_lock(&d->lock);
			if (d->threadrun) output_write_framed(d, mix, need * 4);
			pthread_mutex_unlock(&d->lock);
		}
		double next_sample = sample + (double)frames;
		// fell far behind (the process was stopped, e.g. in a debugger): restart the clock
		uint64_t after = mach_absolute_time();
		pthread_mutex_lock(&d->lock);
		d->cur_sample = next_sample;
		if (after > wake + (uint64_t)(0.5 * ticks_per_sec)) {
			d->sample0 = next_sample;
			d->t0 = after;
		}
		pthread_mutex_unlock(&d->lock);
	}
	if (!d->input) {
		// Ensure output socket FD is closed even if dev_stop() was called from inside an IOProc
		// on this thread (where dev_stop() detached instead of joining).
		pthread_mutex_lock(&d->lock);
		if (!d->threadrun && d->sock >= 0) {
			shutdown(d->sock, SHUT_RDWR);
			close(d->sock);
			d->sock = -1;
			d->out_pend_off = 0;
			d->out_pend_len = 0;
		}
		pthread_mutex_unlock(&d->lock);
		audio_lock_release(d);
	}
	free(mix); free(buf); free(in); free(din);
	return NULL;
}

static int valid_bundle_component(const char* s) {
	if (!s || !*s) return 0;
	for (const char* p = s; *p; p++) {
		unsigned char c = (unsigned char)*p;
		int ok = (c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') || c == '.' || c == '_' || c == '-';
		if (!ok) return 0;
		if (c == '.' && p[1] == '.') return 0;
	}
	return 1;
}

static void audio_lock_acquire(struct dev* d) {
	if (d->input || d->active_lock_fd >= 0) return;
	const char* sock = getenv("X86SIM_AUDIO_SOCKET");
	if (!sock || !*sock) return;
	const char* slash = strrchr(sock, '/');
	if (!slash || slash == sock) return;
	CFBundleRef mb = CFBundleGetMainBundle();
	CFStringRef bid = mb ? CFBundleGetIdentifier(mb) : NULL;
	char bstr[128];
	if (!bid || !CFStringGetCString(bid, bstr, sizeof(bstr), kCFStringEncodingUTF8) || !valid_bundle_component(bstr)) return;
	char dir_path[512], lock_path[640];
	int n = snprintf(dir_path, sizeof(dir_path), "%.*s/simaudio-out-bundle", (int)(slash - sock), sock);
	if (n <= 0 || (size_t)n >= sizeof(dir_path)) return;
	mkdir(dir_path, 0755);
	n = snprintf(lock_path, sizeof(lock_path), "%s/%s.lock", dir_path, bstr);
	if (n <= 0 || (size_t)n >= sizeof(lock_path)) return;
	int fd = open(lock_path, O_CREAT | O_RDWR | O_CLOEXEC, 0644);
	if (fd < 0) return;
	if (flock(fd, LOCK_EX | LOCK_NB) == 0) d->active_lock_fd = fd;
	else close(fd);
}

static void audio_lock_release(struct dev* d) {
	if (d->active_lock_fd < 0) return;
	flock(d->active_lock_fd, LOCK_UN);
	close(d->active_lock_fd);
	d->active_lock_fd = -1;
}

static void dev_start(struct dev* d) {
	pthread_mutex_lock(&d->lock);
	if (d->threadrun) { pthread_mutex_unlock(&d->lock); return; }
	timebase();
	d->t0 = mach_absolute_time();
	d->threadrun = 1;
	pthread_mutex_unlock(&d->lock);
	if (d->input) {
		input_stream_start(d);
	} else {
		audio_lock_acquire(d);
	}
	if (pthread_create(&d->thread, NULL, iothread, d) != 0) {
		pthread_mutex_lock(&d->lock);
		d->threadrun = 0;
		pthread_mutex_unlock(&d->lock);
		if (d->input) input_stream_stop_if_unused(d);
		else audio_lock_release(d);
		return;
	}
	notify(d->id, FCC("goin"), FCC("glob"));
}

static void dev_stop(struct dev* d) {
	pthread_mutex_lock(&d->lock);
	if (!d->threadrun) { pthread_mutex_unlock(&d->lock); return; }
	d->threadrun = 0;
	pthread_t th = d->thread;
	pthread_mutex_unlock(&d->lock);
	if (!pthread_equal(pthread_self(), th)) pthread_join(th, NULL); else pthread_detach(th);
	if (d->input) {
		input_stream_stop_if_unused(d);
	} else {
		pthread_mutex_lock(&d->lock);
		d->sample0 = d->cur_sample;
		if (d->sock >= 0) { shutdown(d->sock, SHUT_RDWR); close(d->sock); d->sock = -1; }
		d->out_pend_off = 0;
		d->out_pend_len = 0;
		pthread_mutex_unlock(&d->lock);
		audio_lock_release(d);
	}
	notify(d->id, FCC("goin"), FCC("glob"));
}

// ---- properties ----
static ASBD fmt(struct dev* d) {
	ASBD f = { d->rate, FCC("lpcm"), 1 | 8 /* float | packed */, 4 * d->channels, 1, 4 * d->channels, d->channels, 32, 0 };
	return f;
}

// put: write a value of size n into out (checking the caller's size)
#define PUT(T, v) do { if (*ioSize < sizeof(T)) return ERR_SIZE; *(T*)out = (v); *ioSize = sizeof(T); return 0; } while (0)
#define PUTCF(s) do { if (*ioSize < sizeof(CFStringRef)) return ERR_SIZE; *(CFStringRef*)out = CFStringCreateWithCString(NULL, s, kCFStringEncodingUTF8); *ioSize = sizeof(CFStringRef); return 0; } while (0)

static int scope_ok(struct dev* d, UInt32 scope) {
	return scope == FCC("glob") || scope == (d->input ? FCC("inpt") : FCC("outp"));
}

// Platforms 2: our device for a UID: ours, or the UID of an aggregate my_CreateAggregateDevice answered with it
static AudioObjectID uid_device(CFStringRef u) {
	if (!u || CFGetTypeID(u) != CFStringGetTypeID()) return 0;
	if (CFEqual(u, CFSTR("x86sim-output"))) return kOutDev;
	if (CFEqual(u, CFSTR("x86sim-input"))) return kInDev;
	// the output UID CoreSimulator gives the device (com.apple.coresimulator.audio.plist -> audiosettings.plist:
	// sim_output_device_uid); a Mac's HAL has it as its built-in speaker. Its sim_input_device_uid,
	// "__sim__hostUseSystemDefaultDeviceUID", is no device there either (AudioSession then takes the default).
	if (CFEqual(u, CFSTR("BuiltInSpeakerDevice"))) return kOutDev;
	AudioObjectID r = 0;
	pthread_mutex_lock(&agglock);
	for (int i = 0; i < 3 && !r; i++) {
		CFStringRef a = aggdesc[i] ? CFDictionaryGetValue(aggdesc[i], CFSTR("uid")) : NULL;
		if (a && CFEqual(a, u)) r = i == 2 ? kIOAgg : i ? kInAgg : kOutAgg;
	}
	pthread_mutex_unlock(&agglock);
	return r;
}

static OSStatus getprop(AudioObjectID obj, const AudioObjectPropertyAddress* a, UInt32 qsize, const void* qual, UInt32* ioSize, void* out) {
	UInt32 sel = a->mSelector;
	if (obj == kSys) {
		switch (sel) {
		case FCC("dev#"): case FCC("ownd"): {
			UInt32 want = (UInt32)(2 * sizeof(AudioObjectID));
			UInt32 n = *ioSize < want ? *ioSize / 4 : 2;
			AudioObjectID ids[2] = { kOutDev, kInDev };
			memcpy(out, ids, n * 4); *ioSize = n * 4; return 0;
		}
		case FCC("dOut"): case FCC("sOut"): PUT(AudioObjectID, kOutDev);
		case FCC("dIn "): PUT(AudioObjectID, kInDev);
		case FCC("uidd"): {
			AudioObjectID r = 0;
			if (qual && qsize >= sizeof(CFStringRef)) {
				r = uid_device(*(CFStringRef*)qual);
			}
			PUT(AudioObjectID, r);
		}
		case FCC("duid"): {  // Platforms 2: kAudioHardwarePropertyDeviceForUID, an AudioValueTranslation (in/out)
			struct { void* in; UInt32 insz; void* out; UInt32 outsz; } *t = out;
			if (*ioSize < sizeof(*t)) return ERR_SIZE;
			if (!t->in || t->insz < sizeof(CFStringRef) || !t->out || t->outsz < sizeof(AudioObjectID)) return ERR_ILLEGAL;
			CFStringRef u = *(CFStringRef*)t->in;
			*(AudioObjectID*)t->out = uid_device(u); *ioSize = sizeof(*t); return 0;   // unknown: kAudioObjectUnknown
		}
		case FCC("clas"): PUT(UInt32, FCC("asys"));
		case FCC("bcls"): PUT(UInt32, FCC("aobj"));
		case FCC("main"): case FCC("pmut"): case FCC("slep"): case FCC("unld"): case FCC("hogr"): case FCC("user"): PUT(UInt32, 1);
		case FCC("inot"): case FCC("stmo"): case FCC("powh"): PUT(UInt32, 0);
		case FCC("plg#"): case FCC("box#"): case FCC("clk#"): case FCC("prs#"): case FCC("tap#"): *ioSize = 0; return 0;
		case FCC("lnam"): PUTCF("x86sim audio");
		case FCC("lmak"): PUTCF("x86sim");
		}
		{ char b[5]; LOG("system: unknown property %s", fcc(sel, b)); }
		return ERR_UNKNOWN;
	}
	struct dev* d = devof(obj);
	char b[5];
	if (obj == d->stream) {
		switch (sel) {
		case FCC("clas"): PUT(UInt32, FCC("astr"));
		case FCC("bcls"): PUT(UInt32, FCC("aobj"));
		case FCC("stdv"): PUT(AudioObjectID, d->id);
		case FCC("sact"): PUT(UInt32, 1);
		case FCC("sdir"): PUT(UInt32, (UInt32)d->input);
		case FCC("term"): PUT(UInt32, d->input ? FCC("micr") : FCC("spkr"));
		case FCC("schn"): PUT(UInt32, 1);
		case FCC("ltnc"): PUT(UInt32, 0);
		case FCC("sfmt"): case FCC("pft "): PUT(ASBD, fmt(d));
		case FCC("sfma"): case FCC("pfta"): {
			double rates[2] = { 44100, 48000 };
			UInt32 n = *ioSize / sizeof(ASRD); if (n > 2) n = 2;
			for (UInt32 i = 0; i < n; i++) {
				ASRD r; r.mFormat = fmt(d); r.mFormat.mSampleRate = rates[i];
				r.mSampleRateRange.mMinimum = r.mSampleRateRange.mMaximum = rates[i]; ((ASRD*)out)[i] = r;
			}
			*ioSize = n * sizeof(ASRD); return 0;
		}
		case FCC("lnam"): PUTCF(d->input ? "Microphone" : "Speaker");
		case FCC("ownd"): *ioSize = 0; return 0;
		}
		LOG("stream %x: unknown property %s", obj, fcc(sel, b));
		return ERR_UNKNOWN;
	}
	int sc = scope_ok(d, a->mScope);
	if (obj == kIOAgg) {
		// the duplex aggregate: the microphone's answers in the input scope, the speaker's otherwise; its streams are both
		if (a->mScope == FCC("inpt")) { d = &devs[1]; sc = 1; }
		switch (sel) {
		case FCC("grup"): {
			if (*ioSize < sizeof(CFArrayRef)) return ERR_SIZE;
			CFStringRef subs[2] = { CFSTR("x86sim-input"), CFSTR("x86sim-output") };
			*(CFArrayRef*)out = CFArrayCreate(NULL, (const void**)subs, 2, &kCFTypeArrayCallBacks); *ioSize = sizeof(CFArrayRef); return 0;
		}
		case FCC("agrp"): {
			if (*ioSize < 2 * sizeof(AudioObjectID)) PUT(AudioObjectID, kOutDev);
			AudioObjectID ids[2] = { kInDev, kOutDev }; memcpy(out, ids, sizeof(ids)); *ioSize = sizeof(ids); return 0;
		}
		case FCC("stm#"):
			if (a->mScope == FCC("glob")) {
				if (*ioSize < 2 * sizeof(AudioObjectID)) PUT(AudioObjectID, kOutStream);
				AudioObjectID ids[2] = { kInStream, kOutStream }; memcpy(out, ids, sizeof(ids)); *ioSize = sizeof(ids); return 0;
			}
			break;
		case FCC("amst"): case FCC("apcd"): PUTCF("x86sim-output");
		}
	}
	if (isagg(obj)) {
		// the aggregate (AudioToolbox's AggregateDevice.mm checks it): its own class, UID and name (from the
		// composition it was made with), the device under it as its one sub-device; the rest is that device's
		CFStringRef sub = d->input ? CFSTR("x86sim-input") : CFSTR("x86sim-output");
		const int ai = aggindex(obj);
		switch (sel) {
		case FCC("clas"): PUT(UInt32, FCC("aagg"));
		case FCC("bcls"): PUT(UInt32, FCC("adev"));
		case FCC("uid "): case FCC("lnam"): {
			if (*ioSize < sizeof(CFStringRef)) return ERR_SIZE;
			pthread_mutex_lock(&agglock);
			CFStringRef v = aggdesc[ai] ? CFDictionaryGetValue(aggdesc[ai], sel == FCC("uid ") ? CFSTR("uid") : CFSTR("name")) : NULL;
			if (v && CFGetTypeID(v) == CFStringGetTypeID()) CFRetain(v); else v = NULL;
			pthread_mutex_unlock(&agglock);
			if (!v) v = CFStringCreateWithCString(NULL, ai == 2 ? "x86sim-duplex-aggregate" : d->input ? "x86sim-input-aggregate" : "x86sim-output-aggregate", kCFStringEncodingUTF8);
			*(CFStringRef*)out = v; *ioSize = sizeof(CFStringRef); return 0;
		}
		case FCC("acom"): {
			if (*ioSize < sizeof(CFDictionaryRef)) return ERR_SIZE;
			pthread_mutex_lock(&agglock);
			CFDictionaryRef c = aggdesc[ai];
			if (c) CFRetain(c);
			pthread_mutex_unlock(&agglock);
			if (!c) c = CFDictionaryCreate(NULL, NULL, NULL, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
			*(CFDictionaryRef*)out = c; *ioSize = sizeof(CFDictionaryRef); return 0;
		}
		case FCC("grup"): {   // kAudioAggregateDevicePropertyFullSubDeviceList: UIDs
			if (*ioSize < sizeof(CFArrayRef)) return ERR_SIZE;
			*(CFArrayRef*)out = CFArrayCreate(NULL, (const void**)&sub, 1, &kCFTypeArrayCallBacks); *ioSize = sizeof(CFArrayRef); return 0;
		}
		case FCC("agrp"): PUT(AudioObjectID, d->id);   // kAudioAggregateDevicePropertyActiveSubDeviceList: IDs
		case FCC("amst"): case FCC("apcd"): PUTCF(d->input ? "x86sim-input" : "x86sim-output");
		case FCC("tap#"): case FCC("tapl"): case FCC("atap"): *ioSize = 0; return 0;
		case FCC("tran"): PUT(UInt32, FCC("grup"));    // kAudioDeviceTransportTypeAggregate
		case FCC("akin"): PUT(AudioObjectID, obj);
		case FCC("stdv"): PUT(AudioObjectID, kSys);
		}
	}
	switch (sel) {
	case FCC("clas"): PUT(UInt32, FCC("adev"));
	case FCC("bcls"): PUT(UInt32, FCC("aobj"));
	case FCC("stdv"): PUT(AudioObjectID, kSys);
	case FCC("lnam"): PUTCF(d->input ? "Linux Microphone" : "Linux Speaker");
	case FCC("lmak"): PUTCF("x86sim");
	case FCC("lmod"): PUTCF("PipeWire");
	case FCC("uid "): PUTCF(d->input ? "x86sim-input" : "x86sim-output");
	case FCC("muid"): PUTCF("x86sim-pipewire");
	case FCC("tran"): PUT(UInt32, FCC("virt"));
	case FCC("clkd"): PUT(UInt32, 0x86);
	case FCC("livn"): PUT(UInt32, 1);
	case FCC("goin"): case FCC("gone"): PUT(UInt32, (UInt32)d->threadrun);
	case FCC("dflt"): case FCC("sflt"): PUT(UInt32, sc ? 1 : 0);
	case FCC("hidn"): case FCC("vfsz"): PUT(UInt32, 0);
	case FCC("ltnc"): case FCC("saft"): PUT(UInt32, 0);
	case FCC("oink"): PUT(int32_t, -1);
	case FCC("ring"): PUT(UInt32, d->frames);
	case FCC("nsrt"): case FCC("asrt"): PUT(double, d->rate);
	case FCC("nsr#"): {
		AudioValueRange r[2] = { { 44100, 44100 }, { 48000, 48000 } };
		UInt32 n = *ioSize / sizeof(AudioValueRange); if (n > 2) n = 2;
		memcpy(out, r, n * sizeof(AudioValueRange)); *ioSize = n * sizeof(AudioValueRange); return 0;
	}
	case FCC("fsiz"): PUT(UInt32, d->frames);
	case FCC("fsz#"): { AudioValueRange r = { 64, 4096 }; PUT(AudioValueRange, r); }
	case FCC("ncyc"): PUT(float, 1.0f);
	case FCC("cstb"): PUT(UInt32, 1);
	case FCC("clok"): PUT(UInt32, FCC("raw0"));
	case FCC("stm#"): {
		if (!sc) { *ioSize = 0; return 0; }
		PUT(AudioObjectID, d->stream);
	}
	case FCC("ownd"): PUT(AudioObjectID, d->stream);
	case FCC("ctrl"): case FCC("akin"): {
		if (sel == FCC("akin")) PUT(AudioObjectID, d->id);
		*ioSize = 0; return 0;
	}
	case FCC("slay"): {
		UInt32 nb = sc ? 1 : 0, need = 4 + nb * sizeof(AudioBuffer);
		if (*ioSize < need) return ERR_SIZE;
		AudioBufferList* l = out; l->mNumberBuffers = nb;
		if (nb) { l->mBuffers[0].mNumberChannels = d->channels; l->mBuffers[0].mDataByteSize = 0; l->mBuffers[0].mData = NULL; }
		*ioSize = need; return 0;
	}
	case FCC("dch2"): { UInt32 c[2] = { 1, d->channels > 1 ? 2 : 1 }; if (*ioSize < 8) return ERR_SIZE; memcpy(out, c, 8); *ioSize = 8; return 0; }
	case FCC("volm"): case FCC("vmvc"): PUT(float, d->volume);
	case FCC("mute"): PUT(UInt32, (UInt32)d->mute);
	case FCC("srnd"): {
		if (!sc) return ERR_UNKNOWN;
		// AudioChannelLayout: tag Stereo (101<<16|2) or Mono (100<<16|1), no bitmap, no descriptions
		UInt32 l[3] = { d->channels > 1 ? (101u << 16 | 2) : (100u << 16 | 1), 0, 0 };
		if (*ioSize < sizeof(l)) return ERR_SIZE;
		memcpy(out, l, sizeof(l)); *ioSize = sizeof(l); return 0;
	}
	case FCC("jack"): PUT(UInt32, 1);
	case FCC("appm"): PUT(UInt32, (UInt32)d->appmute);
	case FCC("appv"): PUT(float, d->appvol);   // kAudioDevicePropertyProcessVolumeScalar (1.0 on a Mac's HAL)
	case FCC("oswg"): {
		os_workgroup_t wg = dev_workgroup(d->input);
		if (!wg) break;
		if (*ioSize < sizeof(os_workgroup_t)) return ERR_SIZE;
		*(os_workgroup_t*)out = os_retain(wg); *ioSize = sizeof(os_workgroup_t); return 0;   // the caller releases it
	}
	}
	LOG("device %x: unknown property %s scope %s", obj, fcc(sel, b), fcc(a->mScope, (char[5]){0}));
	return ERR_UNKNOWN;
}

static OSStatus my_GetPropertyData(AudioObjectID o, const AudioObjectPropertyAddress* a, UInt32 qs, const void* q, UInt32* sz, void* out) {
	HAL();
	if ((ours(o) || o == kSys) && a && sz && out) {
		OSStatus r = getprop(o, a, qs, q, sz, out);
		if (logon > 1) { char b[5], c[5], e[5]; LOG("get %x %s %s el %u -> %s", o, fcc(a->mSelector, b), fcc(a->mScope, c), a->mElement, r ? fcc((UInt32)r, e) : "ok"); }
		return r;
	}
	if (!a || !sz || !out) return ERR_ILLEGAL;
	return ERR_OBJ;   // no such object (kAudioHardwareBadObjectError, as a Mac's HAL answers)
}

static OSStatus my_GetPropertyDataSize(AudioObjectID o, const AudioObjectPropertyAddress* a, UInt32 qs, const void* q, UInt32* sz) {
	HAL();
	if (o == kSys && a && sz && a->mSelector == FCC("duid")) { *sz = sizeof(struct { void* i; UInt32 is; void* o; UInt32 os; }); return 0; }
	if ((ours(o) || o == kSys) && a && sz) {
		char tmp[1024]; UInt32 n = sizeof(tmp);
		OSStatus r = getprop(o, a, qs, q, &n, tmp);
		if (r == 0) {
			*sz = n;
			// CFString results were created for nothing
			UInt32 s = a->mSelector;
			if (s == FCC("lnam") || s == FCC("lmak") || s == FCC("lmod") || s == FCC("uid ") || s == FCC("muid") ||
				s == FCC("acom") || s == FCC("grup") || s == FCC("amst") || s == FCC("apcd")) CFRelease(*(CFTypeRef*)tmp);
			if (s == FCC("oswg")) os_release(*(os_workgroup_t*)tmp);
		}
		return r;
	}
	if (!a || !sz) return ERR_ILLEGAL;
	return ERR_OBJ;
}

static Boolean my_HasProperty(AudioObjectID o, const AudioObjectPropertyAddress* a) {
	HAL();
	if ((ours(o) || o == kSys) && a) {
		UInt32 sz; if (my_GetPropertyDataSize(o, a, 0, NULL, &sz) == 0) return 1;
	}
	return 0;
}

static OSStatus my_IsPropertySettable(AudioObjectID o, const AudioObjectPropertyAddress* a, Boolean* s) {
	HAL();
	if (ours(o) && a && s) {
		UInt32 sel = a->mSelector;
		*s = sel == FCC("nsrt") || sel == FCC("fsiz") || sel == FCC("volm") || sel == FCC("vmvc") || sel == FCC("mute") ||
			sel == FCC("sfmt") || sel == FCC("pft ") || sel == FCC("appv") || sel == FCC("appm");
		return 0;
	}
	if (o == kSys && a && s) { *s = 0; return 0; }
	return a && s ? ERR_OBJ : ERR_ILLEGAL;
}

static OSStatus my_SetPropertyData(AudioObjectID o, const AudioObjectPropertyAddress* a, UInt32 qs, const void* q, UInt32 sz, const void* data) {
	HAL();
	if (!(ours(o) && a && data)) {
		if (o == kSys && a) { char b[5]; LOG("set system %s ignored", fcc(a->mSelector, b)); return 0; }
		{ char b[5]; LOG("set %x %s: no such object", o, a ? fcc(a->mSelector, b) : "?"); }
		return a && data ? ERR_OBJ : ERR_ILLEGAL;
	}
	struct dev* d = devof(o); char b[5];
	LOG("set %x %s", o, fcc(a->mSelector, b));
	switch (a->mSelector) {
	case FCC("nsrt"): case FCC("sfmt"): case FCC("pft "): {
		double r = a->mSelector == FCC("nsrt") ? (sz >= 8 ? *(const double*)data : 0) : (sz >= sizeof(ASBD) ? ((const ASBD*)data)->mSampleRate : 0);
		if (r != 44100 && r != 48000) return ERR_UNSUP;
		if (r != d->rate) {
			int run = d->threadrun;
			if (run) dev_stop(d);
			d->rate = r;
			if (d->sock >= 0) { close(d->sock); d->sock = -1; }
			if (run) dev_start(d);
			if (o == kIOAgg && devs[1].rate != r) { int c = dupcap; capture_stop(); devs[1].rate = r; if (c) capture_start(); }
			notify(d->id, FCC("nsrt"), FCC("glob"));
			notify(d->stream, FCC("sfmt"), FCC("glob"));
			notify(d->stream, FCC("pft "), FCC("glob"));
		}
		return 0;
	}
	case FCC("fsiz"): {
		UInt32 f = sz >= 4 ? *(const UInt32*)data : 0;
		if (f < 64 || f > 4096) return FCC("!val");
		pthread_mutex_lock(&d->lock);
		int changed = (f != d->frames);
		if (changed) {
			d->frames = f;
			// Re-anchor sample0/t0 to cur_sample so frame-size changes (e.g. 60 Hz <-> 120 Hz) stay phase-continuous.
			d->sample0 = d->cur_sample;
			d->t0 = mach_absolute_time();
		}
		pthread_mutex_unlock(&d->lock);
		if (changed) notify(d->id, FCC("fsiz"), FCC("glob"));
		return 0;
	}
	case FCC("volm"): case FCC("vmvc"): d->volume = sz >= 4 ? *(const float*)data : 1; return 0;
	case FCC("mute"): d->mute = sz >= 4 ? (int)*(const UInt32*)data : 0; return 0;
	case FCC("appv"): {   // the process's volume (AudioSession: sim_volume / ringer on the output device)
		float v = sz >= 4 ? *(const float*)data : 1;
		d->appvol = v < 0 ? 0 : v > 1 ? 1 : v;
		notify(d->id, FCC("appv"), a->mScope);
		return 0;
	}
	case FCC("appm"): d->appmute = sz >= 4 ? (int)*(const UInt32*)data : 0; notify(d->id, FCC("appm"), a->mScope); return 0;
	case FCC("oink"): case FCC("dch2"): return 0;
	case FCC("srnd"): return 0;  // Platforms 2: AUHAL sets the preferred layout on an aggregate (ours: stereo/mono as is)
	}
	return ERR_UNSUP;
}

static OSStatus addlistener(AudioObjectID o, const AudioObjectPropertyAddress* a, AudioObjectPropertyListenerProc p, void* d,
		AudioObjectPropertyListenerBlock blk, dispatch_queue_t q) {
	pthread_mutex_lock(&llock);
	for (int i = 0; i < MAXL; i++) if (!listeners[i].used) {
		listeners[i] = (struct listener){ o, *a, p, d, blk ? Block_copy(blk) : NULL, q, 1 };
		if (q) dispatch_retain(q);
		pthread_mutex_unlock(&llock); return 0;
	}
	pthread_mutex_unlock(&llock);
	return 0;  // full: accept and never call (nothing changes on our devices that a client must see)
}
static OSStatus removelistener(AudioObjectID o, const AudioObjectPropertyAddress* a, AudioObjectPropertyListenerProc p, void* d,
		AudioObjectPropertyListenerBlock blk) {
	pthread_mutex_lock(&llock);
	for (int i = 0; i < MAXL; i++) {
		struct listener* l = &listeners[i];
		if (l->used && l->obj == o && l->addr.mSelector == a->mSelector && l->proc == p && l->data == d && (!blk || l->block == blk || !l->proc)) {
			if (blk && l->block != blk) continue;
			if (l->block) Block_release(l->block);
			if (l->queue) dispatch_release(l->queue);
			memset(l, 0, sizeof(*l)); break;
		}
	}
	pthread_mutex_unlock(&llock);
	return 0;
}
// listeners on our objects and the system object (default device changes come from us); any other object does not
// exist (as a Mac's HAL: kAudioHardwareBadObjectError)
static OSStatus listen_ok(AudioObjectID o, const void* a, const void* fn) {
	if (!a || !fn) return ERR_ILLEGAL;
	return ours(o) || o == kSys ? 0 : ERR_OBJ;
}
static OSStatus my_AddPropertyListener(AudioObjectID o, const AudioObjectPropertyAddress* a, AudioObjectPropertyListenerProc p, void* d) {
	HAL();
	OSStatus r = listen_ok(o, a, (const void*)p);
	return r ? r : addlistener(o, a, p, d, NULL, NULL);
}
static OSStatus my_AddPropertyListenerInternal(AudioObjectID o, const AudioObjectPropertyAddress* a, AudioObjectPropertyListenerProc p, void* d, uintptr_t x) {
	HAL();
	return my_AddPropertyListener(o, a, p, d);
}
static OSStatus my_RemovePropertyListener(AudioObjectID o, const AudioObjectPropertyAddress* a, AudioObjectPropertyListenerProc p, void* d) {
	HAL();
	OSStatus r = listen_ok(o, a, (const void*)p);
	return r ? r : removelistener(o, a, p, d, NULL);
}
static OSStatus my_AddPropertyListenerBlock(AudioObjectID o, const AudioObjectPropertyAddress* a, dispatch_queue_t q, AudioObjectPropertyListenerBlock b) {
	HAL();
	OSStatus r = listen_ok(o, a, (const void*)b);
	return r ? r : addlistener(o, a, NULL, NULL, b, q);
}
static OSStatus my_RemovePropertyListenerBlock(AudioObjectID o, const AudioObjectPropertyAddress* a, dispatch_queue_t q, AudioObjectPropertyListenerBlock b) {
	HAL();
	OSStatus r = listen_ok(o, a, (const void*)b);
	return r ? r : removelistener(o, a, NULL, NULL, b);
}
static Boolean my_ObjectExists(AudioObjectID o) { HAL(); return ours(o) || o == kSys; }
static void my_ObjectShow(AudioObjectID o) {
	HAL();
	if (ours(o) || o == kSys) fprintf(stderr, "x86sim audio object %x\n", o);
}

// ---- IOProcs ----
static OSStatus newproc(struct dev* d, AudioDeviceIOProc p, void* data, AudioDeviceIOBlock blk, dispatch_queue_t q, AudioDeviceIOProcID* out, int duplex) {
	pthread_mutex_lock(&d->lock);
	for (int i = 0; i < MAXPROCS; i++) if (!d->procs[i].id) {
		d->procs[i] = (struct ioproc){ p, data, blk ? Block_copy(blk) : NULL, q, 0, nextprocid++, duplex };
		*out = (AudioDeviceIOProcID)(uintptr_t)(0x58000000 + d->procs[i].id);
		pthread_mutex_unlock(&d->lock);
		LOG("device %x: IOProc %d created", d->id, d->procs[i].id);
		return 0;
	}
	pthread_mutex_unlock(&d->lock);
	return ERR_ILLEGAL;
}
static struct ioproc* findproc(struct dev* d, AudioDeviceIOProcID id) {
	uintptr_t v = (uintptr_t)id;
	for (int i = 0; i < MAXPROCS; i++) {
		struct ioproc* p = &d->procs[i];
		if (!p->id) continue;
		if (v == 0x58000000 + (uintptr_t)p->id || (p->proc && (uintptr_t)p->proc == v)) return p;
	}
	return NULL;
}
static OSStatus my_CreateIOProcID(AudioObjectID o, AudioDeviceIOProc p, void* data, AudioDeviceIOProcID* out) {
	HAL();
	if (ours(o) && (devof(o)->id == o || isagg(o))) { if (!p || !out) return ERR_ILLEGAL; return newproc(devof(o), p, data, NULL, NULL, out, o == kIOAgg); }
	return ERR_DEV;
}
static OSStatus my_CreateIOProcIDWithBlock(AudioDeviceIOProcID* out, AudioObjectID o, dispatch_queue_t q, AudioDeviceIOBlock b) {
	HAL();
	if (ours(o) && (devof(o)->id == o || isagg(o))) { if (!b || !out) return ERR_ILLEGAL; return newproc(devof(o), NULL, NULL, b, q, out, o == kIOAgg); }
	return ERR_DEV;
}
static OSStatus my_DestroyIOProcID(AudioObjectID o, AudioDeviceIOProcID id) {
	HAL();
	if (!ours(o)) return ERR_DEV;
	struct dev* d = devof(o);
	pthread_mutex_lock(&d->lock);
	struct ioproc* p = findproc(d, id);
	if (!p) { pthread_mutex_unlock(&d->lock); return ERR_ILLEGAL; }
	int was_running = p->running;
	p->running = 0;
	int need_stop_dup = was_running && !anyduplex_locked(d);
	int need_stop_dev = was_running && !anyrunning_locked(d);
	// Wait for any in-flight IO cycle to finish before releasing block/user data (skip if called from the active iothread).
	while (d->in_io && !pthread_equal(pthread_self(), d->io_tid)) {
		pthread_cond_wait(&d->io_cond, &d->lock);
	}
	AudioDeviceIOBlock blk = p->block;
	memset(p, 0, sizeof(*p));
	pthread_mutex_unlock(&d->lock);
	if (blk) Block_release(blk);
	if (need_stop_dup) capture_stop();
	if (need_stop_dev) dev_stop(d);
	return 0;
}
static OSStatus my_Start(AudioObjectID o, AudioDeviceIOProcID id) {
	HAL();
	if (!ours(o)) return ERR_DEV;
	struct dev* d = devof(o);
	LOG("device %x: start %p", o, (void*)id);
	int start_dup = 0;
	if (id) {
		pthread_mutex_lock(&d->lock);
		struct ioproc* p = findproc(d, id);
		if (!p) { pthread_mutex_unlock(&d->lock); return ERR_ILLEGAL; }
		p->running = 1;
		start_dup = p->duplex;
		pthread_mutex_unlock(&d->lock);
	}
	if (start_dup) capture_start();
	dev_start(d);
	return 0;
}
static OSStatus my_StartAtTime(AudioObjectID o, AudioDeviceIOProcID id, AudioTimeStamp* t, UInt32 flags) {
	HAL();
	if (!ours(o)) return ERR_DEV;
	OSStatus r = my_Start(o, id);
	if (r == 0 && t) { struct dev* d = devof(o); stamp(d, d->sample0, t); }
	return r;
}
static OSStatus my_Stop(AudioObjectID o, AudioDeviceIOProcID id) {
	HAL();
	if (!ours(o)) return ERR_DEV;
	struct dev* d = devof(o);
	LOG("device %x: stop %p", o, (void*)id);
	pthread_mutex_lock(&d->lock);
	if (id) { struct ioproc* p = findproc(d, id); if (p) p->running = 0; }
	int stop_dup = !anyduplex_locked(d);
	int stop_dev = !id || !anyrunning_locked(d);
	pthread_mutex_unlock(&d->lock);
	if (stop_dup) capture_stop();
	if (stop_dev) dev_stop(d);
	return 0;
}
static double cursample(struct dev* d) {
	return d->sample0 + (double)(mach_absolute_time() - d->t0) / ticks_per_sec * d->rate;
}
static OSStatus my_GetCurrentTime(AudioObjectID o, AudioTimeStamp* t) {
	HAL();
	if (!ours(o)) return ERR_DEV;
	struct dev* d = devof(o);
	if (!d->threadrun) return ERR_NOTRUNNING;
	stamp(d, cursample(d), t);
	return 0;
}
static OSStatus my_TranslateTime(AudioObjectID o, const AudioTimeStamp* in, AudioTimeStamp* out) {
	HAL();
	if (!ours(o)) return ERR_DEV;
	struct dev* d = devof(o);
	if (!d->threadrun) return ERR_NOTRUNNING;
	double s;
	if (in->mFlags & TS_SAMPLE) s = in->mSampleTime;
	else if (in->mFlags & TS_HOST) s = d->sample0 + ((double)in->mHostTime - (double)d->t0) / ticks_per_sec * d->rate;
	else return ERR_ILLEGAL;
	stamp(d, s, out);
	return 0;
}
static OSStatus my_GetNearestStartTime(AudioObjectID o, AudioTimeStamp* t, UInt32 flags) {
	HAL();
	if (!ours(o)) return ERR_DEV;
	struct dev* d = devof(o);
	if (!d->threadrun) return ERR_NOTRUNNING;
	double s = cursample(d); double f = d->frames;
	s = (double)((uint64_t)((s - d->sample0) / f) + 2) * f + d->sample0;
	stamp(d, s, t);
	return 0;
}
// Platforms 2: the simulator's AudioToolbox (AQME, AURemoteIO, visionOS's PHASE/AudioIOUnit) wraps the default device
// in a private aggregate ("iOSSimulatorAudioDevice-<pid>-<n>", master and subdevices by UID). Our devices already have
// the IO it wants, so the aggregate is a thin object over the device (the output's, or the input's when it has no
// output channels; both: the duplex aggregate kIOAgg, see capture_start): its own ID, class and UID, the device as its sub-device (AggregateDevice.mm refused the device
// itself: "tried to add itself in an aggregate", no child devices, and after 10 tries AURemoteIO had 0 ch at 0 Hz).
static OSStatus my_CreateAggregateDevice(CFDictionaryRef desc, AudioObjectID* out) {
	HAL();
	if (logon) { LOG("CreateAggregateDevice:"); CFShow(desc); }
	if (!desc || !out) return ERR_ILLEGAL;
	int wantOut = 0, wantIn = 0, ours = 0, other = 0;
	CFArrayRef subs = CFDictionaryGetValue(desc, CFSTR("subdevices"));
	if (subs && CFGetTypeID(subs) == CFArrayGetTypeID()) {
		for (CFIndex i = 0; i < CFArrayGetCount(subs); i++) {
			CFDictionaryRef sd = CFArrayGetValueAtIndex(subs, i);
			if (!sd || CFGetTypeID(sd) != CFDictionaryGetTypeID()) continue;
			CFStringRef uid = CFDictionaryGetValue(sd, CFSTR("uid"));
			if (uid && CFGetTypeID(uid) == CFStringGetTypeID() && CFStringHasPrefix(uid, CFSTR("x86sim-"))) ours++; else other++;
			CFNumberRef ci = CFDictionaryGetValue(sd, CFSTR("channels-in")), co = CFDictionaryGetValue(sd, CFSTR("channels-out"));
			int n = 0;
			if (co && CFGetTypeID(co) == CFNumberGetTypeID() && CFNumberGetValue(co, kCFNumberIntType, &n) && n > 0) wantOut = 1;
			n = 0;
			if (ci && CFGetTypeID(ci) == CFNumberGetTypeID() && CFNumberGetValue(ci, kCFNumberIntType, &n) && n > 0) wantIn = 1;
		}
	}
	CFStringRef master = CFDictionaryGetValue(desc, CFSTR("master"));
	if (master && CFGetTypeID(master) == CFStringGetTypeID()) {
		if (CFEqual(master, CFSTR("x86sim-output"))) { ours++; wantOut = 1; }
		else if (CFEqual(master, CFSTR("x86sim-input"))) { ours++; if (!wantOut) wantIn = 1; }
	}
	if (!ours || other) return ERR_UNSUP;
	*out = wantOut && wantIn ? kIOAgg : wantOut || !wantIn ? kOutAgg : kInAgg;
	pthread_mutex_lock(&agglock);
	CFDictionaryRef *slot = &aggdesc[aggindex(*out)], old = *slot;
	*slot = CFDictionaryCreateCopy(NULL, desc);
	pthread_mutex_unlock(&agglock);
	if (old) CFRelease(old);
	LOG("CreateAggregateDevice -> %x", *out);
	return 0;
}
static OSStatus my_DestroyAggregateDevice(AudioObjectID o) {
	HAL();
	if (o == kOutDev || o == kInDev || isagg(o)) return 0;  // (kIOAgg included)
	return ERR_DEV;
}

// ---- the deprecated API, as CoreAudio maps it onto the AudioObject one ----
static AudioObjectPropertyAddress devaddr(UInt32 ch, Boolean in, UInt32 prop) {
	AudioObjectPropertyAddress a = { prop, in ? FCC("inpt") : FCC("outp"), ch };
	return a;
}
static OSStatus my_DeviceGetProperty(AudioObjectID o, UInt32 ch, Boolean in, UInt32 prop, UInt32* sz, void* out) {
	HAL();
	AudioObjectPropertyAddress a = devaddr(ch, in, prop);
	return my_GetPropertyData(o, &a, 0, NULL, sz, out);
}
static OSStatus my_DeviceGetPropertyInfo(AudioObjectID o, UInt32 ch, Boolean in, UInt32 prop, UInt32* sz, Boolean* w) {
	HAL();
	AudioObjectPropertyAddress a = devaddr(ch, in, prop);
	OSStatus r = 0;
	if (sz) r = my_GetPropertyDataSize(o, &a, 0, NULL, sz);
	if (!r && w) r = my_IsPropertySettable(o, &a, w);
	return r;
}
static OSStatus my_DeviceSetProperty(AudioObjectID o, const AudioTimeStamp* when, UInt32 ch, Boolean in, UInt32 prop, UInt32 sz, const void* data) {
	HAL();
	AudioObjectPropertyAddress a = devaddr(ch, in, prop);
	return my_SetPropertyData(o, &a, 0, NULL, sz, data);
}
static OSStatus my_HardwareGetProperty(UInt32 prop, UInt32* sz, void* out) {
	HAL();
	AudioObjectPropertyAddress a = { prop, FCC("glob"), 0 };
	return my_GetPropertyData(kSys, &a, 0, NULL, sz, out);
}
static OSStatus my_HardwareGetPropertyInfo(UInt32 prop, UInt32* sz, Boolean* w) {
	HAL();
	AudioObjectPropertyAddress a = { prop, FCC("glob"), 0 };
	OSStatus r = 0;
	if (sz) r = my_GetPropertyDataSize(kSys, &a, 0, NULL, sz);
	if (!r && w) r = my_IsPropertySettable(kSys, &a, w);
	return r;
}
static OSStatus my_HardwareSetProperty(UInt32 prop, UInt32 sz, const void* data) {
	HAL();
	AudioObjectPropertyAddress a = { prop, FCC("glob"), 0 };
	return my_SetPropertyData(kSys, &a, 0, NULL, sz, data);
}
// the old-style property listeners: accepted on our objects (nothing a client must hear changes through them)
static OSStatus my_DeviceAddPropertyListener(AudioObjectID o, UInt32 ch, Boolean in, UInt32 prop, void* p, void* d) { HAL(); return ours(o) ? 0 : ERR_DEV; }
static OSStatus my_DeviceRemovePropertyListener(AudioObjectID o, UInt32 ch, Boolean in, UInt32 prop, void* p) { HAL(); return ours(o) ? 0 : ERR_DEV; }
static OSStatus my_HardwareAddPropertyListener(UInt32 prop, void* p, void* d) { HAL(); return 0; }
static OSStatus my_HardwareRemovePropertyListener(UInt32 prop, void* p) { HAL(); return 0; }
// AudioDeviceAddIOProc: the IOProc is its own ID (findproc matches it)
static OSStatus my_DeviceAddIOProc(AudioObjectID o, AudioDeviceIOProc p, void* data) {
	HAL();
	AudioDeviceIOProcID id;
	return my_CreateIOProcID(o, p, data, &id);
}
static OSStatus my_DeviceRemoveIOProc(AudioObjectID o, AudioDeviceIOProc p) { HAL(); return my_DestroyIOProcID(o, (AudioDeviceIOProcID)p); }
static OSStatus my_DeviceDuck(AudioObjectID o, float level, const AudioTimeStamp* start, float ramp) { HAL(); return ours(o) ? 0 : ERR_DEV; }
static OSStatus my_HardwareUnload(void) { HAL(); return 0; }

__attribute__((constructor)) static void init(void) {
	logon = getenv("X86SIM_AUDIO_LOG") ? atoi(getenv("X86SIM_AUDIO_LOG")) ?: 1 : 0;  // 2: every property read too
	timebase();
}

#define INTERPOSE(rep, orig) __attribute__((used)) static struct { const void* r; const void* o; } _ip_##orig \
	__attribute__((section("__DATA,__interpose"))) = { (const void*)&rep, (const void*)&orig }
INTERPOSE(my_GetPropertyData, AudioObjectGetPropertyData);
INTERPOSE(my_GetPropertyDataSize, AudioObjectGetPropertyDataSize);
INTERPOSE(my_HasProperty, AudioObjectHasProperty);
INTERPOSE(my_IsPropertySettable, AudioObjectIsPropertySettable);
INTERPOSE(my_SetPropertyData, AudioObjectSetPropertyData);
INTERPOSE(my_AddPropertyListener, AudioObjectAddPropertyListener);
INTERPOSE(my_AddPropertyListenerInternal, AudioObjectAddPropertyListenerInternal);
INTERPOSE(my_RemovePropertyListener, AudioObjectRemovePropertyListener);
INTERPOSE(my_AddPropertyListenerBlock, AudioObjectAddPropertyListenerBlock);
INTERPOSE(my_RemovePropertyListenerBlock, AudioObjectRemovePropertyListenerBlock);
INTERPOSE(my_ObjectExists, AudioObjectExists);
INTERPOSE(my_ObjectShow, AudioObjectShow);
INTERPOSE(my_CreateIOProcID, AudioDeviceCreateIOProcID);
INTERPOSE(my_CreateIOProcIDWithBlock, AudioDeviceCreateIOProcIDWithBlock);
INTERPOSE(my_DestroyIOProcID, AudioDeviceDestroyIOProcID);
INTERPOSE(my_Start, AudioDeviceStart);
INTERPOSE(my_StartAtTime, AudioDeviceStartAtTime);
INTERPOSE(my_Stop, AudioDeviceStop);
INTERPOSE(my_GetCurrentTime, AudioDeviceGetCurrentTime);
INTERPOSE(my_TranslateTime, AudioDeviceTranslateTime);
INTERPOSE(my_GetNearestStartTime, AudioDeviceGetNearestStartTime);
INTERPOSE(my_CreateAggregateDevice, AudioHardwareCreateAggregateDevice);
INTERPOSE(my_DestroyAggregateDevice, AudioHardwareDestroyAggregateDevice);
INTERPOSE(my_DeviceGetProperty, AudioDeviceGetProperty);
INTERPOSE(my_DeviceGetPropertyInfo, AudioDeviceGetPropertyInfo);
INTERPOSE(my_DeviceSetProperty, AudioDeviceSetProperty);
INTERPOSE(my_HardwareGetProperty, AudioHardwareGetProperty);
INTERPOSE(my_HardwareGetPropertyInfo, AudioHardwareGetPropertyInfo);
INTERPOSE(my_HardwareSetProperty, AudioHardwareSetProperty);
INTERPOSE(my_DeviceAddPropertyListener, AudioDeviceAddPropertyListener);
INTERPOSE(my_DeviceRemovePropertyListener, AudioDeviceRemovePropertyListener);
INTERPOSE(my_HardwareAddPropertyListener, AudioHardwareAddPropertyListener);
INTERPOSE(my_HardwareRemovePropertyListener, AudioHardwareRemovePropertyListener);
INTERPOSE(my_DeviceAddIOProc, AudioDeviceAddIOProc);
INTERPOSE(my_DeviceRemoveIOProc, AudioDeviceRemoveIOProc);
INTERPOSE(my_DeviceDuck, AudioDeviceDuck);
INTERPOSE(my_HardwareUnload, AudioHardwareUnload);
