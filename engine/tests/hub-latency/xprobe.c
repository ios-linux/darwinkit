// xprobe: how long until a region of an X window changes, read from the X server itself (MIT-SHM), so a viewer is
// timed by what it actually shows. Commands on stdin, one per line, answers on stdout:
//   win <id> <x> <y> <w> <h>   the region to watch (window coordinates)
//   base                       take the current picture as the baseline
//   wait <ms>                  poll (every ~1 ms) until the region differs from the baseline; prints "changed <us>"
//                              (microseconds since the command arrived) or "timeout"
//   frames <ms>                count distinct pictures over <ms>; prints "frames <n>"
//   bbox                       the box of what differs from the baseline now: "bbox <x> <y> <w> <h>" (region coords)
// Build: cc -O2 -o xprobe xprobe.c -lX11 -lXext
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/extensions/XShm.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ipc.h>
#include <sys/shm.h>
#include <time.h>
#include <unistd.h>

static double now_us(void) {
	struct timespec t;
	clock_gettime(CLOCK_MONOTONIC, &t);
	return t.tv_sec * 1e6 + t.tv_nsec / 1e3;
}

int main(void) {
	Display *d = XOpenDisplay(NULL);
	if (!d) { fprintf(stderr, "xprobe: no display\n"); return 1; }
	Window win = 0;
	int x = 0, y = 0, w = 0, h = 0;
	XImage *img = NULL;
	XShmSegmentInfo shm;
	uint8_t *base = NULL, *prev = NULL;
	size_t n = 0;
	char line[256];
	setvbuf(stdout, NULL, _IOLBF, 0);
	while (fgets(line, sizeof line, stdin)) {
		if (!strncmp(line, "win ", 4)) {
			unsigned long id;
			if (sscanf(line + 4, "%lx %d %d %d %d", &id, &x, &y, &w, &h) != 5) { puts("error"); continue; }
			win = id ? id : DefaultRootWindow(d);  /* 0: the root window */
			if (img) { XShmDetach(d, &shm); XDestroyImage(img); shmdt(shm.shmaddr); }
			XWindowAttributes a;
			XGetWindowAttributes(d, win, &a);
			img = XShmCreateImage(d, a.visual, a.depth, ZPixmap, NULL, &shm, w, h);
			shm.shmid = shmget(IPC_PRIVATE, img->bytes_per_line * img->height, IPC_CREAT | 0600);
			shm.shmaddr = img->data = shmat(shm.shmid, NULL, 0);
			shm.readOnly = False;
			XShmAttach(d, &shm);
			shmctl(shm.shmid, IPC_RMID, NULL);
			n = (size_t)img->bytes_per_line * img->height;
			base = realloc(base, n);
			prev = realloc(prev, n);
			puts("ok");
		} else if (!strncmp(line, "base", 4) && img) {
			XShmGetImage(d, win, img, x, y, AllPlanes);
			memcpy(base, img->data, n);
			puts("ok");
		} else if (!strncmp(line, "wait ", 5) && img) {
			double t0 = now_us(), lim = atof(line + 5) * 1000;
			int found = 0;
			while (now_us() - t0 < lim) {
				XShmGetImage(d, win, img, x, y, AllPlanes);
				// changed: more than a few pixels differ (a cursor blink or dither won't count)
				size_t diff = 0;
				for (size_t i = 0; i < n; i += 4)
					if (abs((int)(uint8_t)img->data[i] - base[i]) + abs((int)(uint8_t)img->data[i + 1] - base[i + 1]) + abs((int)(uint8_t)img->data[i + 2] - base[i + 2]) > 48) diff++;
				if (diff > 20) { printf("changed %.0f\n", now_us() - t0); found = 1; break; }
				usleep(500);
			}
			if (!found) puts("timeout");
		} else if (!strncmp(line, "frames ", 7) && img) {
			double t0 = now_us(), lim = atof(line + 7) * 1000;
			int frames = 0;
			XShmGetImage(d, win, img, x, y, AllPlanes);
			memcpy(prev, img->data, n);
			while (now_us() - t0 < lim) {
				XShmGetImage(d, win, img, x, y, AllPlanes);
				if (memcmp(prev, img->data, n)) { frames++; memcpy(prev, img->data, n); }
				usleep(1000);
			}
			printf("frames %d\n", frames);
		} else if (!strncmp(line, "bbox", 4) && img) {
			// the device screen: where most of the changed pixels are. Rows and columns with few changed pixels (a
			// panel's numbers, a log line, a cursor) are left out: each must have a quarter of the busiest one's count.
			XShmGetImage(d, win, img, x, y, AllPlanes);
			int *rows = calloc(h, sizeof *rows), *cols = calloc(w, sizeof *cols), rmax = 0, cmax = 0;
			for (int yy = 0; yy < h; yy++)
				for (int xx = 0; xx < w; xx++) {
					size_t i = (size_t)yy * img->bytes_per_line + xx * 4;
					if (abs((int)(uint8_t)img->data[i] - base[i]) + abs((int)(uint8_t)img->data[i + 1] - base[i + 1]) + abs((int)(uint8_t)img->data[i + 2] - base[i + 2]) > 48) { rows[yy]++; cols[xx]++; }
				}
			for (int yy = 0; yy < h; yy++) if (rows[yy] > rmax) rmax = rows[yy];
			for (int xx = 0; xx < w; xx++) if (cols[xx] > cmax) cmax = cols[xx];
			int x0 = -1, y0 = -1, x1 = -1, y1 = -1;
			for (int yy = 0; yy < h; yy++) if (rmax && rows[yy] * 4 >= rmax) { if (y0 < 0) y0 = yy; y1 = yy; }
			for (int xx = 0; xx < w; xx++) if (cmax && cols[xx] * 4 >= cmax) { if (x0 < 0) x0 = xx; x1 = xx; }
			free(rows); free(cols);
			if (x1 < 0 || y1 < 0) puts("bbox none"); else printf("bbox %d %d %d %d\n", x0, y0, x1 - x0 + 1, y1 - y0 + 1);
		} else if (!strncmp(line, "dump ", 5) && img) {
			// the base and the current picture as PPM files (PREFIX-base.ppm, PREFIX-now.ppm), to see what changes
			char path[600], *pre = line + 5;
			pre[strcspn(pre, "\n")] = 0;
			XShmGetImage(d, win, img, x, y, AllPlanes);
			for (int k = 0; k < 2; k++) {
				snprintf(path, sizeof path, "%s-%s.ppm", pre, k ? "now" : "base");
				FILE *f = fopen(path, "wb");
				if (!f) continue;
				fprintf(f, "P6 %d %d 255\n", w, h);
				const char *src = k ? img->data : (const char *)base;
				for (int yy = 0; yy < h; yy++)
					for (int xx = 0; xx < w; xx++) { const unsigned char *px = (const unsigned char *)src + (size_t)yy * img->bytes_per_line + xx * 4; fputc(px[2], f); fputc(px[1], f); fputc(px[0], f); }
				fclose(f);
			}
			puts("ok");
		} else puts("error");
	}
	return 0;
}
