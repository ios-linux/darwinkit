#include "CrashWitness.h"

#include <dlfcn.h>
#include <fcntl.h>
#include <mach-o/loader.h>
#include <signal.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/ucontext.h>
#include <unistd.h>

struct loaded_image {
    uint64_t base;
    uint8_t uuid[16];
};

// Little-endian ARM64 record, consumed only in the job before sanitization.
static struct {
    uint64_t schema, pid, signal, pc, fault_address, protected_page;
    struct loaded_image app, framework;
} report = {.schema = 1};
_Static_assert(sizeof(report) == 96, "crash report wire layout");
static int report_fd = -1;

static int record_image(const struct mach_header_64 *header, uint32_t type, struct loaded_image *image) {
    if (!header || header->magic != MH_MAGIC_64 || header->filetype != type) return -1;
    const uint8_t *command = (const uint8_t *)(header + 1);
    uint32_t remaining = header->sizeofcmds;
    for (uint32_t i = 0; i < header->ncmds && remaining >= sizeof(struct load_command); ++i) {
        const struct load_command *load = (const struct load_command *)command;
        if (load->cmdsize < sizeof(*load) || load->cmdsize > remaining) return -1;
        if (load->cmd == LC_UUID && load->cmdsize == sizeof(struct uuid_command)) {
            image->base = (uintptr_t)header;
            memcpy(image->uuid, ((const struct uuid_command *)command)->uuid, sizeof(image->uuid));
            return 0;
        }
        remaining -= load->cmdsize;
        command += load->cmdsize;
    }
    return -1;
}

static void capture_fault(int sig, siginfo_t *info, void *context) {
    const ucontext_t *state = context;
    report.signal = sig;
    report.pc = state->uc_mcontext->__ss.__pc;
    report.fault_address = (uintptr_t)info->si_addr;
    // Keep the handler async-signal-safe. Returning retries the fault with the default disposition.
    (void)write(report_fd, &report, sizeof(report));
    (void)close(report_fd);
    (void)signal(sig, SIG_DFL);
}

const uint64_t *qualification_arm_crash(const char *path, const void *app_header) {
    // x86Sim inserts dylibs that dyld can enumerate before the app.
    Dl_info framework;
    if (record_image(app_header, MH_EXECUTE, &report.app)
        || !dladdr((const void *)qualification_arm_crash, &framework)
        || record_image(framework.dli_fbase, MH_DYLIB, &report.framework)) return NULL;

    size_t length = (size_t)getpagesize();
    void *page = mmap(NULL, length, PROT_NONE, MAP_PRIVATE | MAP_ANON, -1, 0);
    if (page == MAP_FAILED) return NULL;
    report.pid = (uint64_t)getpid();
    report.protected_page = (uintptr_t)page;
    report_fd = open(path, O_WRONLY | O_CREAT | O_EXCL, 0600);
    if (report_fd >= 0) {
        struct sigaction action = {0};
        action.sa_sigaction = capture_fault;
        action.sa_flags = SA_SIGINFO;
        sigemptyset(&action.sa_mask);
        if (sigaction(SIGBUS, &action, NULL) == 0 && sigaction(SIGSEGV, &action, NULL) == 0) return page;
        close(report_fd);
        unlink(path);
    }
    munmap(page, length);
    return NULL;
}
