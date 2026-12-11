// tests/arm64/setattrprobe.c: setattrlist() with an empty ACL (ATTR_CMN_EXTENDED_SECURITY: a kauth_filesec without
// entries) after other common attributes, as installd's -[MIFileManager _bulkSetPropertiesForPath:...] sets an empty
// ACL with other attributes on every staged file. The attributes are packed in the order of their bits, the ACL after
// all of them; Darling's check (2026-11-28 upstream merge) read it from the wrong place when anything but the
// modification / access time and mode came first: EINVAL, and every app install failed in staging ("setattrlist
// failed", MIInstallerErrorDomain 107). Apple's iOS 27.2 simulator answers 0 to each (this binary, simctl spawn).
// Prints one line per check; "BAD" lines are differences. Exit status: the number of BAD lines.
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/attr.h>
#include <sys/stat.h>
#include <unistd.h>

static int bad;
#define CHECK(ok, ...) do { printf("%s ", (ok) ? "ok " : "BAD"); printf(__VA_ARGS__); printf("\n"); if (!(ok)) bad++; } while (0)

// an empty filesec: magic, null owner and group GUIDs, no ACL (KAUTH_FILESEC_NOACL), flags
static size_t put_filesec(char *p) {
    uint32_t magic = 0x012CC16D, noacl = 0xffffffff, flags = 0;
    memcpy(p, &magic, 4);
    memset(p + 4, 0, 32);
    memcpy(p + 36, &noacl, 4);
    memcpy(p + 40, &flags, 4);
    return 44;
}

// the attributes in bit order, then the ACL's attrreference and the filesec it points to
static int set(const char *path, attrgroup_t common) {
    char buf[512] = {0}, *p = buf;
    struct attrlist al = {0};
    al.bitmapcount = ATTR_BIT_MAP_COUNT;
    al.commonattr = common | ATTR_CMN_EXTENDED_SECURITY;
    struct timespec now;
    clock_gettime(CLOCK_REALTIME, &now);
    if (common & ATTR_CMN_CRTIME) { memcpy(p, &now, sizeof now); p += sizeof now; }
    if (common & ATTR_CMN_MODTIME) { memcpy(p, &now, sizeof now); p += sizeof now; }
    if (common & ATTR_CMN_ACCTIME) { memcpy(p, &now, sizeof now); p += sizeof now; }
    if (common & ATTR_CMN_FNDRINFO) { p += 32; }
    if (common & ATTR_CMN_OWNERID) { uid_t u = getuid(); memcpy(p, &u, 4); p += 4; }
    if (common & ATTR_CMN_GRPID) { gid_t g = getgid(); memcpy(p, &g, 4); p += 4; }
    if (common & ATTR_CMN_ACCESSMASK) { uint32_t m = 0644; memcpy(p, &m, 4); p += 4; }
    if (common & ATTR_CMN_FLAGS) { uint32_t f = 0; memcpy(p, &f, 4); p += 4; }
    attrreference_t ref;
    char *refp = p;
    p += sizeof ref;
    ref.attr_dataoffset = (int32_t)(p - refp);
    ref.attr_length = (uint32_t)put_filesec(p);
    memcpy(refp, &ref, sizeof ref);
    p += ref.attr_length;
    return setattrlist(path, &al, buf, (size_t)(p - buf), 0) == 0 ? 0 : errno;
}

int main(void) {
    char path[] = "/tmp/setattrprobe.XXXXXX";
    int fd = mkstemp(path);
    if (fd < 0) { perror("mkstemp"); return 1; }
    close(fd);
    int e;
    e = set(path, 0);
    CHECK(e == 0, "empty ACL alone: %d", e);
    e = set(path, ATTR_CMN_MODTIME | ATTR_CMN_ACCESSMASK);
    CHECK(e == 0, "modification time, mode, empty ACL: %d", e);
    e = set(path, ATTR_CMN_OWNERID | ATTR_CMN_GRPID | ATTR_CMN_ACCESSMASK | ATTR_CMN_FLAGS);
    CHECK(e == 0, "owner, group, mode, flags, empty ACL: %d", e);
    e = set(path, ATTR_CMN_CRTIME | ATTR_CMN_MODTIME | ATTR_CMN_FNDRINFO);
    CHECK(e == 0, "creation and modification time, Finder info, empty ACL: %d", e);
    unlink(path);
    return bad;
}
