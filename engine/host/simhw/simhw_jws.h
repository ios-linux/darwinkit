// Pure C11 helpers for Wave S virtual hardware shims (StoreKit ES256 JWS parsing,
// base64url, JSON string extraction, chaos glob matching, GPX 100 Hz interpolation,
// and virtual camera BGRA8/NV12 frame synthesis).
#ifndef X86SIM_SIMHW_JWS_H
#define X86SIM_SIMHW_JWS_H

#include "simhw_proto.h"

#ifdef __cplusplus
extern "C" {
#endif

typedef struct simhw_jws_parsed {
	char header_json[4096];
	char payload_json[8192];
	uint8_t sig_raw[64];
	size_t signing_input_len;
	bool has_x5c;
} simhw_jws_parsed_t;

// Encodes `src_len` bytes as RFC 4648 base64url without padding. Returns encoded length (excluding NUL),
// or 0 on insufficient `dst_cap`.
size_t simhw_b64url_encode(const uint8_t* src, size_t src_len, char* dst, size_t dst_cap);

// Decodes RFC 4648 base64url (no padding) into `dst`. Returns true on success and sets `*out_len`.
bool simhw_b64url_decode(const char* src, size_t src_len, uint8_t* dst, size_t dst_cap, size_t* out_len);

// Encodes a 64-byte IEEE P1363 ECDSA P-256 (r || s) signature into ASN.1 DER (`dst_cap >= 72`).
bool simhw_ecdsa_p1363_to_der(const uint8_t raw[64], uint8_t* dst, size_t dst_cap, size_t* out_len);

// Parses and validates the structure of an ES256 compact JWS (`alg == "ES256"`, 64-byte raw sig).
bool simhw_jws_parse_es256(const char* jws, simhw_jws_parsed_t* out);

// Extracts a string field value `"key": "value"` from a flat or nested JSON object slice.
bool simhw_json_find_string(const char* json, const char* key, char* out, size_t out_cap);

// Glob matcher supporting '*' and '?' (matches simnet.m chaos/mock semantics).
bool simhw_glob_match(const char* pattern, const char* text);

// Great-circle Haversine distance in meters.
double simhw_haversine_m(double lat1, double lon1, double lat2, double lon2);

// Initial forward bearing in degrees [0, 360).
double simhw_bearing_deg(double lat1, double lon1, double lat2, double lon2);

// Samples a sorted GPX waypoint array at time `t_s` (seconds), optionally looping.
bool simhw_gpx_sample_at(const simhw_gpx_point_t* pts, size_t count, double t_s, bool loop_route, simhw_gpx_sample_t* out);

// Synthesizes a deterministic SMPTE-style BGRA8 virtual camera frame with an animated marker bar.
void simhw_fill_bgra_testpattern(uint8_t* bgra, uint32_t width, uint32_t height, uint64_t frame_index);

// Converts a BGRA8 image (even dimensions) into BT.601 NV12 (Y plane + interleaved UV plane).
bool simhw_bgra_to_nv12(const uint8_t* bgra, uint32_t width, uint32_t height, uint8_t* y_plane, uint8_t* uv_plane);

#ifdef __cplusplus
}
#endif

#endif // X86SIM_SIMHW_JWS_H
