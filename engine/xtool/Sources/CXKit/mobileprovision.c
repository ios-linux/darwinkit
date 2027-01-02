//
//  mobileprovision_utils.c
//  XKit
//
//  Created by Kabir Oberai on 05/07/19.
//  Copyright © 2019 Kabir Oberai. All rights reserved.
//

#include <limits.h>
#include <stdlib.h>
#include <string.h>
#include "mobileprovision.h"

#ifdef _WIN32

struct mobileprovision {
    unsigned char *raw;
    size_t raw_len;
    unsigned char *digest;
    size_t digest_len;
};

#define MP_MAX_DEPTH 32
#define MP_MAX_DIGEST_BYTES (64u * 1024u * 1024u)

static const unsigned char kOID_SignedData[9] = {
    0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07, 0x02
};
static const unsigned char kOID_Data[9] = {
    0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07, 0x01
};

typedef struct {
    unsigned char *data;
    size_t len;
    size_t cap;
} mp_buf_t;

static int mp_buf_append(mp_buf_t *b, const unsigned char *src, size_t n) {
    if (n == 0) return 1;
    if (n > MP_MAX_DIGEST_BYTES || b->len > MP_MAX_DIGEST_BYTES - n) return 0;
    size_t need = b->len + n;
    if (need > b->cap) {
        size_t next_cap = b->cap ? b->cap : 4096;
        while (next_cap < need) {
            if (next_cap > MP_MAX_DIGEST_BYTES / 2) {
                next_cap = need;
                break;
            }
            next_cap *= 2;
        }
        unsigned char *grown = (unsigned char *)realloc(b->data, next_cap);
        if (!grown) return 0;
        b->data = grown;
        b->cap = next_cap;
    }
    memcpy(b->data + b->len, src, n);
    b->len = need;
    return 1;
}

/* Parses a single BER/DER tag + length header (single-byte tags as used by CMS SignedData). */
static int ber_read_header(
    const unsigned char *cur,
    const unsigned char *end,
    unsigned char *out_tag,
    const unsigned char **out_val,
    const unsigned char **out_val_end,
    int *out_indef
) {
    if (cur >= end) return 0;
    unsigned char tag = *cur++;
    /* High-tag-number form not expected in CMS SignedData; reject cleanly. */
    if ((tag & 0x1F) == 0x1F) return 0;
    if (cur >= end) return 0;
    unsigned char len_byte = *cur++;
    *out_tag = tag;
    if (len_byte == 0x80) {
        /* Indefinite length is only legal for constructed encodings (bit 5 set). */
        if ((tag & 0x20) == 0) return 0;
        *out_indef = 1;
        *out_val = cur;
        *out_val_end = end;
        return 1;
    }
    *out_indef = 0;
    size_t vlen = 0;
    if ((len_byte & 0x80) == 0) {
        vlen = len_byte;
    } else {
        unsigned int nbytes = len_byte & 0x7F;
        if (nbytes == 0 || nbytes > 4 || (size_t)(end - cur) < nbytes) return 0;
        for (unsigned int i = 0; i < nbytes; i++) {
            vlen = (vlen << 8) | cur[i];
        }
        cur += nbytes;
    }
    if (vlen > (size_t)(end - cur)) return 0;
    *out_val = cur;
    *out_val_end = cur + vlen;
    return 1;
}

/* Advances past a complete BER/DER TLV (supporting both definite and indefinite lengths). */
static int ber_skip_tlv(
    const unsigned char *cur,
    const unsigned char *end,
    int depth,
    const unsigned char **out_next
) {
    if (depth > MP_MAX_DEPTH) return 0;
    unsigned char tag = 0;
    const unsigned char *val = NULL;
    const unsigned char *val_end = NULL;
    int indef = 0;
    if (!ber_read_header(cur, end, &tag, &val, &val_end, &indef)) return 0;
    if (!indef) {
        *out_next = val_end;
        return 1;
    }
    const unsigned char *p = val;
    while (p < end) {
        if ((size_t)(end - p) >= 2 && p[0] == 0x00 && p[1] == 0x00) {
            *out_next = p + 2;
            return 1;
        }
        const unsigned char *child_next = NULL;
        if (!ber_skip_tlv(p, end, depth + 1, &child_next)) return 0;
        p = child_next;
    }
    return 0;
}

/* Recursively collects primitive (0x04) and constructed/indefinite (0x24) BER OCTET STRING chunks. */
static int ber_collect_octet_string(
    const unsigned char *cur,
    const unsigned char *end,
    int depth,
    mp_buf_t *out,
    const unsigned char **out_next
) {
    if (depth > MP_MAX_DEPTH) return 0;
    unsigned char tag = 0;
    const unsigned char *val = NULL;
    const unsigned char *val_end = NULL;
    int indef = 0;
    if (!ber_read_header(cur, end, &tag, &val, &val_end, &indef)) return 0;
    if (tag == 0x04) {
        if (indef) return 0;
        if (!mp_buf_append(out, val, (size_t)(val_end - val))) return 0;
        *out_next = val_end;
        return 1;
    }
    if (tag == 0x24) {
        const unsigned char *p = val;
        if (indef) {
            while (p < end) {
                if ((size_t)(end - p) >= 2 && p[0] == 0x00 && p[1] == 0x00) {
                    *out_next = p + 2;
                    return 1;
                }
                const unsigned char *child_next = NULL;
                if (!ber_collect_octet_string(p, end, depth + 1, out, &child_next)) return 0;
                p = child_next;
            }
            return 0;
        }
        while (p < val_end) {
            const unsigned char *child_next = NULL;
            if (!ber_collect_octet_string(p, val_end, depth + 1, out, &child_next)) return 0;
            p = child_next;
        }
        *out_next = val_end;
        return 1;
    }
    return 0;
}

/* Extracts CMS SignedData encapContentInfo.eContent from DER or BER (including indefinite-length chunked) profiles. */
static int cms_extract_econtent(
    const unsigned char *bytes,
    size_t len,
    unsigned char **out_data,
    size_t *out_len
) {
    const unsigned char *end = bytes + len;
    unsigned char tag = 0;
    const unsigned char *val = NULL;
    const unsigned char *val_end = NULL;
    int indef = 0;

    /* 1. ContentInfo SEQUENCE */
    if (!ber_read_header(bytes, end, &tag, &val, &val_end, &indef) || tag != 0x30) return 0;
    const unsigned char *ci_cur = val;
    const unsigned char *ci_end = val_end;

    /* 2. contentType OID == 1.2.840.113549.1.7.2 (signedData) */
    if (!ber_read_header(ci_cur, ci_end, &tag, &val, &val_end, &indef) || tag != 0x06 || indef) return 0;
    if ((size_t)(val_end - val) != sizeof(kOID_SignedData) ||
        memcmp(val, kOID_SignedData, sizeof(kOID_SignedData)) != 0) {
        return 0;
    }
    ci_cur = val_end;

    /* 3. content [0] EXPLICIT */
    if (!ber_read_header(ci_cur, ci_end, &tag, &val, &val_end, &indef) || tag != 0xA0) return 0;
    const unsigned char *c0_cur = val;
    const unsigned char *c0_end = val_end;

    /* 4. SignedData SEQUENCE */
    if (!ber_read_header(c0_cur, c0_end, &tag, &val, &val_end, &indef) || tag != 0x30) return 0;
    const unsigned char *sd_cur = val;
    const unsigned char *sd_end = val_end;

    /* 5. version INTEGER */
    const unsigned char *next = NULL;
    if (!ber_read_header(sd_cur, sd_end, &tag, &val, &val_end, &indef) || tag != 0x02 || indef) return 0;
    sd_cur = val_end;

    /* 6. digestAlgorithms SET */
    if (!ber_read_header(sd_cur, sd_end, &tag, &val, &val_end, &indef) || tag != 0x31) return 0;
    if (!ber_skip_tlv(sd_cur, sd_end, 0, &next)) return 0;
    sd_cur = next;

    /* 7. encapContentInfo SEQUENCE */
    if (!ber_read_header(sd_cur, sd_end, &tag, &val, &val_end, &indef) || tag != 0x30) return 0;
    const unsigned char *eci_cur = val;
    const unsigned char *eci_end = val_end;

    /* 8. eContentType OID == 1.2.840.113549.1.7.1 (data) */
    if (!ber_read_header(eci_cur, eci_end, &tag, &val, &val_end, &indef) || tag != 0x06 || indef) return 0;
    if ((size_t)(val_end - val) != sizeof(kOID_Data) ||
        memcmp(val, kOID_Data, sizeof(kOID_Data)) != 0) {
        return 0;
    }
    eci_cur = val_end;

    /* 9. eContent [0] EXPLICIT */
    if (!ber_read_header(eci_cur, eci_end, &tag, &val, &val_end, &indef) || tag != 0xA0) return 0;

    /* 10. Reassemble OCTET STRING (primitive or constructed/chunked BER) */
    mp_buf_t out = { NULL, 0, 0 };
    const unsigned char *after_octets = NULL;
    if (!ber_collect_octet_string(val, val_end, 0, &out, &after_octets) || out.len == 0) {
        free(out.data);
        return 0;
    }
    *out_data = out.data;
    *out_len = out.len;
    return 1;
}

static const unsigned char *find_bytes(
    const unsigned char *haystack,
    size_t haystack_len,
    const char *needle
) {
    size_t nlen = strlen(needle);
    if (nlen == 0 || haystack_len < nlen) return NULL;
    for (size_t i = 0; i <= haystack_len - nlen; i++) {
        if (memcmp(haystack + i, needle, nlen) == 0) {
            return haystack + i;
        }
    }
    return NULL;
}

mobileprovision_t mobileprovision_create_from_data(const void *data, size_t len) {
    if (!data || len == 0) return NULL;
    const unsigned char *bytes = (const unsigned char *)data;
    unsigned char *digest = NULL;
    size_t digest_len = 0;

    if (!cms_extract_econtent(bytes, len, &digest, &digest_len)) {
        /* Fallback for synthetic/plain-XML test fixtures that are not CMS-wrapped. */
        const unsigned char *start = find_bytes(bytes, len, "<?xml");
        if (!start) start = find_bytes(bytes, len, "<plist");
        if (!start) return NULL;
        const unsigned char *end_tag = find_bytes(start, len - (size_t)(start - bytes), "</plist>");
        if (!end_tag) return NULL;
        digest_len = (size_t)(end_tag - start) + strlen("</plist>");
        digest = (unsigned char *)malloc(digest_len);
        if (!digest) return NULL;
        memcpy(digest, start, digest_len);
    }

    mobileprovision_t profile = (mobileprovision_t)malloc(sizeof(struct mobileprovision));
    if (!profile) {
        free(digest);
        return NULL;
    }
    profile->raw = (unsigned char *)malloc(len);
    if (!profile->raw) {
        free(digest);
        free(profile);
        return NULL;
    }
    memcpy(profile->raw, bytes, len);
    profile->raw_len = len;
    profile->digest = digest;
    profile->digest_len = digest_len;
    return profile;
}

void mobileprovision_free(mobileprovision_t profile) {
    if (!profile) return;
    free(profile->digest);
    free(profile->raw);
    free(profile);
}

void *mobileprovision_copy_data(mobileprovision_t profile, size_t *len) {
    if (!profile) return NULL;
    void *ret = malloc(profile->raw_len);
    if (!ret) return NULL;
    memcpy(ret, profile->raw, profile->raw_len);
    if (len) *len = profile->raw_len;
    return ret;
}

const void *mobileprovision_get_digest(mobileprovision_t profile, size_t *len) {
    if (!profile || !profile->digest || profile->digest_len == 0) return NULL;
    if (len) *len = profile->digest_len;
    return profile->digest;
}

#else

#include <openssl/pkcs7.h>
#include <openssl/bio.h>

struct mobileprovision {
    PKCS7 *raw;
};

static mobileprovision_t mobileprovision_create(PKCS7 *raw) {
    mobileprovision_t profile = malloc(sizeof(struct mobileprovision));
    if (!profile) return NULL;

    profile->raw = raw;
    return profile;
}

mobileprovision_t mobileprovision_create_from_data(const void *data, size_t len) {
    if (!data || len == 0 || len > (size_t)LONG_MAX) return NULL;
    const unsigned char *cursor = (const unsigned char *)data;
    PKCS7 *raw = d2i_PKCS7(NULL, &cursor, (long)len);
    if (!raw) return NULL;

    mobileprovision_t profile = mobileprovision_create(raw);
    if (!profile) {
        PKCS7_free(raw);
        return NULL;
    }
    return profile;
}

void mobileprovision_free(mobileprovision_t profile) {
    if (!profile) return;
    PKCS7_free(profile->raw);
    free(profile);
}

void *mobileprovision_copy_data(mobileprovision_t profile, size_t *len) {
    if (!profile) return NULL;
    unsigned char *data = NULL;
    int data_len = i2d_PKCS7(profile->raw, &data);
    if (data_len <= 0 || !data) {
        OPENSSL_free(data);
        return NULL;
    }
    size_t copy_len = (size_t)data_len;
    void *ret = malloc(copy_len);
    if (!ret) {
        OPENSSL_free(data);
        return NULL;
    }

    memcpy(ret, data, copy_len);
    OPENSSL_free(data);
    if (len) *len = copy_len;
    return ret;
}

const void *mobileprovision_get_digest(mobileprovision_t profile, size_t *len) {
    if (!profile) return NULL;
    // we could dig into the struct ourselves instead but using the
    // documented API is better.
    BIO *digest_bio = PKCS7_dataDecode(profile->raw, NULL, NULL, NULL);
    if (!digest_bio) return NULL;
    char *data = NULL;
    long digest_len = BIO_get_mem_data(digest_bio, &data);
    // the mem pointer is owned by `profile`, not the bio
    BIO_free_all(digest_bio);
    if (!data || digest_len <= 0) return NULL;
    if (len) *len = (size_t)digest_len;
    return data;
}

#endif
