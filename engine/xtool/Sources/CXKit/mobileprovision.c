//
//  mobileprovision_utils.c
//  XKit
//
//  Created by Kabir Oberai on 05/07/19.
//  Copyright © 2019 Kabir Oberai. All rights reserved.
//

#include <stdlib.h>
#include <string.h>
#include "mobileprovision.h"

#ifdef _WIN32

struct mobileprovision {
    unsigned char *raw;
    size_t raw_len;
    size_t plist_off;
    size_t plist_len;
};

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
    const unsigned char *start = find_bytes(bytes, len, "<?xml");
    if (!start) start = find_bytes(bytes, len, "<plist");
    if (!start) return NULL;
    const unsigned char *end_tag = find_bytes(start, len - (size_t)(start - bytes), "</plist>");
    if (!end_tag) return NULL;
    size_t plist_off = (size_t)(start - bytes);
    size_t plist_len = (size_t)(end_tag - start) + strlen("</plist>");

    mobileprovision_t profile = (mobileprovision_t)malloc(sizeof(struct mobileprovision));
    if (!profile) return NULL;
    profile->raw = (unsigned char *)malloc(len);
    if (!profile->raw) {
        free(profile);
        return NULL;
    }
    memcpy(profile->raw, bytes, len);
    profile->raw_len = len;
    profile->plist_off = plist_off;
    profile->plist_len = plist_len;
    return profile;
}

void mobileprovision_free(mobileprovision_t profile) {
    if (!profile) return;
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
    if (!profile) return NULL;
    if (len) *len = profile->plist_len;
    return profile->raw + profile->plist_off;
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
    PKCS7 *raw = NULL;
    d2i_PKCS7(&raw, (const unsigned char **)&data, len);
    if (!raw) return NULL;

    return mobileprovision_create(raw);
}

void mobileprovision_free(mobileprovision_t profile) {
    PKCS7_free(profile->raw);
    free(profile);
}

void *mobileprovision_copy_data(mobileprovision_t profile, size_t *len) {
    unsigned char *data = NULL;
    size_t data_len = i2d_PKCS7(profile->raw, &data);
    if (data_len < 0) return NULL;
    *len = data_len;
    void *ret = malloc(data_len);

    if (!ret) {
        OPENSSL_free(data);
        return NULL;
    }

    memcpy(ret, data, data_len);
    OPENSSL_free(data);
    return ret;
}

const void *mobileprovision_get_digest(mobileprovision_t profile, size_t *len) {
    // we could dig into the struct ourselves instead but using the
    // documented API is better.
    BIO *digest_bio = PKCS7_dataDecode(profile->raw, NULL, NULL, NULL);
    if (!digest_bio) return NULL;
    char *data = NULL;
    long digest_len = BIO_get_mem_data(digest_bio, &data);
    // the mem pointer is owned by `profile`, not the bio
    BIO_free_all(digest_bio);
    if (len) *len = digest_len;
    return data;
}

#endif
