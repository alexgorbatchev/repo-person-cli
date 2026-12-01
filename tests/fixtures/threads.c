/* Preloaded to make thread creation fail the way it does at a process limit. Once a file
 * matches FAIL_GLOB, creations FAIL_FIRST through FAIL_LAST fail. Children are unaffected. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <glob.h>
#include <pthread.h>
#include <stdlib.h>

static char pattern[4096];
static int first, last, count;

__attribute__((constructor)) static void prepare(void) {
  const char *text = getenv("FAIL_GLOB");
  for (int i = 0; text && text[i] && i < 4095; i++) pattern[i] = text[i];
  first = atoi(getenv("FAIL_FIRST"));
  last = atoi(getenv("FAIL_LAST"));
  unsetenv("LD_PRELOAD");
}

int pthread_create(pthread_t *thread, const pthread_attr_t *attributes,
                   void *(*start)(void *), void *argument) {
  static int (*real)(pthread_t *, const pthread_attr_t *, void *(*)(void *), void *);
  glob_t found;
  if (!real) real = dlsym(RTLD_NEXT, "pthread_create");
  if (glob(pattern, 0, NULL, &found) == 0) {
    globfree(&found);
    int number = __sync_add_and_fetch(&count, 1);
    if (number >= first && number <= last) return EAGAIN;
  }
  return real(thread, attributes, start, argument);
}
