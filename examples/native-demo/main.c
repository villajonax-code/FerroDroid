/*
 * FerroDroid demo: a small software-rendered NativeActivity game.
 * Particles bounce around, touches spawn bursts, and a frame-time bar is drawn.
 * It uses only NDK C APIs (ANativeActivity, ALooper, AInputQueue,
 * ANativeWindow, AAssetManager, liblog) and pthreads, like a real NDK app.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */
#include <stdint.h>
#include <stddef.h>

/* ---- the NDK declarations this file needs ---- */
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
float sinf(float);
float cosf(float);
float sqrtf(float);
int atoi(const char *);
char *strstr(const char *, const char *);
struct timespec { long tv_sec, tv_nsec; };
int clock_gettime(int, struct timespec *);

#define TAG "ferro-demo"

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

/* ---- the game ---- */
#define NP 600
static struct { float x, y, vx, vy; uint32_t c; } P[NP];
static int np;
static uint32_t rng = 12345;
static float frand(void) { rng = rng * 1664525u + 1013904223u; return (rng >> 8) * (1.0f / 16777216.0f); }
static int bw, bh, touches, gravity_pct = 100;

static void spawn(float x, float y, int n)
{
    for (int k = 0; k < n; k++) {
        int i = np < NP ? np++ : (int)(frand() * NP);
        float a = frand() * 6.2831853f, s = 2 + frand() * 10;
        P[i].x = x; P[i].y = y;
        P[i].vx = cosf(a) * s; P[i].vy = sinf(a) * s;
        P[i].c = 0xff000000u | ((uint32_t)(80 + frand() * 175) << 16) | ((uint32_t)(80 + frand() * 175) << 8) | 255u;
    }
}

static void render(uint32_t *px, int stride, int frame, double frame_ms)
{
    /* animated background gradient */
    for (int y = 0; y < bh; y++) {
        uint32_t *row = px + (size_t)y * stride;
        uint32_t r = (uint32_t)(20 + 20 * sinf(frame * 0.02f + y * 0.01f) + 20);
        uint32_t col = 0xff000000u | ((uint32_t)(y * 60 / bh) << 16) | (r << 8) | 30u;
        for (int x = 0; x < bw; x++) row[x] = col;
    }
    /* particles: physics + filled squares */
    float gy = 0.25f * gravity_pct / 100.0f;
    for (int i = 0; i < np; i++) {
        P[i].vy += gy;
        P[i].x += P[i].vx; P[i].y += P[i].vy;
        if (P[i].x < 0) { P[i].x = 0; P[i].vx = -P[i].vx * 0.9f; }
        if (P[i].x > bw - 4) { P[i].x = (float)(bw - 4); P[i].vx = -P[i].vx * 0.9f; }
        if (P[i].y > bh - 4) { P[i].y = (float)(bh - 4); P[i].vy = -P[i].vy * 0.8f; }
        if (P[i].y < 0) { P[i].y = 0; P[i].vy = -P[i].vy; }
        int x0 = (int)P[i].x, y0 = (int)P[i].y;
        for (int dy = 0; dy < 4; dy++)
            for (int dx = 0; dx < 4; dx++) px[(size_t)(y0 + dy) * stride + x0 + dx] = P[i].c;
    }
    /* a rotating ring of dots */
    float cx = bw * 0.5f, cy = bh * 0.3f;
    for (int k = 0; k < 64; k++) {
        float a = k * 0.0981747f + frame * 0.03f;
        int x = (int)(cx + cosf(a) * bw * 0.3f), y = (int)(cy + sinf(a) * bw * 0.3f);
        for (int dy = -3; dy <= 3; dy++)
            for (int dx = -3; dx <= 3; dx++)
                if (x + dx >= 0 && x + dx < bw && y + dy >= 0 && y + dy < bh) px[(size_t)(y + dy) * stride + x + dx] = 0xff40e0ffu;
    }
    /* frame-time bar: green under 16.7 ms, red above */
    int len = (int)(frame_ms * 10);
    if (len > bw) len = bw;
    uint32_t bc = frame_ms <= 16.7 ? 0xff30ff30u : 0xff3030ffu;
    for (int y = bh - 12; y < bh - 4; y++)
        for (int x = 0; x < len; x++) px[(size_t)y * stride + x] = bc;
}

static double now_ms(void)
{
    struct timespec t;
    clock_gettime(1, &t);
    return t.tv_sec * 1e3 + t.tv_nsec / 1e6;
}

static void load_config(void)
{
    AAsset *a = AAssetManager_open(g.activity->assetManager, "config.txt", 0);
    if (!a) {
        __android_log_print(5, TAG, "assets/config.txt not found, using defaults");
        return;
    }
    char buf[256] = {0};
    AAsset_read(a, buf, sizeof buf - 1);
    AAsset_close(a);
    char *p = strstr(buf, "gravity_pct=");
    if (p) gravity_pct = atoi(p + 12);
    __android_log_print(4, TAG, "config from assets: gravity_pct=%d", gravity_pct);
}

static void *game_thread(void *arg)
{
    (void)arg;
    ALooper *looper = ALooper_prepare(1);
    ALooper_addFd(looper, g.msgread, 1, 1, 0, 0);
    __android_log_print(4, TAG, "game thread started");
    load_config();
    pthread_mutex_lock(&g.lock);
    g.running = 1;
    pthread_cond_broadcast(&g.cond);
    pthread_mutex_unlock(&g.lock);

    int frame = 0, resumed = 0;
    double last = now_ms(), frame_ms = 0;
    for (;;) {
        int ident, events;
        void *data;
        while ((ident = ALooper_pollAll(g.window && resumed ? 0 : -1, 0, &events, &data)) >= 0) {
            if (ident == 1) {
                char c;
                if (read(g.msgread, &c, 1) != 1) continue;
                switch (c) {
                case CMD_WINDOW:
                    g.window = g.pending_window;
                    bw = ANativeWindow_getWidth(g.window) / 2;
                    bh = ANativeWindow_getHeight(g.window) / 2;
                    ANativeWindow_setBuffersGeometry(g.window, bw, bh, 1);
                    __android_log_print(4, TAG, "window %dx%d, drawing at %dx%d", bw * 2, bh * 2, bw, bh);
                    spawn(bw * 0.5f, bh * 0.5f, 200);
                    break;
                case CMD_TERM_WINDOW: g.window = 0; break;
                case CMD_INPUT:
                    if (g.queue) AInputQueue_detachLooper(g.queue);
                    g.queue = g.pending_queue;
                    if (g.queue) AInputQueue_attachLooper(g.queue, looper, 2, 0, 0);
                    break;
                case CMD_RESUME: resumed = 1; break;
                case CMD_PAUSE: resumed = 0; break;
                case CMD_DESTROY:
                    __android_log_print(4, TAG, "destroy after %d frames, %d touches", frame, touches);
                    g.destroyed = 1;
                    ack();
                    return 0;
                }
                ack();
            } else if (ident == 2 && g.queue) {
                AInputEvent *e;
                while (AInputQueue_getEvent(g.queue, &e) >= 0) {
                    if (AInputQueue_preDispatchEvent(g.queue, e)) continue;
                    int handled = 0;
                    if (AInputEvent_getType(e) == 2 && (AMotionEvent_getAction(e) & 0xff) == 0) {
                        touches++;
                        spawn(AMotionEvent_getX(e, 0) / 2, AMotionEvent_getY(e, 0) / 2, 120);
                        __android_log_print(3, TAG, "touch %d at %.0f,%.0f", touches, AMotionEvent_getX(e, 0), AMotionEvent_getY(e, 0));
                        handled = 1;
                    }
                    AInputQueue_finishEvent(g.queue, e, handled);
                }
            }
        }
        if (g.window && resumed) {
            ANativeWindow_Buffer b;
            if (ANativeWindow_lock(g.window, &b, 0) == 0) {
                render((uint32_t *)b.bits, b.stride, frame, frame_ms);
                ANativeWindow_unlockAndPost(g.window);
                frame++;
                double t = now_ms();
                frame_ms = t - last;
                last = t;
                if (frame % 120 == 0) __android_log_print(4, TAG, "frame %d, last frame %.2f ms, %d particles", frame, frame_ms, np);
            }
        }
    }
}

static void on_window_created(ANativeActivity *a, ANativeWindow *w) { (void)a; g.pending_window = w; send_cmd(CMD_WINDOW); wait_ack(); }
static void on_window_destroyed(ANativeActivity *a, ANativeWindow *w) { (void)a; (void)w; send_cmd(CMD_TERM_WINDOW); wait_ack(); }
static void on_input_created(ANativeActivity *a, AInputQueue *q) { (void)a; g.pending_queue = q; send_cmd(CMD_INPUT); wait_ack(); }
static void on_input_destroyed(ANativeActivity *a, AInputQueue *q) { (void)a; (void)q; g.pending_queue = 0; send_cmd(CMD_INPUT); wait_ack(); }
static void on_resume(ANativeActivity *a) { (void)a; send_cmd(CMD_RESUME); wait_ack(); }
static void on_pause(ANativeActivity *a) { (void)a; send_cmd(CMD_PAUSE); wait_ack(); }
static void on_destroy(ANativeActivity *a) { (void)a; send_cmd(CMD_DESTROY); wait_ack(); }

__attribute__((visibility("default"))) void ANativeActivity_onCreate(ANativeActivity *a, void *saved, size_t size)
{
    (void)saved; (void)size;
    __android_log_print(4, TAG, "ANativeActivity_onCreate (sdk %d, data dir %s)", a->sdkVersion, a->internalDataPath);
    g.activity = a;
    a->callbacks->onNativeWindowCreated = on_window_created;
    a->callbacks->onNativeWindowDestroyed = on_window_destroyed;
    a->callbacks->onInputQueueCreated = on_input_created;
    a->callbacks->onInputQueueDestroyed = on_input_destroyed;
    a->callbacks->onResume = on_resume;
    a->callbacks->onPause = on_pause;
    a->callbacks->onDestroy = on_destroy;
    int fds[2];
    pipe(fds);
    g.msgread = fds[0];
    g.msgwrite = fds[1];
    pthread_t t;
    pthread_create(&t, 0, game_thread, 0);
    pthread_mutex_lock(&g.lock);
    while (!g.running) pthread_cond_wait(&g.cond, &g.lock);
    pthread_mutex_unlock(&g.lock);
}
