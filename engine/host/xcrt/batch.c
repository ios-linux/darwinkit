/* x86Sim xcrt: run a list of commands in the simulator, JOBS at a time: each line of LIST is a command (fields
   separated by TABs, the first the program); its stdout / stderr / status go to OUT/<n>.out, .err, .rc (n from 0) */
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>
extern char **environ;
/* (spawn.h marks these unavailable on tvOS / watchOS; the simulator runtimes have them) */
typedef void *posix_spawn_file_actions_t;
int posix_spawn(pid_t *, const char *, const posix_spawn_file_actions_t *, const void *, char *const[], char *const[]);
int posix_spawn_file_actions_init(posix_spawn_file_actions_t *);
int posix_spawn_file_actions_destroy(posix_spawn_file_actions_t *);
int posix_spawn_file_actions_addopen(posix_spawn_file_actions_t *, int, const char *, int, mode_t);
static pid_t pids[4096];
static void reap(const char *out, int n_total, int block) {
    int st; pid_t p = waitpid(-1, &st, block ? 0 : WNOHANG);
    if (p <= 0) return;
    for (int i = 0; i < n_total; i++) if (pids[i] == p) {
        char path[4096]; snprintf(path, sizeof path, "%s/%d.rc", out, i);
        FILE *r = fopen(path, "w");
        if (r) { fprintf(r, "%d\n", WIFEXITED(st) ? WEXITSTATUS(st) : 128 + WTERMSIG(st)); fclose(r); }
        pids[i] = 0;
    }
}
int main(int argc, char **argv) {
    if (argc < 3) { fprintf(stderr, "usage: batch LIST OUTDIR [JOBS]\n"); return 2; }
    int jobs = argc > 3 ? atoi(argv[3]) : 1, running = 0, n = 0;
    if (jobs < 1) jobs = 1;
    FILE *f = fopen(argv[1], "r");
    if (!f) { perror(argv[1]); return 2; }
    char *line = NULL; size_t cap = 0; ssize_t len;
    while ((len = getline(&line, &cap, f)) > 0 && n < 4096) {
        if (line[len - 1] == '\n') line[--len] = 0;
        if (!len) continue;
        while (running >= jobs) { reap(argv[2], n, 1); running = 0; for (int i = 0; i < n; i++) running += pids[i] != 0; }
        char *copy = strdup(line), *args[256]; int k = 0;
        for (char *p = copy, *t; k < 255 && (t = strsep(&p, "\t")); ) args[k++] = t;
        args[k] = NULL;
        char path[4096];
        posix_spawn_file_actions_t fa; posix_spawn_file_actions_init(&fa);
        snprintf(path, sizeof path, "%s/%d.out", argv[2], n);
        posix_spawn_file_actions_addopen(&fa, 1, path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
        snprintf(path, sizeof path, "%s/%d.err", argv[2], n);
        posix_spawn_file_actions_addopen(&fa, 2, path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
        pid_t pid;
        if (posix_spawn(&pid, args[0], &fa, NULL, args, environ) == 0) { pids[n] = pid; running++; }
        else { snprintf(path, sizeof path, "%s/%d.rc", argv[2], n); FILE *r = fopen(path, "w"); if (r) { fputs("127\n", r); fclose(r); } }
        posix_spawn_file_actions_destroy(&fa);
        n++;
    }
    for (;;) { int any = 0; for (int i = 0; i < n; i++) any |= pids[i] != 0; if (!any) break; reap(argv[2], n, 1); }
    printf("%d commands\n", n);
    return 0;
}
