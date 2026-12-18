/*
 * ferro-rt: the guest-side runtime of FerroDroid.
 *
 * It is linked as a static-pie together with musl libc (MIT) and runs inside
 * the emulated ARM64 CPU. It provides:
 *   - bionic-compatible entry points on top of musl (names prefixed "bionic_";
 *     the host loader binds an APK import "foo" to "bionic_foo" when present,
 *     else to musl's "foo"),
 *   - a small Android framework: ANativeActivity lifecycle, ALooper,
 *     AInputQueue, ANativeWindow (software surface), AAssetManager,
 *     AConfiguration, liblog, system properties,
 *   - a fake JavaVM / JNIEnv so native code that expects Java can start,
 *   - the boot sequence for the three app kinds FerroDroid knows:
 *     NativeActivity APKs, Godot APKs, and plain ELF shared objects.
 *
 * It talks to the host through `svc #0xF000` with the operation in x8.
 *
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */
#include <stdint.h>
#include <stddef.h>
#include <stdarg.h>

/* ------------------------------------------------------------ libc (musl) */
typedef struct _IO_FILE FILE;
extern FILE *const stdin, *const stdout, *const stderr;
void *malloc(size_t);
void *calloc(size_t, size_t);
void *realloc(void *, size_t);
void free(void *);
void *memcpy(void *, const void *, size_t);
void *memset(void *, int, size_t);
int memcmp(const void *, const void *, size_t);
size_t strlen(const char *);
char *strdup(const char *);
char *strchr(const char *, int);
char *strncpy(char *, const char *, size_t);
int strcmp(const char *, const char *);
int strncmp(const char *, const char *, size_t);
char *strrchr(const char *, int);
char *strstr(const char *, const char *);
int snprintf(char *, size_t, const char *, ...);
int vsnprintf(char *, size_t, const char *, va_list);
int vfprintf(FILE *, const char *, va_list);
int fprintf(FILE *, const char *, ...);
int printf(const char *, ...);
int fclose(FILE *);
int feof(FILE *);
int ferror(FILE *);
int fflush(FILE *);
char *fgets(char *, int, FILE *);
int fileno(FILE *);
int fputc(int, FILE *);
int fputs(const char *, FILE *);
unsigned fputwc(int, FILE *);
size_t fread(void *, size_t, size_t, FILE *);
size_t fwrite(const void *, size_t, size_t, FILE *);
int fseek(FILE *, long, int);
int fseeko(FILE *, long, int);
long ftell(FILE *);
long ftello(FILE *);
int getc(FILE *);
int ungetc(int, FILE *);
void rewind(FILE *);
void setbuf(FILE *, char *);
int *__errno_location(void);
__attribute__((noreturn)) void abort(void);
__attribute__((noreturn)) void exit(int);
long syscall(long, ...);
long strtoll(const char *, char **, int);
unsigned long long strtoull(const char *, char **, int);
int usleep(unsigned);
int open(const char *, int, ...);
int close(int);
long read(int, void *, size_t);
long write(int, const void *, size_t);
long lseek(int, long, int);
int pipe(int[2]);
int fcntl(int, int, ...);
struct pollfd { int fd; short events; short revents; };
int poll(struct pollfd *, unsigned long, int);
typedef unsigned long pthread_t;
typedef struct { union { int __i[14]; volatile int __vi[14]; unsigned long __s[7]; } __u; } pthread_attr_t;
typedef struct { union { int __i[10]; volatile int __vi[10]; volatile void *volatile __p[5]; } __u; } pthread_mutex_t;
typedef struct { union { int __i[12]; volatile int __vi[12]; void *__p[6]; } __u; } pthread_cond_t;
typedef unsigned pthread_key_t;
int pthread_create(pthread_t *, const pthread_attr_t *, void *(*)(void *), void *);
pthread_t pthread_self(void);
int pthread_mutex_lock(pthread_mutex_t *);
int pthread_mutex_unlock(pthread_mutex_t *);
int pthread_key_create(pthread_key_t *, void (*)(void *));
void *pthread_getspecific(pthread_key_t);
int pthread_setspecific(pthread_key_t, const void *);
int pthread_join(pthread_t, void **);
int pthread_detach(pthread_t);

#define O_RDONLY 0
#define F_SETFL 4
#define O_NONBLOCK 04000
#define POLLIN 1
#define SEEK_SET 0
#define SEEK_CUR 1
#define SEEK_END 2

/* ------------------------------------------------------------ host calls */
enum {
    OP_LOAD_LIB = 1, OP_NEXT_INIT, OP_APP_INFO, OP_LOG, OP_PRESENT, OP_INPUT_POLL,
    OP_PROP_GET, OP_DLSYM, OP_DLADDR, OP_DL_ITER, OP_ASSET_LIST, OP_SHOULD_STOP,
    OP_MARK, OP_JAVA_CALL, OP_DLERROR, OP_EXIT_REASON, OP_INPUT_PENDING
};

static inline long hc(long op, long a0, long a1, long a2, long a3)
{
    register long x0 __asm__("x0") = a0;
    register long x1 __asm__("x1") = a1;
    register long x2 __asm__("x2") = a2;
    register long x3 __asm__("x3") = a3;
    register long x8 __asm__("x8") = op;
    __asm__ volatile("svc #0xF000" : "+r"(x0) : "r"(x1), "r"(x2), "r"(x3), "r"(x8) : "memory");
    return x0;
}

/* Filled by OP_APP_INFO; the layout is shared with the host (src/hle/rt.rs). */
struct app_info {
    int64_t kind;              /* 1 native-activity, 2 godot, 3 shared-object */
    int64_t width, height, dpi, sdk, refresh_hz;
    int64_t frames;            /* frames to run, 0 = until stopped */
    char main_lib[128];
    char package[128];
    char data_dir[256];
    char entry[128];           /* kind 3: function to call */
    char args[1024];           /* godot: command line, '\n'-separated */
    char model[64];
    char manufacturer[64];
};
static struct app_info g_info;

/* ------------------------------------------------------------ liblog */

int bionic___android_log_write(int prio, const char *tag, const char *msg)
{
    hc(OP_LOG, prio, (long)(tag ? tag : ""), (long)(msg ? msg : ""), 0);
    return 1;
}
int bionic___android_log_vprint(int prio, const char *tag, const char *fmt, va_list ap)
{
    char buf[1024];
    vsnprintf(buf, sizeof buf, fmt ? fmt : "", ap);
    return bionic___android_log_write(prio, tag, buf);
}
int bionic___android_log_print(int prio, const char *tag, const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    int r = bionic___android_log_vprint(prio, tag, fmt, ap);
    va_end(ap);
    return r;
}
void bionic___android_log_assert(const char *cond, const char *tag, const char *fmt, ...)
{
    char buf[1024];
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(buf, sizeof buf, fmt ? fmt : (cond ? cond : "assertion failed"), ap);
    va_end(ap);
    bionic___android_log_write(7, tag, buf);
    abort();
}
int bionic___android_log_buf_write(int buf, int prio, const char *tag, const char *msg)
{
    (void)buf;
    return bionic___android_log_write(prio, tag, msg);
}
int bionic___android_log_is_loggable(int prio, const char *tag, int def)
{
    (void)prio; (void)tag; (void)def;
    return 1;
}
void bionic_android_set_abort_message(const char *msg)
{
    bionic___android_log_write(7, "libc", msg);
}

/* ------------------------------------------------------------ bionic libc shims */
int *bionic___errno(void) { return __errno_location(); }

void bionic___assert2(const char *file, int line, const char *func, const char *msg)
{
    char buf[512];
    snprintf(buf, sizeof buf, "%s:%d: %s: assertion \"%s\" failed", file, line, func, msg);
    bionic___android_log_write(7, "libc", buf);
    abort();
}
void bionic___assert(const char *file, int line, const char *msg)
{
    bionic___assert2(file, line, "?", msg);
}

/* bionic's stdin/stdout/stderr are &__sF[0..2], 152 bytes each on LP64. */
char bionic___sF[3 * 152] __attribute__((aligned(16)));
static FILE *tf(FILE *f)
{
    char *p = (char *)f;
    if (p >= bionic___sF && p < bionic___sF + sizeof bionic___sF) {
        long k = (p - bionic___sF) / 152;
        return k == 0 ? stdin : k == 1 ? stdout : stderr;
    }
    return f;
}
int bionic_fclose(FILE *f) { return (char *)f >= bionic___sF && (char *)f < bionic___sF + sizeof bionic___sF ? 0 : fclose(f); }
int bionic_feof(FILE *f) { return feof(tf(f)); }
int bionic_ferror(FILE *f) { return ferror(tf(f)); }
int bionic_fflush(FILE *f) { return fflush(f ? tf(f) : 0); }
char *bionic_fgets(char *s, int n, FILE *f) { return fgets(s, n, tf(f)); }
int bionic_fileno(FILE *f) { return fileno(tf(f)); }
int bionic_fputc(int c, FILE *f) { return fputc(c, tf(f)); }
int bionic_putc(int c, FILE *f) { return fputc(c, tf(f)); }
int bionic_fputs(const char *s, FILE *f) { return fputs(s, tf(f)); }
unsigned bionic_fputwc(int c, FILE *f) { return fputwc(c, tf(f)); }
size_t bionic_fread(void *p, size_t a, size_t b, FILE *f) { return fread(p, a, b, tf(f)); }
size_t bionic_fwrite(const void *p, size_t a, size_t b, FILE *f) { return fwrite(p, a, b, tf(f)); }
int bionic_fseek(FILE *f, long o, int w) { return fseek(tf(f), o, w); }
int bionic_fseeko(FILE *f, long o, int w) { return fseeko(tf(f), o, w); }
long bionic_ftell(FILE *f) { return ftell(tf(f)); }
long bionic_ftello(FILE *f) { return ftello(tf(f)); }
int bionic_fgetpos(FILE *f, long *pos) { long p = ftello(tf(f)); if (p < 0) return -1; *pos = p; return 0; }
int bionic_fsetpos(FILE *f, const long *pos) { return fseeko(tf(f), *pos, SEEK_SET); }
int bionic_getc(FILE *f) { return getc(tf(f)); }
int bionic_ungetc(int c, FILE *f) { return ungetc(c, tf(f)); }
void bionic_rewind(FILE *f) { rewind(tf(f)); }
void bionic_setbuf(FILE *f, char *b) { setbuf(tf(f), b); }
int bionic_vfprintf(FILE *f, const char *fmt, va_list ap) { return vfprintf(tf(f), fmt, ap); }
int bionic_fprintf(FILE *f, const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    int r = vfprintf(tf(f), fmt, ap);
    va_end(ap);
    return r;
}

/* fortify helpers */
size_t bionic___strlen_chk(const char *s, size_t n) { (void)n; return strlen(s); }
void bionic___FD_SET_chk(int fd, unsigned long *set, size_t sz) { (void)sz; set[fd / 64] |= 1ul << (fd % 64); }
void bionic___FD_CLR_chk(int fd, unsigned long *set, size_t sz) { (void)sz; set[fd / 64] &= ~(1ul << (fd % 64)); }
int bionic___FD_ISSET_chk(int fd, const unsigned long *set, size_t sz) { (void)sz; return (set[fd / 64] >> (fd % 64)) & 1; }
void *bionic___memcpy_chk(void *d, const void *s, size_t n, size_t dn) { (void)dn; return memcpy(d, s, n); }
void *bionic___memset_chk(void *d, int c, size_t n, size_t dn) { (void)dn; return memset(d, c, n); }
int bionic___vsnprintf_chk(char *b, size_t n, int fl, size_t bn, const char *fmt, va_list ap) { (void)fl; (void)bn; return vsnprintf(b, n, fmt, ap); }
int bionic___snprintf_chk(char *b, size_t n, int fl, size_t bn, const char *fmt, ...)
{
    (void)fl; (void)bn;
    va_list ap;
    va_start(ap, fmt);
    int r = vsnprintf(b, n, fmt, ap);
    va_end(ap);
    return r;
}
int bionic___open_2(const char *p, int fl) { return open(p, fl); }
long bionic___read_chk(int fd, void *b, size_t n, size_t bn) { (void)bn; return read(fd, b, n); }

long long bionic_strtoll_l(const char *s, char **e, int b, void *l) { (void)l; return strtoll(s, e, b); }
unsigned long long bionic_strtoull_l(const char *s, char **e, int b, void *l) { (void)l; return strtoull(s, e, b); }

int bionic___cxa_thread_atexit_impl(void (*dtor)(void *), void *obj, void *dso)
{
    /* thread_local destructors are not run (threads are short-lived here) */
    (void)dtor; (void)obj; (void)dso;
    return 0;
}
int bionic___register_atfork(void (*a)(void), void (*b)(void), void (*c)(void), void *d)
{
    (void)a; (void)b; (void)c; (void)d;
    return 0;
}
int bionic_pthread_atfork(void (*a)(void), void (*b)(void), void (*c)(void)) { (void)a; (void)b; (void)c; return 0; }
int bionic_fork(void) { *__errno_location() = 38; return -1; }
int bionic_pthread_gettid_np(pthread_t t)
{
    if (t == pthread_self()) return (int)syscall(178);
    return 0;
}
int bionic___libc_current_sigrtmin(void) { return 34; }
int bionic___libc_current_sigrtmax(void) { return 64; }

/* bionic's sysconf numbering differs from musl's */
long sysconf(int); /* musl's */
long bionic_sysconf(int name)
{
    switch (name) {
    case 0x00: return 131072;      /* ARG_MAX */
    case 0x06: return 100;         /* CLK_TCK */
    case 0x0b: return 32768;       /* OPEN_MAX */
    case 0x27: case 0x28: return 4096; /* PAGESIZE / PAGE_SIZE */
    /* cores and RAM come from the device profile (sched_getaffinity, sysinfo) */
    case 0x60: return sysconf(83); /* NPROCESSORS_CONF */
    case 0x61: return sysconf(84); /* NPROCESSORS_ONLN */
    case 0x62: return sysconf(85); /* PHYS_PAGES */
    case 0x63: return sysconf(86); /* AVPHYS_PAGES */
    default: return -1;
    }
}

int bionic___system_property_get(const char *name, char *value)
{
    return (int)hc(OP_PROP_GET, (long)name, (long)value, 0, 0);
}
const void *bionic___system_property_find(const char *name)
{
    char v[92];
    return hc(OP_PROP_GET, (long)name, (long)v, 0, 0) > 0 ? (const void *)name : (const void *)0;
}
int bionic___system_property_read(const void *pi, char *name, char *value)
{
    if (name) strncpy(name, (const char *)pi, 32);
    return (int)hc(OP_PROP_GET, (long)pi, (long)value, 0, 0);
}
void bionic___system_property_read_callback(const void *pi, void (*cb)(void *, const char *, const char *, uint32_t), void *cookie)
{
    char v[92];
    hc(OP_PROP_GET, (long)pi, (long)v, 0, 0);
    cb(cookie, (const char *)pi, v, 0);
}

int bionic_getaddrinfo(const char *n, const char *s, const void *h, void **r) { (void)n; (void)s; (void)h; *r = 0; return 4; /* EAI_FAIL */ }
void bionic_freeaddrinfo(void *r) { (void)r; }

/* ------------------------------------------------------------ libdl */
struct dl_phdr_info {
    uint64_t addr;
    const char *name;
    const void *phdr;
    uint16_t phnum;
    unsigned long long adds, subs;
    size_t tls_modid;
    void *tls_data;
};
int bionic_dl_iterate_phdr(int (*cb)(struct dl_phdr_info *, size_t, void *), void *data)
{
    struct dl_phdr_info info;
    int r = 0;
    for (long k = 0; hc(OP_DL_ITER, k, (long)&info, 0, 0); k++) {
        r = cb(&info, sizeof info, data);
        if (r) break;
    }
    return r;
}
static void run_pending_inits(void)
{
    void (*f)(int, char **, char **);
    while ((f = (void (*)(int, char **, char **))hc(OP_NEXT_INIT, 0, 0, 0, 0)))
        f(0, 0, 0);
}
void *bionic_dlopen(const char *name, int flags)
{
    (void)flags;
    long h = hc(OP_LOAD_LIB, (long)name, 1, 0, 0);
    if (h) run_pending_inits();
    return (void *)h;
}
void *bionic_android_dlopen_ext(const char *name, int flags, const void *ext) { (void)ext; return bionic_dlopen(name, flags); }
void *bionic_dlsym(void *h, const char *name) { return (void *)hc(OP_DLSYM, (long)h, (long)name, 0, 0); }
void *bionic_dlvsym(void *h, const char *name, const char *v) { (void)v; return bionic_dlsym(h, name); }
int bionic_dlclose(void *h) { (void)h; return 0; }
static char dlerr_buf[256];
char *bionic_dlerror(void)
{
    return hc(OP_DLERROR, (long)dlerr_buf, sizeof dlerr_buf, 0, 0) ? dlerr_buf : 0;
}
typedef struct { const char *fname; void *fbase; const char *sname; void *saddr; } Dl_info;
int bionic_dladdr(const void *addr, Dl_info *info)
{
    static __thread char names[512];
    return (int)hc(OP_DLADDR, (long)addr, (long)info, (long)names, sizeof names);
}

/* ------------------------------------------------------------ fake Java VM */
typedef struct jobj {
    int kind;              /* 1 class, 2 string, 3 array, 4 object */
    int len;               /* array length / string length */
    int elem;              /* array element size */
    const char *name;      /* class name / string utf8 */
    void *data;            /* array data */
} jobj;
typedef jobj *jobject;
typedef struct jmeth { const char *name; const char *sig; const char *cls; } jmeth;

static void *jni_env_table[240];
static void *jni_vm_table[8];
static void **g_env = jni_env_table;   /* JNIEnv  = pointer to table */
static void **g_vm = jni_vm_table;     /* JavaVM  = pointer to table */
#define ENV ((void *)&g_env)
#define VM ((void *)&g_vm)

static jobject new_obj(int kind, const char *name)
{
    jobj *o = calloc(1, sizeof *o);
    o->kind = kind;
    o->name = name ? strdup(name) : "";
    o->len = name ? (int)strlen(name) : 0;
    return o;
}
static long j_zero(void) { return 0; }
static long j_version(void *e) { (void)e; return 0x00010006; }
static jobject j_findclass(void *e, const char *n) { (void)e; return new_obj(1, n); }
static jobject j_same(void *e, jobject o) { (void)e; return o; }
static long j_isinstance(void *e, jobject o, jobject c) { (void)e; (void)o; (void)c; return 0; }
static jobject j_getobjectclass(void *e, jobject o) { (void)e; return new_obj(1, o && o->kind == 4 ? o->name : "java/lang/Object"); }
static void *j_getmethodid(void *e, jobject c, const char *n, const char *s)
{
    (void)e;
    jmeth *m = calloc(1, sizeof *m);
    m->name = strdup(n);
    m->sig = strdup(s);
    m->cls = c ? c->name : "?";
    return m;
}
static jobject j_newobject(void *e, jobject c, void *m, ...) { (void)e; (void)m; return new_obj(4, c ? c->name : "?"); }
/* Java method calls: arguments are decoded from the signature and handed to
   the host, which implements the Java classes Godot and NDK apps call into
   (file/dir access over the APK and app storage, device info...). */
struct jcall {
    const jmeth *m;
    long nargs;
    long args[16];
    long rv;
    long cap;
    char ret[4096];
};
enum { JR_NULL = 0, JR_VALUE = 1, JR_STRING = 2, JR_EMPTY_ARRAY = 3, JR_STRING_ARRAY = 5 };
static long jdispatch(const jmeth *m, va_list *ap, const long *jv, struct jcall *jc)
{
    jc->m = m;
    jc->nargs = 0;
    jc->rv = 0;
    jc->cap = sizeof jc->ret;
    jc->ret[0] = 0;
    const char *s = m->sig;
    if (*s == '(') s++;
    while (*s && *s != ')' && jc->nargs < 16) {
        int dims = 0;
        while (*s == '[') { dims++; s++; }
        char t = dims ? '[' : *s;
        if (*s == 'L') { while (*s && *s != ';') s++; }
        if (*s) s++;
        long v = 0;
        if (jv) {
            long raw = jv[jc->nargs];
            switch (t) {
            case 'Z': v = (unsigned char)raw; break;
            case 'B': v = (signed char)raw; break;
            case 'C': v = (unsigned short)raw; break;
            case 'S': v = (short)raw; break;
            case 'I': v = (int)raw; break;
            case 'F': { float f; memcpy(&f, &raw, 4); double d = f; memcpy(&v, &d, 8); break; }
            default: v = raw;
            }
        } else {
            switch (t) {
            case 'Z': case 'B': case 'C': case 'S': case 'I': v = va_arg(*ap, int); break;
            case 'J': v = va_arg(*ap, long); break;
            case 'F': case 'D': { double d = va_arg(*ap, double); memcpy(&v, &d, 8); break; }
            default: v = (long)va_arg(*ap, void *);
            }
        }
        jc->args[jc->nargs++] = v;
    }
    return hc(OP_JAVA_CALL, (long)jc, 0, 0, 0);
}
static jobject jret_obj(long k, struct jcall *jc)
{
    if (k == JR_STRING) return new_obj(2, jc->ret);
    if (k == JR_EMPTY_ARRAY) { jobj *a = (jobj *)new_obj(3, "[Ljava/lang/Object;"); a->len = 0; return a; }
    if (k == JR_STRING_ARRAY) {
        int n = 0;
        for (char *p = jc->ret; *p; p++) if (*p == '\n') n++;
        jobj *a = (jobj *)new_obj(3, "[Ljava/lang/String;");
        a->len = n; a->elem = 8;
        a->data = calloc(n ? n : 1, 8);
        char *p = jc->ret;
        for (int i = 0; i < n; i++) {
            char *e = strchr(p, '\n');
            *e = 0;
            ((jobject *)a->data)[i] = new_obj(2, p);
            p = e + 1;
        }
        return a;
    }
    return 0;
}
static double jret_d(long k, struct jcall *jc) { double d = 0; if (k == JR_VALUE) memcpy(&d, &jc->rv, 8); return d; }
#define JC_BODY_VA(CONV) struct jcall jc; long k = 0; va_list ap; va_start(ap, m); if (m) k = jdispatch(m, &ap, 0, &jc); va_end(ap); return CONV;
#define JC_BODY_V(CONV) struct jcall jc; long k = 0; va_list c; va_copy(c, ap); if (m) k = jdispatch(m, &c, 0, &jc); va_end(c); return CONV;
#define JC_BODY_A(CONV) struct jcall jc; long k = 0; if (m) k = jdispatch(m, 0, jv, &jc); return CONV;
#define JCALLS(N, RT, CONV) \
    static RT N(void *e, jobject o, const jmeth *m, ...) { (void)e; (void)o; JC_BODY_VA(CONV) } \
    static RT N##V(void *e, jobject o, const jmeth *m, va_list ap) { (void)e; (void)o; JC_BODY_V(CONV) } \
    static RT N##A(void *e, jobject o, const jmeth *m, const long *jv) { (void)e; (void)o; JC_BODY_A(CONV) } \
    static RT N##Nn(void *e, jobject o, jobject c0, const jmeth *m, ...) { (void)e; (void)o; (void)c0; JC_BODY_VA(CONV) } \
    static RT N##NV(void *e, jobject o, jobject c0, const jmeth *m, va_list ap) { (void)e; (void)o; (void)c0; JC_BODY_V(CONV) } \
    static RT N##NA(void *e, jobject o, jobject c0, const jmeth *m, const long *jv) { (void)e; (void)o; (void)c0; JC_BODY_A(CONV) }
JCALLS(jc_obj, jobject, jret_obj(k, &jc))
JCALLS(jc_int, long, (k == JR_VALUE ? jc.rv : 0))
JCALLS(jc_float, float, (float)jret_d(k, &jc))
JCALLS(jc_double, double, jret_d(k, &jc))
static jobject j_newdirectbuffer(void *e, void *addr, long cap)
{
    (void)e;
    jobj *a = (jobj *)new_obj(3, "java/nio/ByteBuffer");
    a->data = addr; a->len = (int)cap; a->elem = 1;
    return a;
}
static long j_buffercap(void *e, jobject b) { (void)e; return b ? b->len : -1; }
static jobject j_newstringutf(void *e, const char *s) { (void)e; return new_obj(2, s ? s : ""); }
static const char *j_getstringutfchars(void *e, jobject s, char *iscopy)
{
    (void)e;
    if (iscopy) *iscopy = 0;
    return s && s->kind == 2 ? s->name : "";
}
static long j_getstringlen(void *e, jobject s) { (void)e; return s && s->kind == 2 ? s->len : 0; }
static long j_arraylen(void *e, jobject a) { (void)e; return a ? a->len : 0; }
static jobject j_newobjectarray(void *e, long n, jobject c, jobject init)
{
    (void)e; (void)c;
    jobj *a = (jobj *)new_obj(3, "[Ljava/lang/Object;");
    a->len = (int)n;
    a->elem = 8;
    a->data = calloc(n ? n : 1, 8);
    for (long k = 0; k < n; k++) ((jobject *)a->data)[k] = init;
    return a;
}
static jobject j_getobjectarrayelement(void *e, jobject a, long k)
{
    (void)e;
    return a && a->data && k < a->len ? ((jobject *)a->data)[k] : 0;
}
static void j_setobjectarrayelement(void *e, jobject a, long k, jobject v)
{
    (void)e;
    if (a && a->data && k < a->len) ((jobject *)a->data)[k] = v;
}
static jobject new_prim_array(long n, int elem)
{
    jobj *a = (jobj *)new_obj(3, "[prim");
    a->len = (int)n;
    a->elem = elem;
    a->data = calloc(n ? n : 1, elem);
    return a;
}
static jobject j_newbytearray(void *e, long n) { (void)e; return new_prim_array(n, 1); }
static jobject j_newintarray(void *e, long n) { (void)e; return new_prim_array(n, 4); }
static jobject j_newfloatarray(void *e, long n) { (void)e; return new_prim_array(n, 4); }
static jobject j_newlongarray(void *e, long n) { (void)e; return new_prim_array(n, 8); }
static void *j_getarrayelements(void *e, jobject a, char *iscopy) { (void)e; if (iscopy) *iscopy = 0; return a ? a->data : 0; }
static void j_getarrayregion(void *e, jobject a, long s, long n, void *buf)
{
    (void)e;
    if (a && a->data) memcpy(buf, (char *)a->data + s * a->elem, n * a->elem);
}
static void j_setarrayregion(void *e, jobject a, long s, long n, const void *buf)
{
    (void)e;
    if (a && a->data) memcpy((char *)a->data + s * a->elem, buf, n * a->elem);
}
static long j_getjavavm(void *e, void **vm) { (void)e; *vm = VM; return 0; }
static void *j_directaddr(void *e, jobject b) { (void)e; return b ? b->data : 0; }
static long vm_getenv(void *vm, void **env, long ver) { (void)vm; (void)ver; *env = ENV; return 0; }
static long vm_attach(void *vm, void **env, void *args) { (void)vm; (void)args; *env = ENV; return 0; }

static void jni_init(void)
{
    for (int k = 0; k < 240; k++) jni_env_table[k] = (void *)j_zero;
    jni_env_table[4] = (void *)j_version;
    jni_env_table[6] = (void *)j_findclass;
    jni_env_table[10] = (void *)j_findclass; /* GetSuperclass */
    jni_env_table[21] = (void *)j_same;      /* NewGlobalRef */
    jni_env_table[25] = (void *)j_same;      /* NewLocalRef */
    jni_env_table[28] = (void *)j_newobject;
    jni_env_table[29] = (void *)j_newobject;
    jni_env_table[30] = (void *)j_newobject;
    jni_env_table[31] = (void *)j_getobjectclass;
    jni_env_table[32] = (void *)j_isinstance;
    jni_env_table[33] = (void *)j_getmethodid;
    {
        /* Call<Type>Method{,V,A}: 34..63, CallNonvirtual: 64..93, CallStatic: 114..143 */
        void *va[10] = {jc_obj, jc_int, jc_int, jc_int, jc_int, jc_int, jc_int, jc_float, jc_double, jc_int};
        void *v[10] = {jc_objV, jc_intV, jc_intV, jc_intV, jc_intV, jc_intV, jc_intV, jc_floatV, jc_doubleV, jc_intV};
        void *A[10] = {jc_objA, jc_intA, jc_intA, jc_intA, jc_intA, jc_intA, jc_intA, jc_floatA, jc_doubleA, jc_intA};
        void *n[10] = {jc_objNn, jc_intNn, jc_intNn, jc_intNn, jc_intNn, jc_intNn, jc_intNn, jc_floatNn, jc_doubleNn, jc_intNn};
        void *nv[10] = {jc_objNV, jc_intNV, jc_intNV, jc_intNV, jc_intNV, jc_intNV, jc_intNV, jc_floatNV, jc_doubleNV, jc_intNV};
        void *nA[10] = {jc_objNA, jc_intNA, jc_intNA, jc_intNA, jc_intNA, jc_intNA, jc_intNA, jc_floatNA, jc_doubleNA, jc_intNA};
        for (int t = 0; t < 10; t++) {
            jni_env_table[34 + 3 * t] = va[t];
            jni_env_table[35 + 3 * t] = v[t];
            jni_env_table[36 + 3 * t] = A[t];
            jni_env_table[64 + 3 * t] = n[t];
            jni_env_table[65 + 3 * t] = nv[t];
            jni_env_table[66 + 3 * t] = nA[t];
            jni_env_table[114 + 3 * t] = va[t];
            jni_env_table[115 + 3 * t] = v[t];
            jni_env_table[116 + 3 * t] = A[t];
        }
    }
    jni_env_table[94] = (void *)j_getmethodid;  /* GetFieldID */
    jni_env_table[113] = (void *)j_getmethodid; /* GetStaticMethodID */
    jni_env_table[144] = (void *)j_getmethodid; /* GetStaticFieldID */
    jni_env_table[167] = (void *)j_newstringutf;
    jni_env_table[168] = (void *)j_getstringlen;
    jni_env_table[164] = (void *)j_getstringlen;
    jni_env_table[169] = (void *)j_getstringutfchars;
    jni_env_table[171] = (void *)j_arraylen;
    jni_env_table[172] = (void *)j_newobjectarray;
    jni_env_table[173] = (void *)j_getobjectarrayelement;
    jni_env_table[174] = (void *)j_setobjectarrayelement;
    jni_env_table[175] = jni_env_table[176] = (void *)j_newbytearray;
    jni_env_table[177] = jni_env_table[178] = (void *)j_newbytearray; /* char/short: 1-byte is enough for zeroed data */
    jni_env_table[179] = (void *)j_newintarray;
    jni_env_table[180] = (void *)j_newlongarray;
    jni_env_table[181] = (void *)j_newfloatarray;
    jni_env_table[182] = (void *)j_newlongarray;
    for (int k = 183; k < 191; k++) jni_env_table[k] = (void *)j_getarrayelements;
    for (int k = 199; k < 207; k++) jni_env_table[k] = (void *)j_getarrayregion;
    for (int k = 207; k < 215; k++) jni_env_table[k] = (void *)j_setarrayregion;
    jni_env_table[219] = (void *)j_getjavavm;
    jni_env_table[222] = (void *)j_getarrayelements;
    jni_env_table[226] = (void *)j_same;
    jni_env_table[229] = (void *)j_newdirectbuffer;
    jni_env_table[230] = (void *)j_directaddr;
    jni_env_table[231] = (void *)j_buffercap;
    for (int k = 0; k < 8; k++) jni_vm_table[k] = (void *)j_zero;
    jni_vm_table[4] = (void *)vm_attach;
    jni_vm_table[6] = (void *)vm_getenv;
    jni_vm_table[7] = (void *)vm_attach;
}

/* ------------------------------------------------------------ ALooper */
#define LOOPER_MAX_FDS 16
typedef struct ALooper {
    int nfds;
    struct { int fd, ident, events; int (*cb)(int, int, void *); void *data; } fds[LOOPER_MAX_FDS];
    int wake[2];
    int refs;
} ALooper;
static pthread_key_t looper_key;
static int looper_key_ok;

ALooper *bionic_ALooper_forThread(void)
{
    return looper_key_ok ? pthread_getspecific(looper_key) : 0;
}
ALooper *bionic_ALooper_prepare(int opts)
{
    (void)opts;
    if (!looper_key_ok) { pthread_key_create(&looper_key, 0); looper_key_ok = 1; }
    ALooper *l = pthread_getspecific(looper_key);
    if (!l) {
        l = calloc(1, sizeof *l);
        pipe(l->wake);
        pthread_setspecific(looper_key, l);
    }
    return l;
}
void bionic_ALooper_acquire(ALooper *l) { if (l) l->refs++; }
void bionic_ALooper_release(ALooper *l) { if (l) l->refs--; }
int bionic_ALooper_addFd(ALooper *l, int fd, int ident, int events, int (*cb)(int, int, void *), void *data)
{
    if (!l) return -1;
    for (int k = 0; k < l->nfds; k++)
        if (l->fds[k].fd == fd) {
            l->fds[k].ident = ident; l->fds[k].events = events; l->fds[k].cb = cb; l->fds[k].data = data;
            return 1;
        }
    if (l->nfds >= LOOPER_MAX_FDS) return -1;
    l->fds[l->nfds].fd = fd;
    l->fds[l->nfds].ident = ident;
    l->fds[l->nfds].events = events;
    l->fds[l->nfds].cb = cb;
    l->fds[l->nfds].data = data;
    l->nfds++;
    return 1;
}
int bionic_ALooper_removeFd(ALooper *l, int fd)
{
    if (!l) return -1;
    for (int k = 0; k < l->nfds; k++)
        if (l->fds[k].fd == fd) {
            l->fds[k] = l->fds[--l->nfds];
            return 1;
        }
    return 0;
}
void bionic_ALooper_wake(ALooper *l) { if (l) write(l->wake[1], "w", 1); }
int bionic_ALooper_pollOnce(int timeout, int *outFd, int *outEvents, void **outData)
{
    ALooper *l = bionic_ALooper_forThread();
    if (!l) return -4; /* ALOOPER_POLL_ERROR */
    for (;;) {
        struct pollfd p[LOOPER_MAX_FDS + 1];
        int n = 0;
        p[n].fd = l->wake[0]; p[n].events = POLLIN; p[n].revents = 0; n++;
        for (int k = 0; k < l->nfds; k++) { p[n].fd = l->fds[k].fd; p[n].events = POLLIN; p[n].revents = 0; n++; }
        int r = poll(p, n, timeout);
        if (r <= 0) return -3; /* ALOOPER_POLL_TIMEOUT */
        if (p[0].revents) {
            char b[16];
            read(l->wake[0], b, sizeof b);
            return -1; /* ALOOPER_POLL_WAKE */
        }
        for (int k = 1; k < n; k++) {
            if (!p[k].revents) continue;
            int i = k - 1;
            if (l->fds[i].cb) {
                if (!l->fds[i].cb(l->fds[i].fd, 1, l->fds[i].data)) bionic_ALooper_removeFd(l, l->fds[i].fd);
                return -2; /* ALOOPER_POLL_CALLBACK */
            }
            if (outFd) *outFd = l->fds[i].fd;
            if (outEvents) *outEvents = 1;
            if (outData) *outData = l->fds[i].data;
            return l->fds[i].ident;
        }
    }
}
int bionic_ALooper_pollAll(int timeout, int *outFd, int *outEvents, void **outData)
{
    int r;
    do {
        r = bionic_ALooper_pollOnce(timeout, outFd, outEvents, outData);
    } while (r == -2);
    return r;
}

/* ------------------------------------------------------------ input */
typedef struct AInputEvent {
    int32_t type;        /* 1 key, 2 motion */
    int32_t action;
    int32_t keycode;
    int32_t pointers;
    float x, y;
    int64_t time_ns;
    int32_t source;
    int32_t pad;
} AInputEvent;
#define QCAP 256
typedef struct AInputQueue {
    AInputEvent ev[QCAP];
    int head, tail;
    int fds[2];
    pthread_mutex_t lock;
} AInputQueue;
static AInputQueue g_queue;

static void queue_push(const AInputEvent *e)
{
    pthread_mutex_lock(&g_queue.lock);
    if ((g_queue.tail + 1) % QCAP != g_queue.head) {
        g_queue.ev[g_queue.tail] = *e;
        g_queue.tail = (g_queue.tail + 1) % QCAP;
        write(g_queue.fds[1], "e", 1);
    }
    pthread_mutex_unlock(&g_queue.lock);
}
void bionic_AInputQueue_attachLooper(AInputQueue *q, ALooper *l, int ident, int (*cb)(int, int, void *), void *data)
{
    bionic_ALooper_addFd(l, q->fds[0], ident, 1, cb, data);
}
void bionic_AInputQueue_detachLooper(AInputQueue *q)
{
    ALooper *l = bionic_ALooper_forThread();
    if (l) bionic_ALooper_removeFd(l, q->fds[0]);
}
int bionic_AInputQueue_hasEvents(AInputQueue *q) { return q->head != q->tail; }
int bionic_AInputQueue_getEvent(AInputQueue *q, AInputEvent **out)
{
    char b;
    pthread_mutex_lock(&q->lock);
    if (q->head == q->tail) { pthread_mutex_unlock(&q->lock); return -1; }
    read(q->fds[0], &b, 1);
    AInputEvent *e = malloc(sizeof *e);
    *e = q->ev[q->head];
    q->head = (q->head + 1) % QCAP;
    pthread_mutex_unlock(&q->lock);
    *out = e;
    return 0;
}
int bionic_AInputQueue_preDispatchEvent(AInputQueue *q, AInputEvent *e) { (void)q; (void)e; return 0; }
void bionic_AInputQueue_finishEvent(AInputQueue *q, AInputEvent *e, int handled) { (void)q; (void)handled; free(e); }
int bionic_AInputEvent_getType(const AInputEvent *e) { return e->type; }
int bionic_AInputEvent_getSource(const AInputEvent *e) { return e->source; }
int bionic_AInputEvent_getDeviceId(const AInputEvent *e) { (void)e; return 1; }
int bionic_AMotionEvent_getAction(const AInputEvent *e) { return e->action; }
int bionic_AMotionEvent_getFlags(const AInputEvent *e) { (void)e; return 0; }
int bionic_AMotionEvent_getMetaState(const AInputEvent *e) { (void)e; return 0; }
int bionic_AMotionEvent_getButtonState(const AInputEvent *e) { (void)e; return 0; }
int64_t bionic_AMotionEvent_getEventTime(const AInputEvent *e) { return e->time_ns; }
int64_t bionic_AMotionEvent_getDownTime(const AInputEvent *e) { return e->time_ns; }
size_t bionic_AMotionEvent_getPointerCount(const AInputEvent *e) { return e->pointers ? e->pointers : 1; }
int bionic_AMotionEvent_getPointerId(const AInputEvent *e, size_t i) { (void)e; return (int)i; }
int bionic_AMotionEvent_getToolType(const AInputEvent *e, size_t i) { (void)e; (void)i; return 1; }
float bionic_AMotionEvent_getX(const AInputEvent *e, size_t i) { (void)i; return e->x; }
float bionic_AMotionEvent_getY(const AInputEvent *e, size_t i) { (void)i; return e->y; }
float bionic_AMotionEvent_getRawX(const AInputEvent *e, size_t i) { (void)i; return e->x; }
float bionic_AMotionEvent_getRawY(const AInputEvent *e, size_t i) { (void)i; return e->y; }
float bionic_AMotionEvent_getPressure(const AInputEvent *e, size_t i) { (void)e; (void)i; return 1.0f; }
float bionic_AMotionEvent_getSize(const AInputEvent *e, size_t i) { (void)e; (void)i; return 0.1f; }
float bionic_AMotionEvent_getAxisValue(const AInputEvent *e, int axis, size_t i) { (void)i; return axis == 0 ? e->x : axis == 1 ? e->y : 0; }
size_t bionic_AMotionEvent_getHistorySize(const AInputEvent *e) { (void)e; return 0; }
int bionic_AKeyEvent_getAction(const AInputEvent *e) { return e->action; }
int bionic_AKeyEvent_getKeyCode(const AInputEvent *e) { return e->keycode; }
int bionic_AKeyEvent_getScanCode(const AInputEvent *e) { return e->keycode; }
int bionic_AKeyEvent_getMetaState(const AInputEvent *e) { (void)e; return 0; }
int bionic_AKeyEvent_getFlags(const AInputEvent *e) { (void)e; return 0; }
int bionic_AKeyEvent_getRepeatCount(const AInputEvent *e) { (void)e; return 0; }
int64_t bionic_AKeyEvent_getEventTime(const AInputEvent *e) { return e->time_ns; }
int64_t bionic_AKeyEvent_getDownTime(const AInputEvent *e) { return e->time_ns; }

/* ------------------------------------------------------------ ANativeWindow */
typedef struct ANativeWindow {
    int32_t width, height, format;
    int32_t buf_w, buf_h;
    void *bits;
    int refs;
} ANativeWindow;
typedef struct { int32_t width, height, stride, format; void *bits; uint32_t reserved[6]; } ANativeWindow_Buffer;
static ANativeWindow g_window;

static void window_alloc(ANativeWindow *w)
{
    int bw = w->buf_w ? w->buf_w : w->width;
    int bh = w->buf_h ? w->buf_h : w->height;
    free(w->bits);
    w->bits = calloc((size_t)bw * bh, 4);
}
int32_t bionic_ANativeWindow_getWidth(ANativeWindow *w) { return w->buf_w ? w->buf_w : w->width; }
int32_t bionic_ANativeWindow_getHeight(ANativeWindow *w) { return w->buf_h ? w->buf_h : w->height; }
int32_t bionic_ANativeWindow_getFormat(ANativeWindow *w) { return w->format; }
void bionic_ANativeWindow_acquire(ANativeWindow *w) { w->refs++; }
void bionic_ANativeWindow_release(ANativeWindow *w) { w->refs--; }
ANativeWindow *bionic_ANativeWindow_fromSurface(void *env, jobject s) { (void)env; (void)s; return &g_window; }
int32_t bionic_ANativeWindow_setBuffersGeometry(ANativeWindow *w, int32_t bw, int32_t bh, int32_t fmt)
{
    w->buf_w = bw;
    w->buf_h = bh;
    if (fmt) w->format = fmt;
    window_alloc(w);
    return 0;
}
int32_t bionic_ANativeWindow_lock(ANativeWindow *w, ANativeWindow_Buffer *out, void *dirty)
{
    (void)dirty;
    if (!w->bits) window_alloc(w);
    out->width = bionic_ANativeWindow_getWidth(w);
    out->height = bionic_ANativeWindow_getHeight(w);
    out->stride = out->width;
    out->format = w->format;
    out->bits = w->bits;
    return 0;
}
static int g_stop_requested;
int32_t bionic_ANativeWindow_unlockAndPost(ANativeWindow *w)
{
    int bw = bionic_ANativeWindow_getWidth(w), bh = bionic_ANativeWindow_getHeight(w);
    if (hc(OP_PRESENT, (long)w->bits, bw, bh, ((long)w->format << 32) | (unsigned)bw)) g_stop_requested = 1;
    return 0;
}
int32_t bionic_ANativeWindow_setFrameRate(ANativeWindow *w, float r, int8_t c) { (void)w; (void)r; (void)c; return 0; }

/* ------------------------------------------------------------ assets */
typedef struct AAssetManager { int dummy; } AAssetManager;
typedef struct AAsset { int fd; long len; void *buf; } AAsset;
typedef struct AAssetDir { char dir[256]; long idx; char name[256]; } AAssetDir;
static AAssetManager g_assets;

static int asset_path(char *out, size_t n, const char *name)
{
    while (name[0] == '/') name++;
    return snprintf(out, n, "/ferrodroid/apk/assets/%s", name) < (int)n;
}
AAssetManager *bionic_AAssetManager_fromJava(void *env, jobject o) { (void)env; (void)o; return &g_assets; }
AAsset *bionic_AAssetManager_open(AAssetManager *m, const char *name, int mode)
{
    (void)m; (void)mode;
    char p[512];
    if (!asset_path(p, sizeof p, name)) return 0;
    int fd = open(p, O_RDONLY);
    if (fd < 0) return 0;
    AAsset *a = calloc(1, sizeof *a);
    a->fd = fd;
    a->len = lseek(fd, 0, SEEK_END);
    lseek(fd, 0, SEEK_SET);
    return a;
}
int bionic_AAsset_read(AAsset *a, void *buf, size_t n) { return (int)read(a->fd, buf, n); }
long bionic_AAsset_seek(AAsset *a, long off, int whence) { return lseek(a->fd, off, whence); }
long bionic_AAsset_seek64(AAsset *a, long off, int whence) { return lseek(a->fd, off, whence); }
long bionic_AAsset_getLength(AAsset *a) { return a->len; }
long bionic_AAsset_getLength64(AAsset *a) { return a->len; }
long bionic_AAsset_getRemainingLength(AAsset *a) { return a->len - lseek(a->fd, 0, SEEK_CUR); }
long bionic_AAsset_getRemainingLength64(AAsset *a) { return bionic_AAsset_getRemainingLength(a); }
const void *bionic_AAsset_getBuffer(AAsset *a)
{
    if (!a->buf) {
        long pos = lseek(a->fd, 0, SEEK_CUR);
        a->buf = malloc(a->len ? a->len : 1);
        lseek(a->fd, 0, SEEK_SET);
        long got = 0;
        while (got < a->len) {
            long r = read(a->fd, (char *)a->buf + got, a->len - got);
            if (r <= 0) break;
            got += r;
        }
        lseek(a->fd, pos, SEEK_SET);
    }
    return a->buf;
}
int bionic_AAsset_isAllocated(AAsset *a) { (void)a; return 0; }
int bionic_AAsset_openFileDescriptor(AAsset *a, long *start, long *len) { (void)a; (void)start; (void)len; return -1; }
int bionic_AAsset_openFileDescriptor64(AAsset *a, long *start, long *len) { (void)a; (void)start; (void)len; return -1; }
void bionic_AAsset_close(AAsset *a)
{
    if (!a) return;
    close(a->fd);
    free(a->buf);
    free(a);
}
AAssetDir *bionic_AAssetManager_openDir(AAssetManager *m, const char *dir)
{
    (void)m;
    AAssetDir *d = calloc(1, sizeof *d);
    while (dir[0] == '/') dir++;
    strncpy(d->dir, dir, sizeof d->dir - 1);
    return d;
}
const char *bionic_AAssetDir_getNextFileName(AAssetDir *d)
{
    if (!hc(OP_ASSET_LIST, (long)d->dir, d->idx, (long)d->name, sizeof d->name)) return 0;
    d->idx++;
    return d->name;
}
void bionic_AAssetDir_rewind(AAssetDir *d) { d->idx = 0; }
void bionic_AAssetDir_close(AAssetDir *d) { free(d); }

/* ------------------------------------------------------------ configuration */
typedef struct AConfiguration { int density, orientation, sdk; } AConfiguration;
AConfiguration *bionic_AConfiguration_new(void) { return calloc(1, sizeof(AConfiguration)); }
void bionic_AConfiguration_delete(AConfiguration *c) { free(c); }
void bionic_AConfiguration_fromAssetManager(AConfiguration *c, AAssetManager *m)
{
    (void)m;
    c->density = (int)g_info.dpi;
    c->orientation = g_info.height > g_info.width ? 1 : 2;
    c->sdk = (int)g_info.sdk;
}
int32_t bionic_AConfiguration_getDensity(AConfiguration *c) { return c->density; }
int32_t bionic_AConfiguration_getOrientation(AConfiguration *c) { return c->orientation; }
int32_t bionic_AConfiguration_getSdkVersion(AConfiguration *c) { return c->sdk; }
int32_t bionic_AConfiguration_getScreenSize(AConfiguration *c) { (void)c; return 2; }
int32_t bionic_AConfiguration_getTouchscreen(AConfiguration *c) { (void)c; return 3; }
int32_t bionic_AConfiguration_getKeyboard(AConfiguration *c) { (void)c; return 1; }
int32_t bionic_AConfiguration_getNavigation(AConfiguration *c) { (void)c; return 1; }
int32_t bionic_AConfiguration_getUiModeType(AConfiguration *c) { (void)c; return 1; }
int32_t bionic_AConfiguration_getUiModeNight(AConfiguration *c) { (void)c; return 1; }
void bionic_AConfiguration_getLanguage(AConfiguration *c, char *o) { (void)c; o[0] = 'e'; o[1] = 'n'; }
void bionic_AConfiguration_getCountry(AConfiguration *c, char *o) { (void)c; o[0] = 'U'; o[1] = 'S'; }

/* ------------------------------------------------------------ NativeActivity */
typedef struct ANativeActivity ANativeActivity;
typedef struct ANativeActivityCallbacks {
    void (*onStart)(ANativeActivity *);
    void (*onResume)(ANativeActivity *);
    void *(*onSaveInstanceState)(ANativeActivity *, size_t *);
    void (*onPause)(ANativeActivity *);
    void (*onStop)(ANativeActivity *);
    void (*onDestroy)(ANativeActivity *);
    void (*onWindowFocusChanged)(ANativeActivity *, int);
    void (*onNativeWindowCreated)(ANativeActivity *, ANativeWindow *);
    void (*onNativeWindowResized)(ANativeActivity *, ANativeWindow *);
    void (*onNativeWindowRedrawNeeded)(ANativeActivity *, ANativeWindow *);
    void (*onNativeWindowDestroyed)(ANativeActivity *, ANativeWindow *);
    void (*onInputQueueCreated)(ANativeActivity *, AInputQueue *);
    void (*onInputQueueDestroyed)(ANativeActivity *, AInputQueue *);
    void (*onContentRectChanged)(ANativeActivity *, const void *);
    void (*onConfigurationChanged)(ANativeActivity *);
    void (*onLowMemory)(ANativeActivity *);
} ANativeActivityCallbacks;
struct ANativeActivity {
    ANativeActivityCallbacks *callbacks;
    void *vm;
    void *env;
    jobject clazz;
    const char *internalDataPath;
    const char *externalDataPath;
    int32_t sdkVersion;
    void *instance;
    AAssetManager *assetManager;
    const char *obbPath;
};
static ANativeActivityCallbacks g_callbacks;
static ANativeActivity g_activity;
static int g_finish;
void bionic_ANativeActivity_finish(ANativeActivity *a) { (void)a; g_finish = 1; }
void bionic_ANativeActivity_setWindowFormat(ANativeActivity *a, int32_t f) { (void)a; g_window.format = f; }
void bionic_ANativeActivity_setWindowFlags(ANativeActivity *a, uint32_t x, uint32_t y) { (void)a; (void)x; (void)y; }
void bionic_ANativeActivity_showSoftInput(ANativeActivity *a, uint32_t f) { (void)a; (void)f; }
void bionic_ANativeActivity_hideSoftInput(ANativeActivity *a, uint32_t f) { (void)a; (void)f; }

#define CB(name, ...) do { if (g_callbacks.name) g_callbacks.name(&g_activity, ##__VA_ARGS__); } while (0)

static void pump_host_input(void)
{
    struct { int32_t type, action, keycode, pointers; float x, y; int64_t time_ns; int32_t source, pad; } ev;
    while (hc(OP_INPUT_POLL, (long)&ev, sizeof ev, 0, 0) > 0) {
        AInputEvent e;
        memcpy(&e, &ev, sizeof e);
        queue_push(&e);
    }
}

static int run_native_activity(void)
{
    void (*on_create)(ANativeActivity *, void *, size_t) =
        (void (*)(ANativeActivity *, void *, size_t))hc(OP_DLSYM, -2, (long)"ANativeActivity_onCreate", 0, 0);
    if (!on_create) {
        bionic___android_log_write(6, "ferrodroid", "ANativeActivity_onCreate not found in the main library");
        return 2;
    }
    pipe(g_queue.fds);
    fcntl(g_queue.fds[0], F_SETFL, O_NONBLOCK);
    g_window.width = (int32_t)g_info.width;
    g_window.height = (int32_t)g_info.height;
    g_window.format = 1; /* RGBA_8888 */
    g_activity.callbacks = &g_callbacks;
    g_activity.vm = VM;
    g_activity.env = ENV;
    g_activity.clazz = new_obj(4, "android/app/NativeActivity");
    g_activity.internalDataPath = g_info.data_dir;
    g_activity.externalDataPath = g_info.data_dir;
    g_activity.sdkVersion = (int32_t)g_info.sdk;
    g_activity.assetManager = &g_assets;
    ALooper *main_looper = bionic_ALooper_prepare(0);
    (void)main_looper;

    on_create(&g_activity, 0, 0);
    CB(onStart);
    CB(onResume);
    CB(onInputQueueCreated, &g_queue);
    CB(onNativeWindowCreated, &g_window);
    CB(onWindowFocusChanged, 1);

    while (!g_finish && !g_stop_requested && !hc(OP_SHOULD_STOP, 0, 0, 0, 0)) {
        pump_host_input();
        usleep(2000);
    }
    hc(OP_EXIT_REASON, g_finish ? 1 : 2, 0, 0, 0);
    CB(onWindowFocusChanged, 0);
    CB(onPause);
    CB(onNativeWindowDestroyed, &g_window);
    CB(onInputQueueDestroyed, &g_queue);
    CB(onStop);
    CB(onDestroy);
    return 0;
}

/* ------------------------------------------------------------ Godot */
static void *godot_sym(const char *n) { return (void *)hc(OP_DLSYM, -2, (long)n, 0, 0); }

static jobject make_string_array(const char *lines)
{
    int n = 0;
    for (const char *p = lines; *p; p++) if (*p == '\n') n++;
    if (lines[0] && lines[strlen(lines) - 1] != '\n') n++;
    jobj *a = (jobj *)j_newobjectarray(ENV, n, 0, 0);
    const char *p = lines;
    for (int k = 0; k < n; k++) {
        const char *e = p;
        while (*e && *e != '\n') e++;
        char buf[512];
        size_t l = (size_t)(e - p) < sizeof buf - 1 ? (size_t)(e - p) : sizeof buf - 1;
        memcpy(buf, p, l);
        buf[l] = 0;
        ((jobject *)a->data)[k] = new_obj(2, buf);
        p = *e ? e + 1 : e;
    }
    return a;
}

static int run_godot(void)
{
    long (*onload)(void *, void *) = (long (*)(void *, void *))godot_sym("JNI_OnLoad");
    if (onload) {
        hc(OP_MARK, (long)"godot:JNI_OnLoad", 0, 0, 0);
        onload(VM, 0);
    }
    /* GodotLib.initialize(activity, godot, assetManager, godotIO, netUtils,
       directoryAccessHandler, fileAccessHandler, useApkExpansion) */
    void (*init)(void *, jobject, jobject, jobject, jobject, jobject, jobject, jobject, jobject, int) =
        (void (*)(void *, jobject, jobject, jobject, jobject, jobject, jobject, jobject, jobject, int))
            godot_sym("Java_org_godotengine_godot_GodotLib_initialize");
    long (*setup)(void *, jobject, jobject, jobject) =
        (long (*)(void *, jobject, jobject, jobject))godot_sym("Java_org_godotengine_godot_GodotLib_setup");
    void (*resize)(void *, jobject, jobject, long, long) =
        (void (*)(void *, jobject, jobject, long, long))godot_sym("Java_org_godotengine_godot_GodotLib_resize");
    void (*newcontext)(void *, jobject, jobject) =
        (void (*)(void *, jobject, jobject))godot_sym("Java_org_godotengine_godot_GodotLib_newcontext");
    long (*step)(void *, jobject) = (long (*)(void *, jobject))godot_sym("Java_org_godotengine_godot_GodotLib_step");
    void (*focusin)(void *, jobject) = (void (*)(void *, jobject))godot_sym("Java_org_godotengine_godot_GodotLib_focusin");
    if (!init || !setup || !step) {
        bionic___android_log_write(6, "ferrodroid", "GodotLib JNI entry points not found");
        return 2;
    }
    jobject cls = new_obj(1, "org/godotengine/godot/GodotLib");
    hc(OP_MARK, (long)"godot:initialize", 0, 0, 0);
    init(ENV, cls, new_obj(4, "android/app/Activity"), new_obj(4, "org/godotengine/godot/Godot"),
         new_obj(4, "android/content/res/AssetManager"), new_obj(4, "org/godotengine/godot/GodotIO"),
         new_obj(4, "org/godotengine/godot/utils/GodotNetUtils"),
         new_obj(4, "org/godotengine/godot/io/directory/DirectoryAccessHandler"),
         new_obj(4, "org/godotengine/godot/io/file/FileAccessHandler"), 0);
    hc(OP_MARK, (long)"godot:setup", 0, 0, 0);
    long ok = setup(ENV, cls, make_string_array(g_info.args), new_obj(4, "org/godotengine/godot/tts/GodotTTS"));
    if (!(ok & 0xff)) {
        bionic___android_log_write(6, "ferrodroid", "GodotLib.setup() returned false");
        return 3;
    }
    if (resize) resize(ENV, cls, new_obj(4, "android/view/Surface"), g_info.width, g_info.height);
    hc(OP_MARK, (long)"godot:newcontext", 0, 0, 0);
    if (newcontext) newcontext(ENV, cls, new_obj(4, "android/view/Surface"));
    if (focusin) focusin(ENV, cls);
    hc(OP_MARK, (long)"godot:loop", 0, 0, 0);
    long frames = 0;
    while (!g_stop_requested && !hc(OP_SHOULD_STOP, 0, 0, 0, 0)) {
        /* step() returns "swap buffers"; Godot quits by calling the Java
           side's forceQuit, which makes OP_SHOULD_STOP return true. */
        (void)step(ENV, cls);
        frames++;
        if (hc(OP_PRESENT, 0, 0, 0, 0)) break;
    }
    hc(OP_EXIT_REASON, 3, frames, 0, 0);
    return 0;
}

/* ------------------------------------------------------------ plain .so */
static int run_shared_object(void)
{
    if (!g_info.entry[0]) return 0;
    long (*f)(void) = (long (*)(void))hc(OP_DLSYM, -2, (long)g_info.entry, 0, 0);
    if (!f) {
        bionic___android_log_write(6, "ferrodroid", "entry symbol not found");
        return 2;
    }
    return (int)f();
}

int main(int argc, char **argv)
{
    (void)argc; (void)argv;
    jni_init();
    hc(OP_APP_INFO, (long)&g_info, sizeof g_info, 0, 0);
    if (!hc(OP_LOAD_LIB, (long)g_info.main_lib, 0, 0, 0)) {
        bionic___android_log_write(6, "ferrodroid", "could not load the main library");
        return 1;
    }
    hc(OP_MARK, (long)"boot:init_array", 0, 0, 0);
    run_pending_inits();
    hc(OP_MARK, (long)"boot:app", 0, 0, 0);
    int r;
    switch (g_info.kind) {
    case 1: r = run_native_activity(); break;
    case 2: r = run_godot(); break;
    default: r = run_shared_object(); break;
    }
    fflush(0);
    exit(r);
}

/* Rust's compiler-builtins archive references this symbol. */
void rust_eh_personality(void) {}
