#ifdef __ANDROID__

#include "presentation_backend.hpp"
#include "wayland_host.hpp"

#include <algorithm>
#include <android/keycodes.h>
#include <android/log.h>
#include <android/native_window_jni.h>
#include <array>
#include <cstdint>
#include <jni.h>
#include <sys/resource.h>
#include <unistd.h>
#include <linux/input-event-codes.h>
#include <memory>
#include <string>

namespace {

constexpr const char* kLogTag        = "AndySurfaceJNI";
constexpr int         kMaxStackBatch = 320;

struct JniHostContext {
    JavaVM*                                       jvm                         = nullptr;
    jobject                                       activity_global             = nullptr;
    jmethodID                                     on_frame_req_mid            = nullptr;
    jmethodID                                     on_clients_disconnected_mid = nullptr;
    std::unique_ptr<andy::surface::WaylandHostServer> server;
};

uint32_t translate_android_keycode(jint key_code) {
    if (key_code >= AKEYCODE_A && key_code <= AKEYCODE_Z) {
        static constexpr uint32_t kAlphaMap[26] = {
            KEY_A, KEY_B, KEY_C, KEY_D, KEY_E, KEY_F, KEY_G, KEY_H, KEY_I,
            KEY_J, KEY_K, KEY_L, KEY_M, KEY_N, KEY_O, KEY_P, KEY_Q, KEY_R,
            KEY_S, KEY_T, KEY_U, KEY_V, KEY_W, KEY_X, KEY_Y, KEY_Z,
        };
        return kAlphaMap[key_code - AKEYCODE_A];
    }
    if (key_code >= AKEYCODE_1 && key_code <= AKEYCODE_9) {
        return static_cast<uint32_t>(KEY_1 + (key_code - AKEYCODE_1));
    }
    if (key_code == AKEYCODE_0) {
        return KEY_0;
    }
    if (key_code >= AKEYCODE_F1 && key_code <= AKEYCODE_F10) {
        return static_cast<uint32_t>(KEY_F1 + (key_code - AKEYCODE_F1));
    }
    switch (key_code) {
        case AKEYCODE_F11: return KEY_F11;
        case AKEYCODE_F12: return KEY_F12;
        case AKEYCODE_ESCAPE:
        case AKEYCODE_BACK: return KEY_ESC;
        case AKEYCODE_ENTER:
        case AKEYCODE_NUMPAD_ENTER: return KEY_ENTER;
        case AKEYCODE_DEL: return KEY_BACKSPACE;
        case AKEYCODE_FORWARD_DEL: return KEY_DELETE;
        case AKEYCODE_INSERT: return KEY_INSERT;
        case AKEYCODE_TAB: return KEY_TAB;
        case AKEYCODE_SPACE: return KEY_SPACE;
        case AKEYCODE_CAPS_LOCK: return KEY_CAPSLOCK;
        case AKEYCODE_SHIFT_LEFT: return KEY_LEFTSHIFT;
        case AKEYCODE_SHIFT_RIGHT: return KEY_RIGHTSHIFT;
        case AKEYCODE_CTRL_LEFT: return KEY_LEFTCTRL;
        case AKEYCODE_CTRL_RIGHT: return KEY_RIGHTCTRL;
        case AKEYCODE_ALT_LEFT: return KEY_LEFTALT;
        case AKEYCODE_ALT_RIGHT: return KEY_RIGHTALT;
        case AKEYCODE_META_LEFT: return KEY_LEFTMETA;
        case AKEYCODE_META_RIGHT: return KEY_RIGHTMETA;
        case AKEYCODE_GRAVE: return KEY_GRAVE;
        case AKEYCODE_MINUS: return KEY_MINUS;
        case AKEYCODE_EQUALS: return KEY_EQUAL;
        case AKEYCODE_LEFT_BRACKET: return KEY_LEFTBRACE;
        case AKEYCODE_RIGHT_BRACKET: return KEY_RIGHTBRACE;
        case AKEYCODE_BACKSLASH: return KEY_BACKSLASH;
        case AKEYCODE_SEMICOLON: return KEY_SEMICOLON;
        case AKEYCODE_APOSTROPHE: return KEY_APOSTROPHE;
        case AKEYCODE_COMMA: return KEY_COMMA;
        case AKEYCODE_PERIOD: return KEY_DOT;
        case AKEYCODE_SLASH: return KEY_SLASH;
        case AKEYCODE_MOVE_HOME: return KEY_HOME;
        case AKEYCODE_MOVE_END: return KEY_END;
        case AKEYCODE_PAGE_UP: return KEY_PAGEUP;
        case AKEYCODE_PAGE_DOWN: return KEY_PAGEDOWN;
        case AKEYCODE_VOLUME_UP: return KEY_VOLUMEUP;
        case AKEYCODE_VOLUME_DOWN: return KEY_VOLUMEDOWN;
        case AKEYCODE_VOLUME_MUTE: return KEY_MUTE;
        case AKEYCODE_POWER: return KEY_POWER;
        case AKEYCODE_DPAD_UP: return KEY_UP;
        case AKEYCODE_DPAD_DOWN: return KEY_DOWN;
        case AKEYCODE_DPAD_LEFT: return KEY_LEFT;
        case AKEYCODE_DPAD_RIGHT: return KEY_RIGHT;
        default: return 0;
    }
}

JniHostContext* from_handle(jlong handle) {
    return reinterpret_cast<JniHostContext*>(static_cast<uintptr_t>(handle));
}

void invoke_kotlin_void_callback(JniHostContext* ctx, jmethodID mid) {
    if (!ctx || !ctx->jvm || !ctx->activity_global || !mid) {
        return;
    }
    JNIEnv* env      = nullptr;
    bool    attached = false;
    jint    rc       = ctx->jvm->GetEnv(reinterpret_cast<void**>(&env), JNI_VERSION_1_6);
    if (rc == JNI_EDETACHED) {
        if (ctx->jvm->AttachCurrentThread(&env, nullptr) != JNI_OK || !env) {
            return;
        }
        attached = true;
    } else if (rc != JNI_OK || !env) {
        return;
    }

    env->CallVoidMethod(ctx->activity_global, mid);
    if (env->ExceptionCheck()) {
        env->ExceptionClear();
    }

    if (attached) {
        ctx->jvm->DetachCurrentThread();
    }
}

void notify_kotlin_frame_requested(JniHostContext* ctx) {
    if (ctx) {
        invoke_kotlin_void_callback(ctx, ctx->on_frame_req_mid);
    }
}

void notify_kotlin_clients_disconnected(JniHostContext* ctx) {
    if (ctx) {
        invoke_kotlin_void_callback(ctx, ctx->on_clients_disconnected_mid);
    }
}

} // namespace

extern "C" {

JNIEXPORT jlong JNICALL Java_org_andy_surface_SurfaceActivity_nativeCreate(
    JNIEnv* env,
    jobject thiz,
    jstring socket_path,
    jint    width,
    jint    height,
    jint    refresh_rate_mhz,
    jfloat  logical_scale,
    jint    cutout_top_px) {
    if (!socket_path) {
        return 0;
    }
    const char* path_chars = env->GetStringUTFChars(socket_path, nullptr);
    if (!path_chars) {
        return 0;
    }
    std::string path_str(path_chars);
    env->ReleaseStringUTFChars(socket_path, path_chars);

    auto ctx = std::make_unique<JniHostContext>();
    if (env->GetJavaVM(&ctx->jvm) != JNI_OK || !ctx->jvm) {
        __android_log_print(ANDROID_LOG_ERROR, kLogTag, "Failed to obtain JavaVM");
        return 0;
    }

    ctx->activity_global = env->NewGlobalRef(thiz);
    jclass cls           = env->GetObjectClass(thiz);
    if (cls) {
        ctx->on_frame_req_mid = env->GetMethodID(cls, "onNativeFrameRequested", "()V");
        if (env->ExceptionCheck()) {
            env->ExceptionClear();
            ctx->on_frame_req_mid = nullptr;
        }
        ctx->on_clients_disconnected_mid =
            env->GetMethodID(cls, "onNativeAllClientsDisconnected", "()V");
        if (env->ExceptionCheck()) {
            env->ExceptionClear();
            ctx->on_clients_disconnected_mid = nullptr;
        }
        env->DeleteLocalRef(cls);
    }

    andy::surface::WaylandHostConfig cfg{};
    cfg.socket_path      = std::move(path_str);
    cfg.physical_width   = width > 0 ? static_cast<uint32_t>(width) : 1080U;
    cfg.physical_height  = height > 0 ? static_cast<uint32_t>(height) : 2412U;
    cfg.refresh_rate_mhz = refresh_rate_mhz > 0 ? static_cast<uint32_t>(refresh_rate_mhz) : 120000U;
    cfg.logical_scale    = logical_scale > 0.0f ? static_cast<float>(logical_scale) : 2.25f;
    cfg.cutout_top_px    = cutout_top_px >= 0 ? static_cast<uint32_t>(cutout_top_px) : 0U;

    auto backend = andy::surface::create_android_presentation_backend();
    ctx->server  = std::make_unique<andy::surface::WaylandHostServer>(cfg, std::move(backend));

    JniHostContext* raw_ctx = ctx.get();
    ctx->server->set_event_thread_callbacks(
        [raw_ctx]() {
            if (!raw_ctx || !raw_ctx->jvm) {
                return;
            }
            // Match Android THREAD_PRIORITY_URGENT_DISPLAY (-8) so the Wayland event + Vulkan
            // presenter thread is never preempted by background Android services during 120 Hz scroll.
            (void)setpriority(PRIO_PROCESS, 0, -8);
            JNIEnv* thread_env = nullptr;
            if (raw_ctx->jvm->GetEnv(reinterpret_cast<void**>(&thread_env), JNI_VERSION_1_6) == JNI_EDETACHED) {
                JavaVMAttachArgs args{};
                args.version = JNI_VERSION_1_6;
                args.name    = const_cast<char*>("andy-wayland-host");
                args.group   = nullptr;
                (void)raw_ctx->jvm->AttachCurrentThread(&thread_env, &args);
            }
        },
        [raw_ctx]() {
            if (!raw_ctx || !raw_ctx->jvm) {
                return;
            }
            // Match Android THREAD_PRIORITY_URGENT_DISPLAY (-8) so the Wayland event + Vulkan
            // presenter thread is never preempted by background Android services during 120 Hz scroll.
            (void)setpriority(PRIO_PROCESS, 0, -8);
            JNIEnv* thread_env = nullptr;
            if (raw_ctx->jvm->GetEnv(reinterpret_cast<void**>(&thread_env), JNI_VERSION_1_6) == JNI_OK) {
                (void)raw_ctx->jvm->DetachCurrentThread();
            }
        });
    ctx->server->set_frame_requested_callback([raw_ctx]() { notify_kotlin_frame_requested(raw_ctx); });
    ctx->server->set_clients_changed_callback([raw_ctx](uint64_t active_clients) {
        if (active_clients == 0) {
            notify_kotlin_clients_disconnected(raw_ctx);
        }
    });

    if (!ctx->server->start_event_thread()) {
        __android_log_print(ANDROID_LOG_ERROR, kLogTag, "WaylandHostServer::start_event_thread failed");
        if (ctx->activity_global) {
            env->DeleteGlobalRef(ctx->activity_global);
            ctx->activity_global = nullptr;
        }
        return 0;
    }

    return static_cast<jlong>(reinterpret_cast<uintptr_t>(ctx.release()));
}

JNIEXPORT void JNICALL Java_org_andy_surface_SurfaceActivity_nativeDestroy(
    JNIEnv* env,
    jobject /*thiz*/,
    jlong   handle) {
    auto* ctx = from_handle(handle);
    if (!ctx) {
        return;
    }
    if (ctx->server) {
        ctx->server->set_frame_requested_callback(nullptr);
        ctx->server->set_clients_changed_callback(nullptr);
        andy::surface::android_presentation_set_window(ctx->server->presentation_backend(), nullptr);
        ctx->server->stop();
        ctx->server.reset();
    }
    if (ctx->activity_global) {
        env->DeleteGlobalRef(ctx->activity_global);
        ctx->activity_global = nullptr;
    }
    delete ctx;
}

JNIEXPORT void JNICALL Java_org_andy_surface_SurfaceActivity_nativeSetActive(
    JNIEnv* /*env*/,
    jobject /*thiz*/,
    jlong    handle,
    jboolean active) {
    auto* ctx = from_handle(handle);
    if (ctx && ctx->server) {
        ctx->server->set_active(active == JNI_TRUE);
    }
}

JNIEXPORT void JNICALL Java_org_andy_surface_SurfaceActivity_nativeOnSurfaceCreated(
    JNIEnv* env,
    jobject /*thiz*/,
    jlong   handle,
    jobject surface,
    jint    width,
    jint    height) {
    auto* ctx = from_handle(handle);
    if (!ctx || !ctx->server || !surface) {
        return;
    }
    ANativeWindow* window = ANativeWindow_fromSurface(env, surface);
    if (!window) {
        __android_log_print(ANDROID_LOG_ERROR, kLogTag, "ANativeWindow_fromSurface returned null");
        return;
    }
    andy::surface::android_presentation_set_window(ctx->server->presentation_backend(), window);
    ANativeWindow_release(window);
    (void)width;
    (void)height;
}

JNIEXPORT void JNICALL Java_org_andy_surface_SurfaceActivity_nativeOnSurfaceChanged(
    JNIEnv* env,
    jobject /*thiz*/,
    jlong   handle,
    jobject surface,
    jint    width,
    jint    height,
    jint    refresh_rate_mhz,
    jfloat  logical_scale,
    jint    cutout_top_px) {
    auto* ctx = from_handle(handle);
    if (!ctx || !ctx->server) {
        return;
    }
    if (surface) {
        ANativeWindow* window = ANativeWindow_fromSurface(env, surface);
        if (window) {
            andy::surface::android_presentation_set_window(ctx->server->presentation_backend(), window);
            ANativeWindow_release(window);
        }
    }
    if (width > 0 && height > 0) {
        ctx->server->update_geometry(
            static_cast<uint32_t>(width),
            static_cast<uint32_t>(height),
            refresh_rate_mhz > 0 ? static_cast<uint32_t>(refresh_rate_mhz) : 120000U,
            logical_scale > 0.0f ? static_cast<float>(logical_scale) : 2.25f,
            cutout_top_px >= 0 ? static_cast<uint32_t>(cutout_top_px) : 0U);
    }
}

JNIEXPORT void JNICALL Java_org_andy_surface_SurfaceActivity_nativeOnSurfaceDestroyed(
    JNIEnv* /*env*/,
    jobject /*thiz*/,
    jlong   handle) {
    auto* ctx = from_handle(handle);
    if (!ctx || !ctx->server) {
        return;
    }
    andy::surface::android_presentation_set_window(ctx->server->presentation_backend(), nullptr);
}

JNIEXPORT void JNICALL Java_org_andy_surface_SurfaceActivity_nativeUpdateGeometry(
    JNIEnv* /*env*/,
    jobject /*thiz*/,
    jlong   handle,
    jint    width,
    jint    height,
    jint    refresh_rate_mhz,
    jfloat  logical_scale,
    jint    cutout_top_px) {
    auto* ctx = from_handle(handle);
    if (!ctx || !ctx->server || width <= 0 || height <= 0) {
        return;
    }
    ctx->server->update_geometry(
        static_cast<uint32_t>(width),
        static_cast<uint32_t>(height),
        refresh_rate_mhz > 0 ? static_cast<uint32_t>(refresh_rate_mhz) : 120000U,
        logical_scale > 0.0f ? static_cast<float>(logical_scale) : 2.25f,
        cutout_top_px >= 0 ? static_cast<uint32_t>(cutout_top_px) : 0U);
}

JNIEXPORT jboolean JNICALL Java_org_andy_surface_SurfaceActivity_nativeOnVsync(
    JNIEnv* /*env*/,
    jobject /*thiz*/,
    jlong   handle,
    jlong   frame_time_nanos) {
    auto* ctx = from_handle(handle);
    if (!ctx || !ctx->server) {
        return JNI_FALSE;
    }
    const bool more = ctx->server->on_vsync(static_cast<uint64_t>(frame_time_nanos));
    return more ? JNI_TRUE : JNI_FALSE;
}

JNIEXPORT void JNICALL Java_org_andy_surface_SurfaceActivity_nativeOnTouchBatch(
    JNIEnv*     env,
    jobject     /*thiz*/,
    jlong       handle,
    jint        count,
    jintArray   types,
    jintArray   ids,
    jintArray   times_ms,
    jfloatArray xs,
    jfloatArray ys) {
    auto* ctx = from_handle(handle);
    if (!ctx || !ctx->server || count <= 0 || !types || !ids || !times_ms || !xs || !ys) {
        return;
    }

    const int n = std::min<int>(count, kMaxStackBatch);
    std::array<jint, kMaxStackBatch>   raw_types{};
    std::array<jint, kMaxStackBatch>   raw_ids{};
    std::array<jint, kMaxStackBatch>   raw_times{};
    std::array<jfloat, kMaxStackBatch> raw_xs{};
    std::array<jfloat, kMaxStackBatch> raw_ys{};

    env->GetIntArrayRegion(types, 0, n, raw_types.data());
    env->GetIntArrayRegion(ids, 0, n, raw_ids.data());
    env->GetIntArrayRegion(times_ms, 0, n, raw_times.data());
    env->GetFloatArrayRegion(xs, 0, n, raw_xs.data());
    env->GetFloatArrayRegion(ys, 0, n, raw_ys.data());
    if (env->ExceptionCheck()) {
        env->ExceptionClear();
        return;
    }

    std::array<andy::surface::TouchSample, kMaxStackBatch> samples{};
    for (int i = 0; i < n; ++i) {
        samples[i].type    = static_cast<andy::surface::TouchEventType>(raw_types[i]);
        samples[i].id      = static_cast<int32_t>(raw_ids[i]);
        samples[i].time_ms = static_cast<uint32_t>(raw_times[i]);
        samples[i].x       = static_cast<float>(raw_xs[i]);
        samples[i].y       = static_cast<float>(raw_ys[i]);
    }
    ctx->server->inject_touch_batch(samples.data(), static_cast<size_t>(n));
}

JNIEXPORT jboolean JNICALL Java_org_andy_surface_SurfaceActivity_nativeOnKeyEvent(
    JNIEnv*  /*env*/,
    jobject  /*thiz*/,
    jlong    handle,
    jint     scan_code,
    jint     key_code,
    jboolean pressed,
    jint     time_ms) {
    auto* ctx = from_handle(handle);
    if (!ctx || !ctx->server) {
        return JNI_FALSE;
    }
    const uint32_t evdev = scan_code > 0 ? static_cast<uint32_t>(scan_code) : translate_android_keycode(key_code);
    if (evdev == 0) {
        return JNI_FALSE;
    }
    const bool handled = ctx->server->inject_key(evdev, pressed == JNI_TRUE, static_cast<uint32_t>(time_ms));
    return handled ? JNI_TRUE : JNI_FALSE;
}

} // extern "C"

#endif // __ANDROID__
