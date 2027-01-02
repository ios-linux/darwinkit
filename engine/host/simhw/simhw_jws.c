// Wave S Virtual Hardware Suite (simhw): pure C11 core algorithms shared by guest shims & unit tests.
#include "simhw_jws.h"

#include <math.h>
#include <string.h>

static const char kB64UrlTable[64] =
    "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

static int b64url_val(unsigned char c) {
	if (c >= 'A' && c <= 'Z') return (int)(c - 'A');
	if (c >= 'a' && c <= 'z') return (int)(c - 'a') + 26;
	if (c >= '0' && c <= '9') return (int)(c - '0') + 52;
	if (c == '-') return 62;
	if (c == '_') return 63;
	return -1;
}

size_t simhw_b64url_encode(const uint8_t* src, size_t src_len, char* dst, size_t dst_cap) {
	if (!dst || dst_cap == 0) return 0;
	if (src_len == 0) {
		dst[0] = '\0';
		return 0;
	}
	if (!src) return 0;
	size_t full = src_len / 3;
	size_t rem = src_len % 3;
	size_t need = full * 4 + (rem == 0 ? 0 : rem + 1);
	if (need + 1 > dst_cap) return 0;

	size_t out = 0;
	for (size_t i = 0; i < full; i++) {
		uint32_t v = ((uint32_t)src[i * 3] << 16) |
		             ((uint32_t)src[i * 3 + 1] << 8) |
		             (uint32_t)src[i * 3 + 2];
		dst[out++] = kB64UrlTable[(v >> 18) & 0x3f];
		dst[out++] = kB64UrlTable[(v >> 12) & 0x3f];
		dst[out++] = kB64UrlTable[(v >> 6) & 0x3f];
		dst[out++] = kB64UrlTable[v & 0x3f];
	}
	if (rem == 1) {
		uint32_t v = (uint32_t)src[full * 3] << 16;
		dst[out++] = kB64UrlTable[(v >> 18) & 0x3f];
		dst[out++] = kB64UrlTable[(v >> 12) & 0x3f];
	} else if (rem == 2) {
		uint32_t v = ((uint32_t)src[full * 3] << 16) | ((uint32_t)src[full * 3 + 1] << 8);
		dst[out++] = kB64UrlTable[(v >> 18) & 0x3f];
		dst[out++] = kB64UrlTable[(v >> 12) & 0x3f];
		dst[out++] = kB64UrlTable[(v >> 6) & 0x3f];
	}
	dst[out] = '\0';
	return out;
}

bool simhw_b64url_decode(const char* src, size_t src_len, uint8_t* dst, size_t dst_cap, size_t* out_len) {
	if (!out_len) return false;
	*out_len = 0;
	if (src_len == 0) return true;
	if (!src || !dst) return false;
	if ((src_len % 4) == 1) return false; // impossible base64url length

	size_t i = 0;
	size_t o = 0;
	while (i < src_len) {
		size_t chunk = src_len - i;
		if (chunk > 4) chunk = 4;
		int v0 = b64url_val((unsigned char)src[i]);
		int v1 = b64url_val((unsigned char)src[i + 1]);
		if (v0 < 0 || v1 < 0) return false;
		if (o >= dst_cap) return false;
		dst[o++] = (uint8_t)((v0 << 2) | (v1 >> 4));
		if (chunk >= 3) {
			int v2 = b64url_val((unsigned char)src[i + 2]);
			if (v2 < 0) return false;
			if (o >= dst_cap) return false;
			dst[o++] = (uint8_t)(((v1 & 0x0f) << 4) | (v2 >> 2));
			if (chunk == 4) {
				int v3 = b64url_val((unsigned char)src[i + 3]);
				if (v3 < 0) return false;
				if (o >= dst_cap) return false;
				dst[o++] = (uint8_t)(((v2 & 0x03) << 6) | v3);
			}
		}
		i += chunk;
	}
	*out_len = o;
	return true;
}

static size_t encode_der_uint32b(const uint8_t in[32], uint8_t out[35]) {
	size_t start = 0;
	while (start < 31 && in[start] == 0) start++;
	size_t len = 32 - start;
	bool pad = (in[start] & 0x80u) != 0;
	out[0] = 0x02;
	out[1] = (uint8_t)(len + (pad ? 1 : 0));
	size_t pos = 2;
	if (pad) out[pos++] = 0x00;
	memcpy(out + pos, in + start, len);
	return pos + len;
}

bool simhw_ecdsa_p1363_to_der(const uint8_t raw[64], uint8_t* dst, size_t dst_cap, size_t* out_len) {
	if (!raw || !dst || !out_len) return false;
	uint8_t r[35], s[35];
	size_t rlen = encode_der_uint32b(raw, r);
	size_t slen = encode_der_uint32b(raw + 32, s);
	size_t total = 2 + rlen + slen;
	if (total > dst_cap) return false;
	dst[0] = 0x30;
	dst[1] = (uint8_t)(rlen + slen);
	memcpy(dst + 2, r, rlen);
	memcpy(dst + 2 + rlen, s, slen);
	*out_len = total;
	return true;
}

bool simhw_json_find_string(const char* json, const char* key, char* out, size_t out_cap) {
	if (!json || !key || !out || out_cap == 0) return false;
	size_t klen = strlen(key);
	const char* p = json;
	while (*p) {
		const char* q = strchr(p, '"');
		if (!q) return false;
		const char* ks = q + 1;
		const char* ke = ks;
		while (*ke && *ke != '"') {
			if (*ke == '\\' && ke[1]) ke += 2;
			else ke++;
		}
		if (*ke != '"') return false;
		bool match = ((size_t)(ke - ks) == klen && memcmp(ks, key, klen) == 0);
		p = ke + 1;
		while (*p == ' ' || *p == '\t' || *p == '\r' || *p == '\n') p++;
		if (!match || *p != ':') continue;
		p++;
		while (*p == ' ' || *p == '\t' || *p == '\r' || *p == '\n') p++;
		if (*p != '"') return false;
		p++;
		size_t o = 0;
		while (*p && *p != '"') {
			char ch = *p++;
			if (ch == '\\' && *p) {
				char esc = *p++;
				switch (esc) {
					case '"': ch = '"'; break;
					case '\\': ch = '\\'; break;
					case '/': ch = '/'; break;
					case 'n': ch = '\n'; break;
					case 'r': ch = '\r'; break;
					case 't': ch = '\t'; break;
					default: ch = esc; break;
				}
			}
			if (o + 1 >= out_cap) return false;
			out[o++] = ch;
		}
		if (*p != '"') return false;
		out[o] = '\0';
		return true;
	}
	return false;
}

bool simhw_jws_parse_es256(const char* jws, simhw_jws_parsed_t* out) {
	if (!jws || !out) return false;
	memset(out, 0, sizeof(*out));
	const char* dot1 = strchr(jws, '.');
	if (!dot1 || dot1 == jws) return false;
	const char* dot2 = strchr(dot1 + 1, '.');
	if (!dot2 || dot2 == dot1 + 1) return false;
	if (strchr(dot2 + 1, '.') != NULL) return false; // reject > 3 segments

	size_t h_b64_len = (size_t)(dot1 - jws);
	size_t p_b64_len = (size_t)(dot2 - (dot1 + 1));
	size_t s_b64_len = strlen(dot2 + 1);
	if (s_b64_len == 0) return false;

	size_t h_len = 0, p_len = 0, s_len = 0;
	if (!simhw_b64url_decode(jws, h_b64_len, (uint8_t*)out->header_json, sizeof(out->header_json) - 1, &h_len))
		return false;
	out->header_json[h_len] = '\0';

	if (!simhw_b64url_decode(dot1 + 1, p_b64_len, (uint8_t*)out->payload_json, sizeof(out->payload_json) - 1, &p_len))
		return false;
	out->payload_json[p_len] = '\0';

	if (!simhw_b64url_decode(dot2 + 1, s_b64_len, out->sig_raw, sizeof(out->sig_raw), &s_len))
		return false;
	if (s_len != 64) return false;

	char alg[32];
	if (!simhw_json_find_string(out->header_json, "alg", alg, sizeof(alg))) return false;
	if (strcmp(alg, "ES256") != 0) return false;

	out->signing_input_len = (size_t)(dot2 - jws);
	out->has_x5c = strstr(out->header_json, "\"x5c\"") != NULL;
	return true;
}

bool simhw_glob_match(const char* pattern, const char* text) {
	if (!pattern || !text) return false;
	const char* star = NULL;
	const char* ss = NULL;
	while (*text) {
		if (*pattern == '*') {
			star = pattern++;
			ss = text;
			continue;
		}
		if (*pattern == '?' || *pattern == *text) {
			pattern++;
			text++;
			continue;
		}
		if (star) {
			pattern = star + 1;
			text = ++ss;
			continue;
		}
		return false;
	}
	while (*pattern == '*') pattern++;
	return *pattern == '\0';
}

static double deg2rad(double d) {
	return d * (3.14159265358979323846 / 180.0);
}

static double rad2deg(double r) {
	return r * (180.0 / 3.14159265358979323846);
}

double simhw_haversine_m(double lat1, double lon1, double lat2, double lon2) {
	const double R = 6371000.0;
	double dlat = deg2rad(lat2 - lat1);
	double dlon = deg2rad(lon2 - lon1);
	double s1 = sin(dlat * 0.5);
	double s2 = sin(dlon * 0.5);
	double a = s1 * s1 + cos(deg2rad(lat1)) * cos(deg2rad(lat2)) * s2 * s2;
	if (a < 0.0) a = 0.0;
	if (a > 1.0) a = 1.0;
	return 2.0 * R * asin(sqrt(a));
}

double simhw_bearing_deg(double lat1, double lon1, double lat2, double lon2) {
	double phi1 = deg2rad(lat1);
	double phi2 = deg2rad(lat2);
	double dlam = deg2rad(lon2 - lon1);
	double y = sin(dlam) * cos(phi2);
	double x = cos(phi1) * sin(phi2) - sin(phi1) * cos(phi2) * cos(dlam);
	double b = fmod(rad2deg(atan2(y, x)) + 360.0, 360.0);
	return b < 0.0 ? b + 360.0 : b;
}

bool simhw_gpx_sample_at(const simhw_gpx_point_t* pts, size_t count, double t_s, bool loop_route, simhw_gpx_sample_t* out) {
	if (!pts || count == 0 || !out || !isfinite(t_s) || t_s < 0.0) return false;
	if (count == 1) {
		out->t_s = t_s;
		out->lat = pts[0].lat;
		out->lon = pts[0].lon;
		out->ele = pts[0].ele;
		out->speed_mps = 0.0;
		out->bearing_deg = 0.0;
		return true;
	}
	double total = pts[count - 1].t_s;
	double q = 0.0;
	if (total > 0.0) {
		q = loop_route ? fmod(t_s, total) : (t_s < total ? t_s : total);
	}
	size_t idx = 0;
	while (idx + 1 < count && pts[idx + 1].t_s < q) idx++;
	size_t next = (idx + 1 < count) ? idx + 1 : count - 1;
	const simhw_gpx_point_t* a = &pts[idx];
	const simhw_gpx_point_t* b = &pts[next];
	double dt = b->t_s - a->t_s;
	double frac = (dt > 0.0) ? (q - a->t_s) / dt : 0.0;
	if (frac < 0.0) frac = 0.0;
	if (frac > 1.0) frac = 1.0;

	out->t_s = t_s;
	out->lat = a->lat + (b->lat - a->lat) * frac;
	out->lon = a->lon + (b->lon - a->lon) * frac;
	out->ele = a->ele + (b->ele - a->ele) * frac;
	out->speed_mps = (dt > 0.0) ? (simhw_haversine_m(a->lat, a->lon, b->lat, b->lon) / dt) : 0.0;
	out->bearing_deg = simhw_bearing_deg(a->lat, a->lon, b->lat, b->lon);
	return true;
}

void simhw_fill_bgra_testpattern(uint8_t* bgra, uint32_t width, uint32_t height, uint64_t frame_index) {
	if (!bgra || width == 0 || height == 0) return;
	// 8 SMPTE-inspired color bars (B, G, R, A)
	static const uint8_t bars[8][4] = {
		{ 235, 235, 235, 255 }, // white
		{  16, 235, 235, 255 }, // yellow
		{ 235, 235,  16, 255 }, // cyan
		{  16, 235,  16, 255 }, // green
		{ 235,  16, 235, 255 }, // magenta
		{  16,  16, 235, 255 }, // red
		{ 235,  16,  16, 255 }, // blue
		{  16,  16,  16, 255 }, // black
	};
	uint32_t bar_y = (uint32_t)((frame_index * 4u) % height);
	uint32_t band_h = height >= 16 ? height / 16 : 1;
	for (uint32_t y = 0; y < height; y++) {
		uint8_t* row = bgra + (size_t)y * width * 4u;
		bool moving = (y >= bar_y && y < bar_y + band_h);
		for (uint32_t x = 0; x < width; x++) {
			uint32_t b = (uint32_t)(((uint64_t)x * 8u) / width);
			if (b > 7) b = 7;
			const uint8_t* c = bars[b];
			if (moving) {
				row[x * 4 + 0] = (uint8_t)(255u - c[0]);
				row[x * 4 + 1] = (uint8_t)(255u - c[1]);
				row[x * 4 + 2] = (uint8_t)(255u - c[2]);
				row[x * 4 + 3] = 255u;
			} else {
				row[x * 4 + 0] = c[0];
				row[x * 4 + 1] = c[1];
				row[x * 4 + 2] = c[2];
				row[x * 4 + 3] = c[3];
			}
		}
	}
}

static uint8_t clamp_u8(int v) {
	return (uint8_t)(v < 0 ? 0 : (v > 255 ? 255 : v));
}

bool simhw_bgra_to_nv12(const uint8_t* bgra, uint32_t width, uint32_t height, uint8_t* y_plane, uint8_t* uv_plane) {
	if (!bgra || !y_plane || !uv_plane || width == 0 || height == 0 || (width & 1u) || (height & 1u))
		return false;
	for (uint32_t y = 0; y < height; y++) {
		for (uint32_t x = 0; x < width; x++) {
			const uint8_t* p = bgra + ((size_t)y * width + x) * 4u;
			int b = p[0], g = p[1], r = p[2];
			int luma = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
			y_plane[(size_t)y * width + x] = clamp_u8(luma);
		}
	}
	for (uint32_t y = 0; y < height; y += 2) {
		for (uint32_t x = 0; x < width; x += 2) {
			int r = 0, g = 0, b = 0;
			for (uint32_t dy = 0; dy < 2; dy++) {
				for (uint32_t dx = 0; dx < 2; dx++) {
					const uint8_t* p = bgra + ((size_t)(y + dy) * width + (x + dx)) * 4u;
					b += p[0];
					g += p[1];
					r += p[2];
				}
			}
			r >>= 2; g >>= 2; b >>= 2;
			int u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
			int v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
			size_t idx = ((size_t)(y / 2) * width) + x;
			uv_plane[idx] = clamp_u8(u);
			uv_plane[idx + 1] = clamp_u8(v);
		}
	}
	return true;
}
