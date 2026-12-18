/*
 * FerroDroid benchmark app: a ray-tracing test and a physics test, as an NDK
 * NativeActivity, so FerroDroid can compare device profiles.
 *
 * Ray tracing ("RTX-style" scene: reflections + hard shadows) runs on the CPU
 * across all cores, one row at a time from a shared counter. Phones have no
 * hardware ray tracing that FerroDroid could emulate (it doesn't emulate
 * GPUs), so this measures the CPU, like a software path tracer would.
 * Physics: thousands of balls with gravity and ball-ball contacts on a grid,
 * solved on all cores (position-based, Jacobi style, deterministic).
 * The app times itself with the device clock and logs RESULT lines.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */
#include <stdint.h>
#include <stddef.h>

typedef struct ANativeActivity ANativeActivity;
typedef struct ANativeWindow ANativeWindow;
typedef struct AInputQueue AInputQueue;
typedef struct AInputEvent AInputEvent;
typedef struct ALooper ALooper;
typedef struct AAssetManager AAssetManager;
typedef struct AAsset AAsset;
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
    void *vm, *env, *clazz;
    const char *internalDataPath, *externalDataPath;
    int32_t sdkVersion;
    void *instance;
    AAssetManager *assetManager;
    const char *obbPath;
};
typedef struct { int32_t width, height, stride, format; void *bits; uint32_t reserved[6]; } ANativeWindow_Buffer;
int __android_log_print(int, const char *, const char *, ...);
ALooper *ALooper_prepare(int);
int ALooper_addFd(ALooper *, int, int, int, void *, void *);
int ALooper_pollAll(int, int *, int *, void **);
void AInputQueue_attachLooper(AInputQueue *, ALooper *, int, void *, void *);
void AInputQueue_detachLooper(AInputQueue *);
int AInputQueue_getEvent(AInputQueue *, AInputEvent **);
int AInputQueue_preDispatchEvent(AInputQueue *, AInputEvent *);
void AInputQueue_finishEvent(AInputQueue *, AInputEvent *, int);
int AInputEvent_getType(const AInputEvent *);
int AMotionEvent_getAction(const AInputEvent *);
float AMotionEvent_getX(const AInputEvent *, size_t);
float AMotionEvent_getY(const AInputEvent *, size_t);
int32_t ANativeWindow_setBuffersGeometry(ANativeWindow *, int32_t, int32_t, int32_t);
int32_t ANativeWindow_lock(ANativeWindow *, ANativeWindow_Buffer *, void *);
int32_t ANativeWindow_unlockAndPost(ANativeWindow *);
int32_t ANativeWindow_getWidth(ANativeWindow *);
int32_t ANativeWindow_getHeight(ANativeWindow *);
AAsset *AAssetManager_open(AAssetManager *, const char *, int);
int AAsset_read(AAsset *, void *, size_t);
void AAsset_close(AAsset *);
typedef unsigned long pthread_t;
typedef struct { long __s[7]; } pthread_attr_t;
typedef struct { long __p[5]; } pthread_mutex_t;
typedef struct { long __p[6]; } pthread_cond_t;
int pthread_create(pthread_t *, const pthread_attr_t *, void *(*)(void *), void *);
int pthread_mutex_lock(pthread_mutex_t *);
int pthread_mutex_unlock(pthread_mutex_t *);
int pthread_cond_wait(pthread_cond_t *, pthread_mutex_t *);
int pthread_cond_broadcast(pthread_cond_t *);
int pipe(int[2]);
long read(int, void *, size_t);
long write(int, const void *, size_t);
void *calloc(size_t, size_t);
void free(void *);
void exit(int);
float sinf(float);
float cosf(float);
float sqrtf(float);
int atoi(const char *);
char *strstr(const char *, const char *);
struct timespec { long tv_sec, tv_nsec; };
int clock_gettime(int, struct timespec *);

long sysconf(int);
void *malloc(size_t);
float floorf(float);
float fabsf(float);
float powf(float, float);
int snprintf(char *, size_t, const char *, ...);

#define TAG "ferro-bench"

/* ---- a minimal app glue (main thread <-> game thread) ---- */
enum { CMD_WINDOW = 1, CMD_TERM_WINDOW, CMD_INPUT, CMD_TERM_INPUT, CMD_PAUSE, CMD_RESUME, CMD_DESTROY };
static struct app {
    ANativeActivity *activity;
    pthread_mutex_t lock;
    pthread_cond_t cond;
    int msgread, msgwrite;
    ANativeWindow *window, *pending_window;
    AInputQueue *queue, *pending_queue;
    int running, destroyed, acked;
} g;

static void send_cmd(int cmd)
{
    char c = (char)cmd;
    write(g.msgwrite, &c, 1);
}
static void wait_ack(void)
{
    pthread_mutex_lock(&g.lock);
    while (!g.acked) pthread_cond_wait(&g.cond, &g.lock);
    g.acked = 0;
    pthread_mutex_unlock(&g.lock);
}
static void ack(void)
{
    pthread_mutex_lock(&g.lock);
    g.acked = 1;
    pthread_cond_broadcast(&g.cond);
    pthread_mutex_unlock(&g.lock);
}

static double now_ms(void)
{
    struct timespec t;
    clock_gettime(1, &t);
    return t.tv_sec * 1e3 + t.tv_nsec / 1e6;
}

/* ---- a worker pool: every core runs job(i) for i from a shared counter ---- */
static int ncores;
static pthread_mutex_t pool_lock;
static pthread_cond_t pool_go, pool_done;
static long pool_gen, pool_left;
static int pool_n;
static void (*pool_job)(int);
static int pool_next;

static void pool_run_items(void)
{
    for (;;) {
        int i = __atomic_fetch_add(&pool_next, 1, __ATOMIC_RELAXED);
        if (i >= pool_n) break;
        pool_job(i);
    }
}
static void *worker(void *arg)
{
    (void)arg;
    long seen = 0;
    for (;;) {
        pthread_mutex_lock(&pool_lock);
        while (pool_gen == seen) pthread_cond_wait(&pool_go, &pool_lock);
        seen = pool_gen;
        pthread_mutex_unlock(&pool_lock);
        pool_run_items();
        pthread_mutex_lock(&pool_lock);
        if (--pool_left == 0) pthread_cond_broadcast(&pool_done);
        pthread_mutex_unlock(&pool_lock);
    }
    return 0;
}
static void parallel_for(int n, void (*job)(int))
{
    pthread_mutex_lock(&pool_lock);
    pool_job = job;
    pool_n = n;
    pool_next = 0;
    pool_left = ncores - 1;
    pool_gen++;
    pthread_cond_broadcast(&pool_go);
    pthread_mutex_unlock(&pool_lock);
    pool_run_items(); /* the calling thread works too */
    pthread_mutex_lock(&pool_lock);
    while (pool_left > 0) pthread_cond_wait(&pool_done, &pool_lock);
    pthread_mutex_unlock(&pool_lock);
}

/* ---- ray tracer ---- */
typedef struct { float x, y, z; } v3;
static v3 V(float x, float y, float z) { v3 r = {x, y, z}; return r; }
static v3 add(v3 a, v3 b) { return V(a.x + b.x, a.y + b.y, a.z + b.z); }
static v3 sub(v3 a, v3 b) { return V(a.x - b.x, a.y - b.y, a.z - b.z); }
static v3 mul(v3 a, float s) { return V(a.x * s, a.y * s, a.z * s); }
static v3 vmul(v3 a, v3 b) { return V(a.x * b.x, a.y * b.y, a.z * b.z); }
static float dot(v3 a, v3 b) { return a.x * b.x + a.y * b.y + a.z * b.z; }
static v3 norm(v3 a) { return mul(a, 1.0f / sqrtf(dot(a, a))); }
static v3 cross(v3 a, v3 b) { return V(a.y * b.z - a.z * b.y, a.z * b.x - a.x * b.z, a.x * b.y - a.y * b.x); }

#define NS 7
static struct { v3 c; float r; v3 col; float refl; } S[NS] = {
    {{0, 1, 0}, 1, {0.9f, 0.9f, 0.9f}, 0.8f},
    {{-2.3f, 0.7f, 0.8f}, 0.7f, {0.9f, 0.25f, 0.2f}, 0.25f},
    {{2.2f, 0.8f, -0.5f}, 0.8f, {0.2f, 0.5f, 0.95f}, 0.35f},
    {{0.9f, 0.4f, 2.0f}, 0.4f, {0.95f, 0.8f, 0.2f}, 0.1f},
    {{-1.2f, 0.35f, -2.1f}, 0.35f, {0.3f, 0.9f, 0.4f}, 0.1f},
    {{1.6f, 0.3f, 1.4f}, 0.3f, {0.9f, 0.4f, 0.9f}, 0.5f},
    {{-0.4f, 2.6f, -1.6f}, 0.5f, {1, 1, 1}, 0.6f},
};
static v3 light = {4, 7, 3};
static long rays_cast;

static int hit(v3 o, v3 d, float *tmin, int *id, v3 *n)
{
    int h = 0;
    for (int i = 0; i < NS; i++) {
        v3 oc = sub(o, S[i].c);
        float b = dot(oc, d), c = dot(oc, oc) - S[i].r * S[i].r, disc = b * b - c;
        if (disc < 0) continue;
        float t = -b - sqrtf(disc);
        if (t > 1e-3f && t < *tmin) { *tmin = t; *id = i; h = 1; }
    }
    if (d.y < -1e-4f) { /* ground plane y = 0 */
        float t = -o.y / d.y;
        if (t > 1e-3f && t < *tmin) { *tmin = t; *id = -1; h = 1; }
    }
    if (h) {
        v3 p = add(o, mul(d, *tmin));
        *n = *id >= 0 ? mul(sub(p, S[*id].c), 1.0f / S[*id].r) : V(0, 1, 0);
    }
    return h;
}

static v3 trace(v3 o, v3 d, int depth, long *rays)
{
    (*rays)++;
    float t = 1e30f;
    int id;
    v3 n;
    if (!hit(o, d, &t, &id, &n)) {
        float k = 0.5f + 0.5f * d.y;
        return V(0.35f + 0.3f * k, 0.5f + 0.3f * k, 0.8f + 0.2f * k);
    }
    v3 p = add(o, mul(d, t));
    v3 col;
    float refl;
    if (id < 0) {
        int chk = ((int)floorf(p.x) + (int)floorf(p.z)) & 1;
        col = chk ? V(0.85f, 0.85f, 0.85f) : V(0.25f, 0.25f, 0.28f);
        refl = 0.15f;
    } else {
        col = S[id].col;
        refl = S[id].refl;
    }
    v3 l = sub(light, p);
    float ld = sqrtf(dot(l, l));
    l = mul(l, 1.0f / ld);
    float diff = dot(n, l);
    if (diff < 0) diff = 0;
    /* shadow ray */
    (*rays)++;
    float st = ld;
    int sid;
    v3 sn;
    if (diff > 0 && hit(p, l, &st, &sid, &sn) && st < ld) diff *= 0.15f;
    v3 h = norm(sub(l, d));
    float sp = dot(n, h);
    sp = sp > 0 ? powf(sp, 40) : 0;
    v3 c = add(mul(col, 0.12f + 0.88f * diff), V(sp * diff, sp * diff, sp * diff));
    if (depth < 3 && refl > 0) {
        v3 r = sub(d, mul(n, 2 * dot(d, n)));
        c = add(mul(c, 1 - refl), mul(trace(p, r, depth + 1, rays), refl));
    }
    return c;
}

static uint32_t *rt_px;
static int rt_w, rt_h, rt_stride;
static v3 cam_o, cam_f, cam_r, cam_u;
static void rt_row(int y)
{
    long rays = 0;
    float aspect = (float)rt_w / rt_h;
    for (int x = 0; x < rt_w; x++) {
        float u = ((x + 0.5f) / rt_w * 2 - 1) * aspect * 0.6f, v = (1 - (y + 0.5f) / rt_h * 2) * 0.6f;
        v3 d = norm(add(cam_f, add(mul(cam_r, u), mul(cam_u, v))));
        v3 c = trace(cam_o, d, 0, &rays);
        uint32_t r = c.x >= 1 ? 255 : (uint32_t)(c.x * 255), g2 = c.y >= 1 ? 255 : (uint32_t)(c.y * 255), b = c.z >= 1 ? 255 : (uint32_t)(c.z * 255);
        rt_px[(size_t)y * rt_stride + x] = 0xff000000u | (b << 16) | (g2 << 8) | r;
    }
    __atomic_fetch_add(&rays_cast, rays, __ATOMIC_RELAXED);
}
static void render_rt(uint32_t *px, int stride, int frame)
{
    float a = frame * 0.06f;
    cam_o = V(sinf(a) * 7, 3.2f, cosf(a) * 7);
    cam_f = norm(sub(V(0, 0.8f, 0), cam_o));
    cam_r = norm(cross(cam_f, V(0, 1, 0)));
    cam_u = cross(cam_r, cam_f);
    rt_px = px; rt_stride = stride;
    parallel_for(rt_h, rt_row);
}

/* ---- physics ---- */
static int NB = 3000;
static float *px_, *py_, *ox_, *oy_, *nx_, *ny_;
static int *cell_start, *cell_items, gw, gh;
static float rad, cellsz, W, H;
static uint32_t brng = 7;
static float brand(void) { brng = brng * 1664525u + 1013904223u; return (brng >> 8) * (1.0f / 16777216.0f); }
static long contacts;

static void phys_init(int w, int h)
{
    W = (float)w; H = (float)h;
    rad = sqrtf(W * H * 0.35f / (NB * 3.14159f)); /* balls cover ~35% of the screen */
    cellsz = 2 * rad;
    gw = (int)(W / cellsz) + 1; gh = (int)(H / cellsz) + 1;
    px_ = malloc(NB * 4 * 6); py_ = px_ + NB; ox_ = py_ + NB; oy_ = ox_ + NB; nx_ = oy_ + NB; ny_ = nx_ + NB;
    cell_start = malloc((gw * gh + 1) * 4);
    cell_items = malloc(NB * 4);
    for (int i = 0; i < NB; i++) {
        px_[i] = rad + brand() * (W - 2 * rad);
        py_[i] = rad + brand() * (H * 0.6f);
        ox_[i] = px_[i] - (brand() - 0.5f) * 2;
        oy_[i] = py_[i];
    }
}
static int cell_of(float x, float y)
{
    int cx = (int)(x / cellsz), cy = (int)(y / cellsz);
    if (cx < 0) cx = 0; if (cx >= gw) cx = gw - 1;
    if (cy < 0) cy = 0; if (cy >= gh) cy = gh - 1;
    return cy * gw + cx;
}
#define CHUNK 64
static void phys_solve(int chunk)
{
    long cnt = 0;
    int i1 = (chunk + 1) * CHUNK < NB ? (chunk + 1) * CHUNK : NB;
    for (int i = chunk * CHUNK; i < i1; i++) {
        float x = px_[i], y = py_[i], dx = 0, dy = 0;
        int cx = (int)(x / cellsz), cy = (int)(y / cellsz);
        for (int yy = cy - 1; yy <= cy + 1; yy++) {
            if (yy < 0 || yy >= gh) continue;
            for (int xx = cx - 1; xx <= cx + 1; xx++) {
                if (xx < 0 || xx >= gw) continue;
                int c = yy * gw + xx;
                for (int k = cell_start[c]; k < cell_start[c + 1]; k++) {
                    int j = cell_items[k];
                    if (j == i) continue;
                    float ex = x - px_[j], ey = y - py_[j], d2 = ex * ex + ey * ey;
                    if (d2 < 4 * rad * rad && d2 > 1e-8f) {
                        float d = sqrtf(d2), push = (2 * rad - d) * 0.5f / d;
                        dx += ex * push; dy += ey * push;
                        cnt++;
                    }
                }
            }
        }
        x += dx * 0.8f; y += dy * 0.8f;
        if (x < rad) x = rad; if (x > W - rad) x = W - rad;
        if (y < rad) y = rad; if (y > H - rad) y = H - rad;
        nx_[i] = x; ny_[i] = y;
    }
    __atomic_fetch_add(&contacts, cnt, __ATOMIC_RELAXED);
}
static void phys_integrate(int chunk)
{
    int i1 = (chunk + 1) * CHUNK < NB ? (chunk + 1) * CHUNK : NB;
    for (int i = chunk * CHUNK; i < i1; i++) {
        float vx = (px_[i] - ox_[i]) * 0.999f, vy = (py_[i] - oy_[i]) * 0.999f;
        ox_[i] = px_[i]; oy_[i] = py_[i];
        px_[i] += vx; py_[i] += vy + 0.15f;
    }
}
static void phys_step(int substeps)
{
    int chunks = (NB + CHUNK - 1) / CHUNK;
    for (int s = 0; s < substeps; s++) {
        parallel_for(chunks, phys_integrate);
        /* counting sort into the grid */
        int nc = gw * gh;
        for (int c = 0; c <= nc; c++) cell_start[c] = 0;
        for (int i = 0; i < NB; i++) cell_start[cell_of(px_[i], py_[i]) + 1]++;
        for (int c = 0; c < nc; c++) cell_start[c + 1] += cell_start[c];
        for (int i = 0; i < NB; i++) {
            int c = cell_of(px_[i], py_[i]);
            cell_items[cell_start[c]++] = i;
        }
        for (int c = nc; c > 0; c--) cell_start[c] = cell_start[c - 1];
        cell_start[0] = 0;
        parallel_for(chunks, phys_solve);
        for (int i = 0; i < NB; i++) { px_[i] = nx_[i]; py_[i] = ny_[i]; }
    }
}
static void render_phys(uint32_t *px, int stride, int w, int h)
{
    for (int y = 0; y < h; y++)
        for (int x = 0; x < w; x++) px[(size_t)y * stride + x] = 0xff201810u;
    /* the world is the same size on every phone; draw it scaled to this screen */
    float sx = (float)w / W, sy = (float)h / H;
    int r = (int)(rad * sx);
    if (r < 1) r = 1;
    for (int i = 0; i < NB; i++) {
        int x0 = (int)(px_[i] * sx), y0 = (int)(py_[i] * sy);
        uint32_t c = 0xff000000u | ((uint32_t)(i * 37 % 200 + 55) << 16) | ((uint32_t)(i * 91 % 200 + 55) << 8) | 230u;
        for (int dy = -r; dy <= r; dy++)
            for (int dx = -r; dx <= r; dx++)
                if (dx * dx + dy * dy <= r * r && x0 + dx >= 0 && x0 + dx < w && y0 + dy >= 0 && y0 + dy < h) px[(size_t)(y0 + dy) * stride + x0 + dx] = c;
    }
}

/* ---- the benchmark driver ---- */
static int rt_frames = 10, phys_frames = 120, substeps = 4;
static void load_config(void)
{
    AAsset *a = AAssetManager_open(g.activity->assetManager, "bench.txt", 0);
    if (!a) return;
    char buf[512] = {0};
    AAsset_read(a, buf, sizeof buf - 1);
    AAsset_close(a);
    char *p;
    if ((p = strstr(buf, "rt_frames="))) rt_frames = atoi(p + 10);
    if ((p = strstr(buf, "physics_frames="))) phys_frames = atoi(p + 15);
    if ((p = strstr(buf, "bodies="))) NB = atoi(p + 7);
    if ((p = strstr(buf, "substeps="))) substeps = atoi(p + 9);
}

typedef struct { double sum, max, min; int n; double t0; } stat;
static void st_add(stat *s, double v) { s->sum += v; s->n++; if (v > s->max) s->max = v; if (s->n == 1 || v < s->min) s->min = v; }

static void *bench_thread(void *arg)
{
    (void)arg;
    ALooper *looper = ALooper_prepare(1);
    ALooper_addFd(looper, g.msgread, 1, 1, 0, 0);
    load_config();
    ncores = (int)sysconf(0x61); /* _SC_NPROCESSORS_ONLN (bionic) */
    if (ncores < 1) ncores = 1;
    if (ncores > 16) ncores = 16;
    for (int i = 1; i < ncores; i++) {
        pthread_t t;
        pthread_create(&t, 0, worker, 0);
    }
    __android_log_print(4, TAG, "%d cores; ray tracing %d frames, then physics %d bodies x %d substeps for %d frames", ncores, rt_frames, NB, substeps, phys_frames);
    pthread_mutex_lock(&g.lock);
    g.running = 1;
    pthread_cond_broadcast(&g.cond);
    pthread_mutex_unlock(&g.lock);

    int frame = 0, resumed = 0, w = 0, h = 0, phase = 0;
    stat rt = {0}, ph = {0};
    double phase_t0 = 0;
    for (;;) {
        int ident, events;
        void *data;
        while ((ident = ALooper_pollAll(g.window && resumed ? 0 : -1, 0, &events, &data)) >= 0) {
            if (ident != 1) continue;
            char c;
            if (read(g.msgread, &c, 1) != 1) continue;
            switch (c) {
            case CMD_WINDOW:
                g.window = g.pending_window;
                w = ANativeWindow_getWidth(g.window) / 2;
                h = ANativeWindow_getHeight(g.window) / 2;
                ANativeWindow_setBuffersGeometry(g.window, w, h, 1);
                rt_w = w; rt_h = h;
                phys_init(540, 1200); /* same world on every phone, so the work is identical */
                __android_log_print(4, TAG, "screen %dx%d, rendering at %dx%d", w * 2, h * 2, w, h);
                break;
            case CMD_TERM_WINDOW: g.window = 0; break;
            case CMD_RESUME: resumed = 1; break;
            case CMD_PAUSE: resumed = 0; break;
            case CMD_DESTROY: g.destroyed = 1; ack(); return 0;
            }
            ack();
        }
        if (!g.window || !resumed || phase > 1) continue;
        ANativeWindow_Buffer b;
        if (ANativeWindow_lock(g.window, &b, 0) != 0) continue;
        double t0 = now_ms();
        if (frame == 0) phase_t0 = t0;
        if (phase == 0) render_rt((uint32_t *)b.bits, b.stride, frame);
        else {
            phys_step(substeps);
            render_phys((uint32_t *)b.bits, b.stride, w, h);
        }
        double work = now_ms() - t0;
        ANativeWindow_unlockAndPost(g.window);
        frame++;
        if (phase == 0) {
            st_add(&rt, work);
            if (frame == rt_frames) {
                double span = now_ms() - phase_t0;
                __android_log_print(4, TAG, "RESULT raytracing res=%dx%d frames=%d avg_ms=%.2f min_ms=%.2f max_ms=%.2f fps=%.2f mrays_per_s=%.2f cores=%d",
                                    w, h, rt.n, rt.sum / rt.n, rt.min, rt.max, rt.n * 1000.0 / span, rays_cast / (rt.sum * 1000.0), ncores);
                phase = 1; frame = 0;
            }
        } else {
            st_add(&ph, work);
            if (frame == phys_frames) {
                double span = now_ms() - phase_t0;
                __android_log_print(4, TAG, "RESULT physics bodies=%d substeps=%d frames=%d avg_ms=%.2f min_ms=%.2f max_ms=%.2f fps=%.2f contacts_per_frame=%ld cores=%d",
                                    NB, substeps, ph.n, ph.sum / ph.n, ph.min, ph.max, ph.n * 1000.0 / span, contacts / ph.n, ncores);
                phase = 2;
                __android_log_print(4, TAG, "benchmark done");
                exit(0);
            }
        }
    }
}

static void on_window_created(ANativeActivity *a, ANativeWindow *w) { (void)a; g.pending_window = w; send_cmd(CMD_WINDOW); wait_ack(); }
static void on_window_destroyed(ANativeActivity *a, ANativeWindow *w) { (void)a; (void)w; send_cmd(CMD_TERM_WINDOW); wait_ack(); }
static void on_resume(ANativeActivity *a) { (void)a; send_cmd(CMD_RESUME); wait_ack(); }
static void on_pause(ANativeActivity *a) { (void)a; send_cmd(CMD_PAUSE); wait_ack(); }
static void on_destroy(ANativeActivity *a) { (void)a; send_cmd(CMD_DESTROY); wait_ack(); }

__attribute__((visibility("default"))) void ANativeActivity_onCreate(ANativeActivity *a, void *saved, size_t size)
{
    (void)saved; (void)size;
    g.activity = a;
    a->callbacks->onNativeWindowCreated = on_window_created;
    a->callbacks->onNativeWindowDestroyed = on_window_destroyed;
    a->callbacks->onResume = on_resume;
    a->callbacks->onPause = on_pause;
    a->callbacks->onDestroy = on_destroy;
    int fds[2];
    pipe(fds);
    g.msgread = fds[0];
    g.msgwrite = fds[1];
    pthread_t t;
    pthread_create(&t, 0, bench_thread, 0);
    pthread_mutex_lock(&g.lock);
    while (!g.running) pthread_cond_wait(&g.cond, &g.lock);
    pthread_mutex_unlock(&g.lock);
}
