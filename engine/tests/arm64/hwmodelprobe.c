// #144: hw.model (and the other identity strings apps size a buffer from) answer as on Apple's simulator.
// A failed length query must leave *oldlenp as it was (XNU copies nothing out on ENOENT).
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/sysctl.h>

int main(void)
{
	const char* names[] = { "hw.model", "hw.product", "hw.target", "hw.machine", "kern.osversion", "hw.nosuchkey" };
	for (unsigned i = 0; i < sizeof(names) / sizeof(names[0]); i++)
	{
		size_t len = 0x7ffff3865fddUL;
		errno = 0;
		int r = sysctlbyname(names[i], NULL, &len, NULL, 0);
		int e = errno;
		char buf[64] = "";
		size_t blen = sizeof(buf);
		if (r == 0 && len <= sizeof(buf))
			sysctlbyname(names[i], buf, &blen, NULL, 0);
		char small[2];
		size_t slen = sizeof(small);
		errno = 0;
		int rs = sysctlbyname(names[i], small, &slen, NULL, 0);
		printf("%-14s rc=%d errno=%d len=%#zx value=\"%s\" small rc=%d errno=%d\n", names[i], r, e, len, buf, rs, errno);
	}
	return 0;
}
