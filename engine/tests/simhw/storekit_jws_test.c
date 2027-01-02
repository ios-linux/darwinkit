// Wave S Virtual Hardware Suite (simhw): C11 regression tests for StoreKit ES256 JWS parsing,
// base64url, ECDSA P1363->DER, chaos globbing, 100 Hz GPX interpolation, and BGRA->NV12 framing.
// Build & run in CI:
//   cc -std=c11 -O1 -Wall -Wextra -Werror -o "$TMPDIR/storekit_jws_test" \
//     engine/tests/simhw/storekit_jws_test.c engine/host/simhw/simhw_jws.c -lm && "$TMPDIR/storekit_jws_test"
#include "../../host/simhw/simhw_jws.h"

#include <assert.h>
#include <math.h>
#include <stdio.h>
#include <string.h>

static void test_b64url_roundtrip(void) {
	const uint8_t samples[][7] = {
		{ 0x00 },
		{ 0xff, 0xee },
		{ 0xfb, 0xff, 0xfe },
		{ 'h', 'e', 'l', 'l', 'o', '!' },
	};
	const size_t lens[] = { 1, 2, 3, 6 };
	for (size_t i = 0; i < 4; i++) {
		char enc[32];
		uint8_t dec[32];
		size_t enc_len = simhw_b64url_encode(samples[i], lens[i], enc, sizeof(enc));
		assert(enc_len > 0);
		assert(strchr(enc, '=') == NULL);
		assert(strchr(enc, '+') == NULL);
		assert(strchr(enc, '/') == NULL);
		size_t dec_len = 0;
		assert(simhw_b64url_decode(enc, enc_len, dec, sizeof(dec), &dec_len));
		assert(dec_len == lens[i]);
		assert(memcmp(dec, samples[i], lens[i]) == 0);
	}
	uint8_t out[16];
	size_t out_len = 99;
	assert(!simhw_b64url_decode("abcde", 5, out, sizeof(out), &out_len));   // invalid mod-4 == 1
	assert(!simhw_b64url_decode("ab+d", 4, out, sizeof(out), &out_len));    // non-url char '+'
	assert(!simhw_b64url_decode("ab==", 4, out, sizeof(out), &out_len));    // padding rejected
}

static void test_ecdsa_p1363_to_der(void) {
	uint8_t raw[64];
	memset(raw, 0, sizeof(raw));
	raw[0] = 0x80; // MSB set -> requires leading 0x00 pad (33 bytes)
	raw[31] = 0x01;
	raw[63] = 0x7f; // leading zeros stripped -> 1 byte (0x7f)
	uint8_t der[80];
	size_t der_len = 0;
	assert(simhw_ecdsa_p1363_to_der(raw, der, sizeof(der), &der_len));
	assert(der[0] == 0x30);
	assert(der[2] == 0x02 && der[3] == 33 && der[4] == 0x00 && der[5] == 0x80);
	assert(der[2 + 2 + 33] == 0x02 && der[2 + 2 + 33 + 1] == 1 && der[2 + 2 + 33 + 2] == 0x7f);
	assert(der_len == (size_t)(2 + 35 + 3));
}

static void test_storekit_jws_parse_and_reject(void) {
	const char* header = "{\"alg\":\"ES256\",\"typ\":\"JWT\",\"x5c\":[\"MIIB\"]}";
	const char* payload = "{\"productId\":\"com.example.pro.monthly\",\"bundleId\":\"com.example.app\",\"environment\":\"Xcode\"}";
	uint8_t sig[64];
	for (size_t i = 0; i < 64; i++) sig[i] = (uint8_t)(i + 1);

	char h_b64[256], p_b64[512], s_b64[128], jws[1024];
	assert(simhw_b64url_encode((const uint8_t*)header, strlen(header), h_b64, sizeof(h_b64)) > 0);
	assert(simhw_b64url_encode((const uint8_t*)payload, strlen(payload), p_b64, sizeof(p_b64)) > 0);
	assert(simhw_b64url_encode(sig, sizeof(sig), s_b64, sizeof(s_b64)) > 0);
	snprintf(jws, sizeof(jws), "%s.%s.%s", h_b64, p_b64, s_b64);

	simhw_jws_parsed_t parsed;
	assert(simhw_jws_parse_es256(jws, &parsed));
	assert(parsed.has_x5c);
	assert(memcmp(parsed.sig_raw, sig, 64) == 0);
	char prod[128], env[64];
	assert(simhw_json_find_string(parsed.payload_json, "productId", prod, sizeof(prod)));
	assert(strcmp(prod, "com.example.pro.monthly") == 0);
	assert(simhw_json_find_string(parsed.payload_json, "environment", env, sizeof(env)));
	assert(strcmp(env, "Xcode") == 0);

	// Reject alg:none
	const char* bad_hdr = "{\"alg\":\"none\"}";
	assert(simhw_b64url_encode((const uint8_t*)bad_hdr, strlen(bad_hdr), h_b64, sizeof(h_b64)) > 0);
	snprintf(jws, sizeof(jws), "%s.%s.%s", h_b64, p_b64, s_b64);
	assert(!simhw_jws_parse_es256(jws, &parsed));

	// Reject wrong signature length (63 bytes)
	assert(simhw_b64url_encode((const uint8_t*)header, strlen(header), h_b64, sizeof(h_b64)) > 0);
	assert(simhw_b64url_encode(sig, 63, s_b64, sizeof(s_b64)) > 0);
	snprintf(jws, sizeof(jws), "%s.%s.%s", h_b64, p_b64, s_b64);
	assert(!simhw_jws_parse_es256(jws, &parsed));

	// Reject 4-part JWS
	snprintf(jws, sizeof(jws), "%s.%s.%s.extra", h_b64, p_b64, s_b64);
	assert(!simhw_jws_parse_es256(jws, &parsed));
}

static void test_glob_and_gpx_100hz(void) {
	assert(simhw_glob_match("*api.example.test/v?/pay*", "https://api.example.test/v2/payment"));
	assert(!simhw_glob_match("*api.example.test/v?/pay*", "https://api.example.test/v10/payment"));

	const simhw_gpx_point_t route[2] = {
		{ 37.7749, -122.4194, 10.0, 0.0 },
		{ 37.7759, -122.4194, 20.0, 10.0 },
	};
	simhw_gpx_sample_t mid;
	assert(simhw_gpx_sample_at(route, 2, 5.0, false, &mid));
	assert(fabs(mid.lat - 37.7754) < 1e-6);
	assert(fabs(mid.ele - 15.0) < 1e-6);
	assert(mid.speed_mps > 10.0 && mid.speed_mps < 12.0);
	assert(mid.bearing_deg < 1.0 || mid.bearing_deg > 359.0);

	// Loop wrap at t = 15.0 s == t = 5.0 s
	simhw_gpx_sample_t looped;
	assert(simhw_gpx_sample_at(route, 2, 15.0, true, &looped));
	assert(fabs(looped.lat - mid.lat) < 1e-6);
}

static void test_camera_pattern_and_nv12(void) {
	uint8_t bgra0[64 * 32 * 4];
	uint8_t bgra1[64 * 32 * 4];
	simhw_fill_bgra_testpattern(bgra0, 64, 32, 0);
	simhw_fill_bgra_testpattern(bgra1, 64, 32, 2);
	assert(bgra0[3] == 255);
	assert(memcmp(bgra0, bgra1, sizeof(bgra0)) != 0);

	uint8_t y_plane[64 * 32];
	uint8_t uv_plane[64 * 16];
	assert(simhw_bgra_to_nv12(bgra0, 64, 32, y_plane, uv_plane));
	assert(!simhw_bgra_to_nv12(bgra0, 63, 32, y_plane, uv_plane)); // odd width rejected
}

int main(void) {
	test_b64url_roundtrip();
	test_ecdsa_p1363_to_der();
	test_storekit_jws_parse_and_reject();
	test_glob_and_gpx_100hz();
	test_camera_pattern_and_nv12();
	puts("storekit_jws_test: all assertions passed");
	return 0;
}
