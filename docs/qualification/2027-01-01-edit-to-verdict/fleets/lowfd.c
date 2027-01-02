// lowfd.c: posix_spawn refuses descriptors >= 10240 (EBADF). Keep four low ones from the start, and dup a high one onto one of them when it's handed to a child.
#include <fcntl.h>
#include <spawn.h>
#include <unistd.h>
#define N 4
static int low[N]; static int next_low;
__attribute__((constructor)) static void reserve(void) {
  for (int i = 0; i < N; i++) low[i] = open("/dev/null", O_RDONLY | O_CLOEXEC);
}
static void give_back(void) {
  int null = open("/dev/null", O_RDONLY | O_CLOEXEC);
  for (int i = 0; i < N; i++) { dup2(null, low[i]); fcntl(low[i], F_SETFD, FD_CLOEXEC); }
  close(null);
}
static int adddup2(posix_spawn_file_actions_t *a, int fd, int to) {
  if (fd >= 10240) {
    int l = low[__sync_fetch_and_add(&next_low, 1) % N];
    if (dup2(fd, l) >= 0) { fcntl(l, F_SETFD, FD_CLOEXEC); fd = l; }
  }
  return posix_spawn_file_actions_adddup2(a, fd, to);
}
// The spawn is over: put /dev/null back, or this process keeps the child's end of a pipe open and never reads its end of file.
// posix_spawnp tries each PATH directory through posix_spawn: give back only after the last.
static __thread int inside_p;
static int spawned(pid_t *pid, const char *path, const posix_spawn_file_actions_t *a, const posix_spawnattr_t *t, char *const argv[], char *const envp[]) {
  int r = posix_spawn(pid, path, a, t, argv, envp); if (!inside_p) give_back(); return r;
}
static int spawnedp(pid_t *pid, const char *path, const posix_spawn_file_actions_t *a, const posix_spawnattr_t *t, char *const argv[], char *const envp[]) {
  inside_p = 1; int r = posix_spawnp(pid, path, a, t, argv, envp); inside_p = 0; give_back(); return r;
}
__attribute__((used, section("__DATA,__interpose"))) static struct { const void *new, *old; } swap[] = {{(void *)spawned, (void *)posix_spawn}, {(void *)spawnedp, (void *)posix_spawnp}, {(void *)adddup2, (void *)posix_spawn_file_actions_adddup2}};
