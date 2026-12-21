#include <jni.h>
#include <android/log.h>
#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES3/gl32.h>
#include <GLES2/gl2ext.h>
#include <openxr/openxr.h>
#include <openxr/openxr_platform.h>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <cmath>
#include <cstring>
#include <mutex>
#include <string>
#include <thread>
#include <vector>

#define LOGI(...) __android_log_print(ANDROID_LOG_INFO, "SchorlXR", __VA_ARGS__)
#define LOGW(...) __android_log_print(ANDROID_LOG_WARN, "SchorlXR", __VA_ARGS__)
#define LOGE(...) __android_log_print(ANDROID_LOG_ERROR, "SchorlXR", __VA_ARGS__)

#ifndef GL_TEXTURE_MAX_ANISOTROPY_EXT
#define GL_TEXTURE_MAX_ANISOTROPY_EXT 0x84FE
#endif
#ifndef GL_MAX_TEXTURE_MAX_ANISOTROPY_EXT
#define GL_MAX_TEXTURE_MAX_ANISOTROPY_EXT 0x84FF
#endif

namespace {

constexpr int MAX_WINDOWS = 16;

// Fullscreen triangle vertex shader: emits NDC in [-1, +1] with zero VBOs.
const char* kFullscreenVertSrc = R"GLSL(#version 320 es
precision highp float;
out vec2 v_ndc;
void main() {
    vec2 pos = vec2((gl_VertexID == 1) ? 3.0 : -1.0, (gl_VertexID == 2) ? 3.0 : -1.0);
    v_ndc = pos;
    gl_Position = vec4(pos, 0.0, 1.0);
}
)GLSL";

// Blit shader: SurfaceTexture (GL_TEXTURE_EXTERNAL_OES) -> regular mipmapped GL_TEXTURE_2D u_atlas.
// Uses exact piecewise sRGB EOTF when writing into a GL_SRGB8_ALPHA8 texture so
// dark code-editor themes preserve shadow contrast without black crush.
const char* kAtlasBlitFragSrc = R"GLSL(#version 320 es
#extension GL_OES_EGL_image_external_essl3 : require
precision highp float;
in vec2 v_ndc;
out vec4 fragColor;
uniform samplerExternalOES u_oes;
uniform mat4 u_stMatrix;
uniform int u_decodeSrgb;

vec3 srgbToLinear(vec3 c) {
    vec3 lo = c / 12.92;
    vec3 hi = pow((c + 0.055) / 1.055, vec3(2.4));
    return mix(lo, hi, step(vec3(0.04045), c));
}

void main() {
    vec2 fboUv = v_ndc * 0.5 + 0.5;
    vec2 flipped = vec2(fboUv.x, 1.0 - fboUv.y);
    vec2 texUv = (u_stMatrix * vec4(flipped, 0.0, 1.0)).xy;
    vec3 c = clamp(texture(u_oes, texUv).rgb, 0.0, 1.0);
    if (u_decodeSrgb != 0) {
        c = srgbToLinear(c);
    }
    fragColor = vec4(c, 1.0);
}
)GLSL";

// Embedded fallback full-dive 3D world shader (active immediately before host push).
const char* kFallbackWorldFragSrc = R"GLSL(#version 320 es
precision highp float;
in vec2 v_ndc;
out vec4 fragColor;

uniform mat4  u_invViewProj;
uniform vec3  u_eyePos;
uniform float u_time;
uniform int   u_eye;
uniform vec2  u_resolution;
uniform int   u_windowCount;
uniform mat4  u_winInvModel[16];
uniform vec4  u_winSize[16];
uniform vec4  u_winUvRect[16];
uniform vec3  u_pointerOrigin;
uniform vec3  u_pointerDir;
uniform int   u_pointerActive;
uniform vec4  u_hostCursor;
uniform sampler2D u_atlas;

struct WinHit { bool hit; float t; int index; vec2 localUv; float edgeDist; };

WinHit traceWindows(vec3 ro, vec3 rd) {
    WinHit best;
    best.hit = false; best.t = 1e9; best.index = -1; best.localUv = vec2(0.0); best.edgeDist = 0.0;
    int count = min(u_windowCount, 16);
    for (int i = 0; i < count; i++) {
        vec3 lro = (u_winInvModel[i] * vec4(ro, 1.0)).xyz;
        vec3 lrd = (u_winInvModel[i] * vec4(rd, 0.0)).xyz;
        if (abs(lrd.z) < 1e-5) continue;
        float t = -lro.z / lrd.z;
        if (t <= 0.02 || t >= best.t) continue;
        vec2 p = lro.xy + lrd.xy * t;
        vec2 d = abs(p) - u_winSize[i].xy * 0.5;
        if (d.x <= 0.006 && d.y <= 0.006) {
            best.hit = true; best.t = t; best.index = i;
            best.localUv = vec2(p.x / u_winSize[i].x + 0.5, 0.5 - p.y / u_winSize[i].y);
            best.edgeDist = max(d.x, d.y);
        }
    }
    return best;
}

vec3 sampleWindowColor(WinHit h, out bool isBezel) {
    isBezel = (h.edgeDist > 0.0);
    int flags = int(u_winSize[h.index].z + 0.5);
    if (isBezel) {
        if ((flags & 4) != 0) return vec3(0.25, 0.95, 0.85);
        if ((flags & 1) != 0) return vec3(0.32, 0.62, 1.00);
        return vec3(0.14, 0.18, 0.26);
    }
    if ((flags & 2) == 0) {
        return vec3(0.03, 0.05, 0.09);
    }
    vec4 rect = u_winUvRect[h.index];
    vec2 uv = mix(rect.xy, rect.zw, clamp(h.localUv, 0.0, 1.0));
    return texture(u_atlas, uv).rgb;
}

vec3 compositeHostCursorFallback(vec3 baseCol, vec2 localUv, vec2 winSizeM, int winId) {
    int curFlags = int(u_hostCursor.w + 0.5);
    if ((curFlags & 1) == 0 || int(u_hostCursor.z + 0.5) != winId) return baseCol;
    vec2 dM = (localUv - u_hostCursor.xy) * winSizeM;
    if (dM.x < -0.008 || dM.x > 0.032 || dM.y < -0.008 || dM.y > 0.038) return baseCol;
    vec2 q = dM / 0.028;
    float dLeft = -q.x;
    float dDiag = (q.x * 0.62 - q.y * 0.64) / 0.891067;
    float dBot = dot(q - vec2(0.0, 0.90), normalize(vec2(0.28, 0.64)));
    float dTri = max(dLeft, max(dDiag, dBot));
    vec2 pa = q - vec2(0.24, 0.68);
    vec2 ba = vec2(0.20, 0.40);
    float dStem = length(pa - ba * clamp(dot(pa, ba) / dot(ba, ba), 0.0, 1.0)) - 0.085;
    float d = min(dTri, dStem);
    float outM = 1.0 - smoothstep(0.085, 0.130, d);
    float fillM = 1.0 - smoothstep(-0.015, 0.030, d);
    vec3 fillCol = ((curFlags & 2) != 0) ? vec3(0.30, 0.95, 1.0) : vec3(0.98, 0.99, 1.0);
    vec3 col = mix(baseCol, vec3(0.02, 0.03, 0.06), outM * 0.95);
    return mix(col, fillCol, fillM);
}

void main() {
    vec4 farClip = u_invViewProj * vec4(v_ndc, 1.0, 1.0);
    vec3 ro = u_eyePos;
    vec3 rd = normalize(farClip.xyz / farClip.w - ro);

    float h = clamp(rd.y, -1.0, 1.0);
    vec3 bg = mix(vec3(0.035, 0.052, 0.095), vec3(0.010, 0.014, 0.032), pow(max(h, 0.0), 0.55));
    float tFloor = 1e9;
    float floorY = min(0.0, ro.y - 1.15);
    if (rd.y < -1e-4 && ro.y > floorY) {
        float t = (floorY - ro.y) / rd.y;
        if (t > 0.0 && t < 120.0) {
            tFloor = t;
            vec3 p = ro + rd * t;
            float dist = length(p.xz);
            vec2 g = abs(fract(p.xz - 0.5) - 0.5) / max(fwidth(p.xz), vec2(1e-4));
            float line = 1.0 - min(min(g.x, g.y), 1.0);
            float fade = exp(-dist * 0.065);
            vec3 floorCol = vec3(0.012, 0.015, 0.024) + vec3(0.11, 0.28, 0.52) * line * 0.65 * fade;
            bg = mix(vec3(0.024, 0.036, 0.065), floorCol, fade);
        }
    }

    WinHit wh = traceWindows(ro, rd);
    vec3 col = bg;
    if (wh.hit && wh.t < tFloor) {
        bool isBezel = false;
        col = sampleWindowColor(wh, isBezel);
        if (!isBezel) {
            int winId = int(u_winSize[wh.index].w + 0.5);
            col = compositeHostCursorFallback(col, wh.localUv, u_winSize[wh.index].xy, winId);
        }
    }
    fragColor = vec4(col, 1.0);
}
)GLSL";

// ---- Column-major 4x4 matrix math ----
void mat4_mul(const float a[16], const float b[16], float out[16]) {
    float r[16];
    for (int c = 0; c < 4; ++c) {
        for (int row = 0; row < 4; ++row) {
            r[c * 4 + row] =
                a[0 * 4 + row] * b[c * 4 + 0] +
                a[1 * 4 + row] * b[c * 4 + 1] +
                a[2 * 4 + row] * b[c * 4 + 2] +
                a[3 * 4 + row] * b[c * 4 + 3];
        }
    }
    std::memcpy(out, r, sizeof(r));
}

void mat4_projection_fov(const XrFovf& fov, float zNear, float zFar, float m[16]) {
    std::memset(m, 0, sizeof(float) * 16);
    const float tanLeft  = std::tan(fov.angleLeft);
    const float tanRight = std::tan(fov.angleRight);
    const float tanUp    = std::tan(fov.angleUp);
    const float tanDown  = std::tan(fov.angleDown);
    const float tanW = tanRight - tanLeft;
    const float tanH = tanUp - tanDown;
    m[0]  = 2.0f / tanW;
    m[5]  = 2.0f / tanH;
    m[8]  = (tanRight + tanLeft) / tanW;
    m[9]  = (tanUp + tanDown) / tanH;
    m[10] = -(zFar + zNear) / (zFar - zNear);
    m[11] = -1.0f;
    m[14] = -(2.0f * zFar * zNear) / (zFar - zNear);
    m[15] = 0.0f;
}

void mat4_inv_pose(float px, float py, float pz, float qx, float qy, float qz, float qw, float out[16]) {
    const float len = std::sqrt(qx * qx + qy * qy + qz * qz + qw * qw);
    if (len > 1e-6f) { qx /= len; qy /= len; qz /= len; qw /= len; }
    else { qx = qy = qz = 0.0f; qw = 1.0f; }

    // Rotation matrix R columns (r0, r1, r2)
    const float xx = qx * qx, yy = qy * qy, zz = qz * qz;
    const float xy = qx * qy, xz = qx * qz, yz = qy * qz;
    const float wx = qw * qx, wy = qw * qy, wz = qw * qz;

    const float r00 = 1.0f - 2.0f * (yy + zz);
    const float r10 = 2.0f * (xy + wz);
    const float r20 = 2.0f * (xz - wy);

    const float r01 = 2.0f * (xy - wz);
    const float r11 = 1.0f - 2.0f * (xx + zz);
    const float r21 = 2.0f * (yz + wx);

    const float r02 = 2.0f * (xz + wy);
    const float r12 = 2.0f * (yz - wx);
    const float r22 = 1.0f - 2.0f * (xx + yy);

    // R^T in upper-left 3x3 (column-major)
    out[0] = r00; out[1] = r01; out[2] = r02; out[3] = 0.0f;
    out[4] = r10; out[5] = r11; out[6] = r12; out[7] = 0.0f;
    out[8] = r20; out[9] = r21; out[10] = r22; out[11] = 0.0f;
    // -R^T * p
    out[12] = -(r00 * px + r10 * py + r20 * pz);
    out[13] = -(r01 * px + r11 * py + r21 * pz);
    out[14] = -(r02 * px + r12 * py + r22 * pz);
    out[15] = 1.0f;
}

bool mat4_inverse(const float m[16], float invOut[16]) {
    float inv[16];
    inv[0] = m[5]*m[10]*m[15] - m[5]*m[11]*m[14] - m[9]*m[6]*m[15] + m[9]*m[7]*m[14] + m[13]*m[6]*m[11] - m[13]*m[7]*m[10];
    inv[4] = -m[4]*m[10]*m[15] + m[4]*m[11]*m[14] + m[8]*m[6]*m[15] - m[8]*m[7]*m[14] - m[12]*m[6]*m[11] + m[12]*m[7]*m[10];
    inv[8] = m[4]*m[9]*m[15] - m[4]*m[11]*m[13] - m[8]*m[5]*m[15] + m[8]*m[7]*m[13] + m[12]*m[5]*m[11] - m[12]*m[7]*m[9];
    inv[12] = -m[4]*m[9]*m[14] + m[4]*m[10]*m[13] + m[8]*m[5]*m[14] - m[8]*m[6]*m[13] - m[12]*m[5]*m[10] + m[12]*m[6]*m[9];

    inv[1] = -m[1]*m[10]*m[15] + m[1]*m[11]*m[14] + m[9]*m[2]*m[15] - m[9]*m[3]*m[14] - m[13]*m[2]*m[11] + m[13]*m[3]*m[10];
    inv[5] = m[0]*m[10]*m[15] - m[0]*m[11]*m[14] - m[8]*m[2]*m[15] + m[8]*m[3]*m[14] + m[12]*m[2]*m[11] - m[12]*m[3]*m[10];
    inv[9] = -m[0]*m[9]*m[15] + m[0]*m[11]*m[13] + m[8]*m[1]*m[15] - m[8]*m[3]*m[13] - m[12]*m[1]*m[11] + m[12]*m[3]*m[9];
    inv[13] = m[0]*m[9]*m[14] - m[0]*m[10]*m[13] - m[8]*m[1]*m[14] + m[8]*m[2]*m[13] + m[12]*m[1]*m[10] - m[12]*m[2]*m[9];

    inv[2] = m[1]*m[6]*m[15] - m[1]*m[7]*m[14] - m[5]*m[2]*m[15] + m[5]*m[3]*m[14] + m[13]*m[2]*m[7] - m[13]*m[3]*m[6];
    inv[6] = -m[0]*m[6]*m[15] + m[0]*m[7]*m[14] + m[4]*m[2]*m[15] - m[4]*m[3]*m[14] - m[12]*m[2]*m[7] + m[12]*m[3]*m[6];
    inv[10] = m[0]*m[5]*m[15] - m[0]*m[7]*m[13] - m[4]*m[1]*m[15] + m[4]*m[3]*m[13] + m[12]*m[1]*m[7] - m[12]*m[3]*m[5];
    inv[14] = -m[0]*m[5]*m[14] + m[0]*m[6]*m[13] + m[4]*m[1]*m[14] - m[4]*m[2]*m[13] - m[12]*m[1]*m[6] + m[12]*m[2]*m[5];

    inv[3] = -m[1]*m[6]*m[11] + m[1]*m[7]*m[10] + m[5]*m[2]*m[11] - m[5]*m[3]*m[10] - m[9]*m[2]*m[7] + m[9]*m[3]*m[6];
    inv[7] = m[0]*m[6]*m[11] - m[0]*m[7]*m[10] - m[4]*m[2]*m[11] + m[4]*m[3]*m[10] + m[8]*m[2]*m[7] - m[8]*m[3]*m[6];
    inv[11] = -m[0]*m[5]*m[11] + m[0]*m[7]*m[9] + m[4]*m[1]*m[11] - m[4]*m[3]*m[9] - m[8]*m[1]*m[7] + m[8]*m[3]*m[5];
    inv[15] = m[0]*m[5]*m[10] - m[0]*m[6]*m[9] - m[4]*m[1]*m[10] + m[4]*m[2]*m[9] + m[8]*m[1]*m[6] - m[8]*m[2]*m[5];

    float det = m[0]*inv[0] + m[1]*inv[4] + m[2]*inv[8] + m[3]*inv[12];
    if (std::fabs(det) < 1e-12f) return false;
    det = 1.0f / det;
    for (int i = 0; i < 16; ++i) invOut[i] = inv[i] * det;
    return true;
}

void quat_forward_neg_z(const XrQuaternionf& q, float& dx, float& dy, float& dz) {
    // Rotate (0, 0, -1) by unit quaternion q
    const float xx = q.x * q.x, yy = q.y * q.y;
    const float xz = q.x * q.z, yz = q.y * q.z;
    const float wx = q.w * q.x, wy = q.w * q.y;
    dx = -2.0f * (xz + wy);
    dy = -2.0f * (yz - wx);
    dz = -(1.0f - 2.0f * (xx + yy));
}

struct WindowGpuData {
    float invModel[16];
    float sizeAndFlags[4]; // width_m, height_m, flags, window_id
    float uvRect[4];       // u0, v0, u1, v1
    float posDebug[3];
};

struct WorldUniforms {
    GLint invViewProj = -1;
    GLint eyePos = -1;
    GLint time = -1;
    GLint eye = -1;
    GLint resolution = -1;
    GLint windowCount = -1;
    GLint winInvModel = -1;
    GLint winSize = -1;
    GLint winUvRect = -1;
    GLint pointerOrigin = -1;
    GLint pointerDir = -1;
    GLint pointerActive = -1;
    GLint hostCursor = -1;
    GLint atlas = -1;
};

struct SwapchainEye {
    XrSwapchain handle = XR_NULL_HANDLE;
    int32_t width = 0;
    int32_t height = 0;
    std::vector<XrSwapchainImageOpenGLESKHR> images;
    std::vector<GLuint> fbos;
};

struct SharedState {
    std::mutex mutex;
    int windowCount = 0;
    WindowGpuData windows[MAX_WINDOWS]{};

    bool hasPendingShader = false;
    int pendingShaderId = 0;
    std::string pendingShaderSrc;

    int videoWidth = 3840;
    int videoHeight = 2160;
    bool videoSizeDirty = true;

    int hostCursorWinId = 0;
    float hostCursorU = 0.5f;
    float hostCursorV = 0.5f;
    int hostCursorFlags = 0;
};

JavaVM* g_vm = nullptr;
jobject g_activity = nullptr;
std::atomic<bool> g_running{false};
std::atomic<bool> g_paused{false};
std::atomic<float> g_renderScale{1.25f};
std::thread g_renderThread;
SharedState g_shared;

GLuint compileShader(GLenum type, const char* src, std::string& logOut) {
    GLuint shader = glCreateShader(type);
    glShaderSource(shader, 1, &src, nullptr);
    glCompileShader(shader);
    GLint ok = 0;
    glGetShaderiv(shader, GL_COMPILE_STATUS, &ok);
    GLint logLen = 0;
    glGetShaderiv(shader, GL_INFO_LOG_LENGTH, &logLen);
    if (logLen > 1) {
        std::string buf(static_cast<size_t>(logLen), '\0');
        glGetShaderInfoLog(shader, logLen, nullptr, buf.data());
        while (!buf.empty() && buf.back() == '\0') buf.pop_back();
        logOut += buf;
    }
    if (!ok) {
        glDeleteShader(shader);
        return 0;
    }
    return shader;
}

GLuint linkProgram(const char* vertSrc, const char* fragSrc, std::string& logOut) {
    GLuint vs = compileShader(GL_VERTEX_SHADER, vertSrc, logOut);
    if (!vs) return 0;
    GLuint fs = compileShader(GL_FRAGMENT_SHADER, fragSrc, logOut);
    if (!fs) {
        glDeleteShader(vs);
        return 0;
    }
    GLuint prog = glCreateProgram();
    glAttachShader(prog, vs);
    glAttachShader(prog, fs);
    glLinkProgram(prog);
    glDeleteShader(vs);
    glDeleteShader(fs);

    GLint ok = 0;
    glGetProgramiv(prog, GL_LINK_STATUS, &ok);
    GLint logLen = 0;
    glGetProgramiv(prog, GL_INFO_LOG_LENGTH, &logLen);
    if (logLen > 1) {
        std::string buf(static_cast<size_t>(logLen), '\0');
        glGetProgramInfoLog(prog, logLen, nullptr, buf.data());
        while (!buf.empty() && buf.back() == '\0') buf.pop_back();
        if (!logOut.empty()) logOut += "\n";
        logOut += buf;
    }
    if (!ok) {
        glDeleteProgram(prog);
        return 0;
    }
    return prog;
}

WorldUniforms resolveWorldUniforms(GLuint prog, const char* label) {
    WorldUniforms u;
    u.invViewProj   = glGetUniformLocation(prog, "u_invViewProj");
    u.eyePos        = glGetUniformLocation(prog, "u_eyePos");
    u.time          = glGetUniformLocation(prog, "u_time");
    u.eye           = glGetUniformLocation(prog, "u_eye");
    u.resolution    = glGetUniformLocation(prog, "u_resolution");
    u.windowCount   = glGetUniformLocation(prog, "u_windowCount");
    GLint rawInv    = glGetUniformLocation(prog, "u_winInvModel");
    GLint idxInv    = glGetUniformLocation(prog, "u_winInvModel[0]");
    GLint rawSz     = glGetUniformLocation(prog, "u_winSize");
    GLint idxSz     = glGetUniformLocation(prog, "u_winSize[0]");
    GLint rawUv     = glGetUniformLocation(prog, "u_winUvRect");
    GLint idxUv     = glGetUniformLocation(prog, "u_winUvRect[0]");
    u.winInvModel   = (rawInv >= 0) ? rawInv : idxInv;
    u.winSize       = (rawSz >= 0) ? rawSz : idxSz;
    u.winUvRect     = (rawUv >= 0) ? rawUv : idxUv;
    u.pointerOrigin = glGetUniformLocation(prog, "u_pointerOrigin");
    u.pointerDir    = glGetUniformLocation(prog, "u_pointerDir");
    u.pointerActive = glGetUniformLocation(prog, "u_pointerActive");
    u.hostCursor    = glGetUniformLocation(prog, "u_hostCursor");
    u.atlas         = glGetUniformLocation(prog, "u_atlas");
    LOGI("Uniforms[%s]: invVP=%d eye=%d winCnt=%d winInv=(%d/%d->%d) winSz=(%d/%d->%d) winUv=(%d/%d->%d) cursor=%d atlas=%d",
         label, u.invViewProj, u.eyePos, u.windowCount,
         rawInv, idxInv, u.winInvModel,
         rawSz, idxSz, u.winSize,
         rawUv, idxUv, u.winUvRect,
         u.hostCursor, u.atlas);
    return u;
}

bool hasGlExtension(const char* target) {
    GLint numExts = 0;
    glGetIntegerv(GL_NUM_EXTENSIONS, &numExts);
    if (numExts > 0) {
        for (GLint i = 0; i < numExts; ++i) {
            const char* ext = reinterpret_cast<const char*>(glGetStringi(GL_EXTENSIONS, static_cast<GLuint>(i)));
            if (ext && std::strcmp(ext, target) == 0) {
                return true;
            }
        }
        return false;
    }
    const char* all = reinterpret_cast<const char*>(glGetString(GL_EXTENSIONS));
    return all && std::strstr(all, target) != nullptr;
}

bool allocateAtlasTexture(GLuint tex, GLuint fbo, int w, int h, bool wantSrgb, float maxAniso) {
    auto tryAlloc = [&](bool useSrgb) -> bool {
        while (glGetError() != GL_NO_ERROR) {}
        glBindTexture(GL_TEXTURE_2D, tex);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR_MIPMAP_LINEAR);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
        float appliedAniso = 1.0f;
        if (maxAniso > 1.0f) {
            const float reqAniso = std::clamp(maxAniso, 1.0f, 16.0f);
            glTexParameterf(GL_TEXTURE_2D, GL_TEXTURE_MAX_ANISOTROPY_EXT, reqAniso);
            glGetTexParameterfv(GL_TEXTURE_2D, GL_TEXTURE_MAX_ANISOTROPY_EXT, &appliedAniso);
        }
        glTexImage2D(
            GL_TEXTURE_2D, 0,
            useSrgb ? GL_SRGB8_ALPHA8 : GL_RGBA8,
            w, h, 0, GL_RGBA, GL_UNSIGNED_BYTE, nullptr
        );
        glBindFramebuffer(GL_FRAMEBUFFER, fbo);
        glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, tex, 0);
        GLenum fboStatus = glCheckFramebufferStatus(GL_FRAMEBUFFER);
        glClearColor(0.0f, 0.0f, 0.0f, 1.0f);
        glClear(GL_COLOR_BUFFER_BIT);
        glGenerateMipmap(GL_TEXTURE_2D);
        GLenum err = glGetError();
        glBindFramebuffer(GL_FRAMEBUFFER, 0);
        glBindTexture(GL_TEXTURE_2D, 0);
        LOGI("Atlas alloc %dx%d srgb=%d aniso=%.1fx(max=%.1fx) fboStatus=0x%x glErr=0x%x",
             w, h, useSrgb ? 1 : 0, appliedAniso, maxAniso,
             static_cast<unsigned>(fboStatus), static_cast<unsigned>(err));
        return (fboStatus == GL_FRAMEBUFFER_COMPLETE) && (err == GL_NO_ERROR);
    };

    if (wantSrgb && tryAlloc(true)) {
        return true;
    }
    if (wantSrgb) {
        LOGW("GL_SRGB8_ALPHA8 atlas FBO/mipmap failed; falling back to GL_RGBA8");
    }
    tryAlloc(false);
    return false;
}

void renderLoop() {
    JNIEnv* env = nullptr;
    if (g_vm->AttachCurrentThread(&env, nullptr) != JNI_OK || !env) {
        LOGE("Failed to attach OpenXR thread to JVM");
        return;
    }

    jclass actCls = env->GetObjectClass(g_activity);
    jmethodID midOesReady = env->GetMethodID(actCls, "onOesTextureReady", "(I)V");
    jmethodID midPollSt = env->GetMethodID(actCls, "pollSurfaceTextureUpdate", "([F)Z");
    jmethodID midShaderStatus = env->GetMethodID(actCls, "onShaderStatus", "(IZLjava/lang/String;)V");
    jmethodID midController = env->GetMethodID(actCls, "onControllerState", "(IIIFFFFFFFFFFFF)V");
    jmethodID midTelemetry = env->GetMethodID(actCls, "onClientTelemetry", "(FFI)V");
    jmethodID midHeadPose = env->GetMethodID(actCls, "onHeadPose", "(FFFFFFF)V");
    jmethodID midXrAvailability = env->GetMethodID(actCls, "onXrAvailability", "(Z)V");

    // 1. Initialize EGL + OpenGL ES 3.2 pbuffer context
    EGLDisplay eglDisplay = eglGetDisplay(EGL_DEFAULT_DISPLAY);
    eglInitialize(eglDisplay, nullptr, nullptr);

    const EGLint cfgAttribs[] = {
        EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8,
        EGL_DEPTH_SIZE, 0,
        EGL_RENDERABLE_TYPE, EGL_OPENGL_ES3_BIT,
        EGL_SURFACE_TYPE, EGL_PBUFFER_BIT,
        EGL_NONE
    };
    EGLConfig eglConfig = nullptr;
    EGLint numConfigs = 0;
    eglChooseConfig(eglDisplay, cfgAttribs, &eglConfig, 1, &numConfigs);
    if (numConfigs < 1) {
        LOGE("eglChooseConfig failed");
        g_vm->DetachCurrentThread();
        return;
    }

    const EGLint ctxAttribs[] = { EGL_CONTEXT_CLIENT_VERSION, 3, EGL_NONE };
    EGLContext eglContext = eglCreateContext(eglDisplay, eglConfig, EGL_NO_CONTEXT, ctxAttribs);
    const EGLint pbufAttribs[] = { EGL_WIDTH, 16, EGL_HEIGHT, 16, EGL_NONE };
    EGLSurface eglSurface = eglCreatePbufferSurface(eglDisplay, eglConfig, pbufAttribs);
    if (!eglMakeCurrent(eglDisplay, eglSurface, eglSurface, eglContext)) {
        LOGE("eglMakeCurrent failed");
        g_vm->DetachCurrentThread();
        return;
    }

    LOGI("GLES ready: %s / %s", glGetString(GL_VENDOR), glGetString(GL_RENDERER));

    // 2. Initialize Khronos OpenXR Loader for Android
    PFN_xrInitializeLoaderKHR pfnInitLoader = nullptr;
    xrGetInstanceProcAddr(XR_NULL_HANDLE, "xrInitializeLoaderKHR",
                          reinterpret_cast<PFN_xrVoidFunction*>(&pfnInitLoader));
    if (pfnInitLoader) {
        XrLoaderInitInfoAndroidKHR loaderInfo{XR_TYPE_LOADER_INIT_INFO_ANDROID_KHR};
        loaderInfo.applicationVM = g_vm;
        loaderInfo.applicationContext = g_activity;
        XrResult lr = pfnInitLoader(reinterpret_cast<const XrLoaderInitInfoBaseHeaderKHR*>(&loaderInfo));
        LOGI("xrInitializeLoaderKHR -> %d", lr);
    }

    // Enumerate available OpenXR extensions
    uint32_t extCount = 0;
    xrEnumerateInstanceExtensionProperties(nullptr, 0, &extCount, nullptr);
    std::vector<XrExtensionProperties> exts(extCount, {XR_TYPE_EXTENSION_PROPERTIES});
    xrEnumerateInstanceExtensionProperties(nullptr, extCount, &extCount, exts.data());
    auto hasExt = [&](const char* name) {
        for (const auto& e : exts) {
            if (std::strcmp(e.extensionName, name) == 0) return true;
        }
        return false;
    };

    std::vector<const char*> enabledExts;
    enabledExts.push_back(XR_KHR_OPENGL_ES_ENABLE_EXTENSION_NAME);
    const bool hasRefreshRate = hasExt(XR_FB_DISPLAY_REFRESH_RATE_EXTENSION_NAME);
    if (hasRefreshRate) {
        enabledExts.push_back(XR_FB_DISPLAY_REFRESH_RATE_EXTENSION_NAME);
    }
    const bool hasPresenceExtension = hasExt(XR_EXT_USER_PRESENCE_EXTENSION_NAME);
    if (hasPresenceExtension) {
        enabledExts.push_back(XR_EXT_USER_PRESENCE_EXTENSION_NAME);
    }

    XrInstanceCreateInfo instInfo{XR_TYPE_INSTANCE_CREATE_INFO};
    std::strncpy(instInfo.applicationInfo.applicationName, "SchorlNativeXR", XR_MAX_APPLICATION_NAME_SIZE - 1);
    instInfo.applicationInfo.applicationVersion = 1;
    std::strncpy(instInfo.applicationInfo.engineName, "Schorl", XR_MAX_ENGINE_NAME_SIZE - 1);
    instInfo.applicationInfo.engineVersion = 1;
    instInfo.applicationInfo.apiVersion = XR_API_VERSION_1_0;
    instInfo.enabledExtensionCount = static_cast<uint32_t>(enabledExts.size());
    instInfo.enabledExtensionNames = enabledExts.data();

    XrInstance instance = XR_NULL_HANDLE;
    XrResult r = xrCreateInstance(&instInfo, &instance);
    if (XR_FAILED(r)) {
        LOGE("xrCreateInstance failed: %d", r);
        g_vm->DetachCurrentThread();
        return;
    }

    XrSystemGetInfo sysInfo{XR_TYPE_SYSTEM_GET_INFO};
    sysInfo.formFactor = XR_FORM_FACTOR_HEAD_MOUNTED_DISPLAY;
    XrSystemId systemId = XR_NULL_SYSTEM_ID;
    r = xrGetSystem(instance, &sysInfo, &systemId);
    if (XR_FAILED(r)) {
        LOGE("xrGetSystem failed: %d", r);
        xrDestroyInstance(instance);
        g_vm->DetachCurrentThread();
        return;
    }

    bool supportsPresence = false;
    if (hasPresenceExtension) {
        XrSystemUserPresencePropertiesEXT presence{XR_TYPE_SYSTEM_USER_PRESENCE_PROPERTIES_EXT};
        XrSystemProperties properties{XR_TYPE_SYSTEM_PROPERTIES, &presence};
        supportsPresence = XR_SUCCEEDED(xrGetSystemProperties(instance, systemId, &properties))
            && presence.supportsUserPresence == XR_TRUE;
    }

    // Mandatory OpenGLES graphics requirements query
    PFN_xrGetOpenGLESGraphicsRequirementsKHR pfnGetGlesReq = nullptr;
    xrGetInstanceProcAddr(instance, "xrGetOpenGLESGraphicsRequirementsKHR",
                          reinterpret_cast<PFN_xrVoidFunction*>(&pfnGetGlesReq));
    XrGraphicsRequirementsOpenGLESKHR glesReq{XR_TYPE_GRAPHICS_REQUIREMENTS_OPENGL_ES_KHR};
    if (pfnGetGlesReq) {
        pfnGetGlesReq(instance, systemId, &glesReq);
    }

    XrGraphicsBindingOpenGLESAndroidKHR binding{XR_TYPE_GRAPHICS_BINDING_OPENGL_ES_ANDROID_KHR};
    binding.display = eglDisplay;
    binding.config = eglConfig;
    binding.context = eglContext;

    XrSessionCreateInfo sessInfo{XR_TYPE_SESSION_CREATE_INFO};
    sessInfo.next = &binding;
    sessInfo.systemId = systemId;
    XrSession session = XR_NULL_HANDLE;
    r = xrCreateSession(instance, &sessInfo, &session);
    if (XR_FAILED(r)) {
        LOGE("xrCreateSession failed: %d", r);
        xrDestroyInstance(instance);
        g_vm->DetachCurrentThread();
        return;
    }

    // Request 90 Hz display refresh rate on Quest 3 if supported
    if (hasRefreshRate) {
        PFN_xrRequestDisplayRefreshRateFB pfnReqRate = nullptr;
        xrGetInstanceProcAddr(instance, "xrRequestDisplayRefreshRateFB",
                              reinterpret_cast<PFN_xrVoidFunction*>(&pfnReqRate));
        if (pfnReqRate) {
            XrResult rr = pfnReqRate(session, 90.0f);
            LOGI("Requested 90 Hz display refresh rate -> %d", rr);
        }
    }

    // Create STAGE reference space (fallback LOCAL)
    XrSpace appSpace = XR_NULL_HANDLE;
    XrReferenceSpaceCreateInfo spaceInfo{XR_TYPE_REFERENCE_SPACE_CREATE_INFO};
    spaceInfo.referenceSpaceType = XR_REFERENCE_SPACE_TYPE_STAGE;
    spaceInfo.poseInReferenceSpace = {{0, 0, 0, 1}, {0, 0, 0}};
    if (XR_FAILED(xrCreateReferenceSpace(session, &spaceInfo, &appSpace))) {
        spaceInfo.referenceSpaceType = XR_REFERENCE_SPACE_TYPE_LOCAL;
        xrCreateReferenceSpace(session, &spaceInfo, &appSpace);
        LOGI("Using LOCAL reference space");
    } else {
        LOGI("Using STAGE reference space");
    }

    // 3. Setup Quest Touch controller ActionSet (aim ray + trigger + grip + thumbstick + B/Y recenter)
    XrPath handPaths[2]{};
    xrStringToPath(instance, "/user/hand/left", &handPaths[0]);
    xrStringToPath(instance, "/user/hand/right", &handPaths[1]);

    XrActionSetCreateInfo asInfo{XR_TYPE_ACTION_SET_CREATE_INFO};
    std::strcpy(asInfo.actionSetName, "schorl_input");
    std::strcpy(asInfo.localizedActionSetName, "Schorl Input");
    XrActionSet actionSet = XR_NULL_HANDLE;
    xrCreateActionSet(instance, &asInfo, &actionSet);

    auto makeAction = [&](const char* name, XrActionType type) -> XrAction {
        XrActionCreateInfo ai{XR_TYPE_ACTION_CREATE_INFO};
        std::strcpy(ai.actionName, name);
        std::strcpy(ai.localizedActionName, name);
        ai.actionType = type;
        ai.countSubactionPaths = 2;
        ai.subactionPaths = handPaths;
        XrAction act = XR_NULL_HANDLE;
        xrCreateAction(actionSet, &ai, &act);
        return act;
    };

    XrAction actAim       = makeAction("aim_pose", XR_ACTION_TYPE_POSE_INPUT);
    XrAction actTrigger   = makeAction("trigger", XR_ACTION_TYPE_FLOAT_INPUT);
    XrAction actGrip      = makeAction("grip", XR_ACTION_TYPE_FLOAT_INPUT);
    XrAction actStick     = makeAction("stick", XR_ACTION_TYPE_VECTOR2F_INPUT);
    XrAction actPrimary   = makeAction("primary_btn", XR_ACTION_TYPE_BOOLEAN_INPUT);
    XrAction actSecondary = makeAction("secondary_btn", XR_ACTION_TYPE_BOOLEAN_INPUT);

    auto toPath = [&](const char* s) -> XrPath {
        XrPath p = XR_NULL_PATH;
        xrStringToPath(instance, s, &p);
        return p;
    };

    std::vector<XrActionSuggestedBinding> touchBindings = {
        {actAim,       toPath("/user/hand/left/input/aim/pose")},
        {actAim,       toPath("/user/hand/right/input/aim/pose")},
        {actTrigger,   toPath("/user/hand/left/input/trigger/value")},
        {actTrigger,   toPath("/user/hand/right/input/trigger/value")},
        {actGrip,      toPath("/user/hand/left/input/squeeze/value")},
        {actGrip,      toPath("/user/hand/right/input/squeeze/value")},
        {actStick,     toPath("/user/hand/left/input/thumbstick")},
        {actStick,     toPath("/user/hand/right/input/thumbstick")},
        {actPrimary,   toPath("/user/hand/left/input/x/click")},
        {actPrimary,   toPath("/user/hand/right/input/a/click")},
        {actSecondary, toPath("/user/hand/left/input/y/click")},
        {actSecondary, toPath("/user/hand/right/input/b/click")},
    };
    XrInteractionProfileSuggestedBinding suggest{XR_TYPE_INTERACTION_PROFILE_SUGGESTED_BINDING};
    suggest.interactionProfile = toPath("/interaction_profiles/oculus/touch_controller");
    suggest.suggestedBindings = touchBindings.data();
    suggest.countSuggestedBindings = static_cast<uint32_t>(touchBindings.size());
    xrSuggestInteractionProfileBindings(instance, &suggest);

    XrSessionActionSetsAttachInfo attachInfo{XR_TYPE_SESSION_ACTION_SETS_ATTACH_INFO};
    attachInfo.countActionSets = 1;
    attachInfo.actionSets = &actionSet;
    xrAttachSessionActionSets(session, &attachInfo);

    XrSpace aimSpaces[2]{};
    for (int h = 0; h < 2; ++h) {
        XrActionSpaceCreateInfo sp{XR_TYPE_ACTION_SPACE_CREATE_INFO};
        sp.action = actAim;
        sp.subactionPath = handPaths[h];
        sp.poseInActionSpace = {{0, 0, 0, 1}, {0, 0, 0}};
        xrCreateActionSpace(session, &sp, &aimSpaces[h]);
    }

    // 4. Create stereo OpenXR swapchains
    uint32_t viewCount = 0;
    xrEnumerateViewConfigurationViews(instance, systemId, XR_VIEW_CONFIGURATION_TYPE_PRIMARY_STEREO, 0, &viewCount, nullptr);
    std::vector<XrViewConfigurationView> viewConfigs(viewCount, {XR_TYPE_VIEW_CONFIGURATION_VIEW});
    xrEnumerateViewConfigurationViews(instance, systemId, XR_VIEW_CONFIGURATION_TYPE_PRIMARY_STEREO, viewCount, &viewCount, viewConfigs.data());

    uint32_t fmtCount = 0;
    xrEnumerateSwapchainFormats(session, 0, &fmtCount, nullptr);
    std::vector<int64_t> formats(fmtCount);
    xrEnumerateSwapchainFormats(session, fmtCount, &fmtCount, formats.data());
    int64_t chosenFmt = formats.empty() ? GL_SRGB8_ALPHA8 : formats[0];
    for (int64_t f : formats) {
        if (f == GL_SRGB8_ALPHA8) { chosenFmt = GL_SRGB8_ALPHA8; break; }
    }
    const bool swapchainIsSrgb = (chosenFmt == GL_SRGB8_ALPHA8);
    LOGI("Swapchain format=0x%llx (sRGB=%d), views=%u", (unsigned long long)chosenFmt, swapchainIsSrgb ? 1 : 0, viewCount);

    const float renderScale = std::clamp(g_renderScale.load(), 0.75f, 1.50f);
    std::vector<SwapchainEye> eyes(viewCount);
    for (uint32_t i = 0; i < viewCount; ++i) {
        const uint32_t recW = viewConfigs[i].recommendedImageRectWidth;
        const uint32_t recH = viewConfigs[i].recommendedImageRectHeight;
        const uint32_t scaledW = std::min(
            viewConfigs[i].maxImageRectWidth,
            std::max<uint32_t>(64, (static_cast<uint32_t>(recW * renderScale) + 15u) & ~15u)
        );
        const uint32_t scaledH = std::min(
            viewConfigs[i].maxImageRectHeight,
            std::max<uint32_t>(64, (static_cast<uint32_t>(recH * renderScale) + 15u) & ~15u)
        );
        eyes[i].width = static_cast<int32_t>(scaledW);
        eyes[i].height = static_cast<int32_t>(scaledH);
        XrSwapchainCreateInfo sci{XR_TYPE_SWAPCHAIN_CREATE_INFO};
        sci.usageFlags = XR_SWAPCHAIN_USAGE_COLOR_ATTACHMENT_BIT | XR_SWAPCHAIN_USAGE_SAMPLED_BIT;
        sci.format = chosenFmt;
        sci.sampleCount = 1;
        sci.width = static_cast<uint32_t>(eyes[i].width);
        sci.height = static_cast<uint32_t>(eyes[i].height);
        sci.faceCount = 1;
        sci.arraySize = 1;
        sci.mipCount = 1;
        xrCreateSwapchain(session, &sci, &eyes[i].handle);

        uint32_t imgCount = 0;
        xrEnumerateSwapchainImages(eyes[i].handle, 0, &imgCount, nullptr);
        eyes[i].images.resize(imgCount, {XR_TYPE_SWAPCHAIN_IMAGE_OPENGL_ES_KHR});
        xrEnumerateSwapchainImages(eyes[i].handle, imgCount, &imgCount,
                                   reinterpret_cast<XrSwapchainImageBaseHeader*>(eyes[i].images.data()));
        eyes[i].fbos.resize(imgCount);
        glGenFramebuffers(static_cast<GLsizei>(imgCount), eyes[i].fbos.data());
        for (uint32_t k = 0; k < imgCount; ++k) {
            glBindFramebuffer(GL_FRAMEBUFFER, eyes[i].fbos[k]);
            glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, eyes[i].images[k].image, 0);
        }
        glBindFramebuffer(GL_FRAMEBUFFER, 0);
        LOGI("Eye %u swapchain: %dx%d (rec %ux%u, scale=%.2f, %u images)",
             i, eyes[i].width, eyes[i].height, recW, recH, renderScale, imgCount);
    }

    // 5. Setup GL objects: VAO, external OES texture, normalized mipmapped 2D atlas, blit & world shaders
    GLuint emptyVao = 0;
    glGenVertexArrays(1, &emptyVao);

    GLuint oesTex = 0;
    glGenTextures(1, &oesTex);
    glBindTexture(GL_TEXTURE_EXTERNAL_OES, oesTex);
    glTexParameteri(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
    glTexParameteri(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
    glTexParameteri(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
    glTexParameteri(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
    glBindTexture(GL_TEXTURE_EXTERNAL_OES, 0);

    float maxAniso = 1.0f;
    if (hasGlExtension("GL_EXT_texture_filter_anisotropic")) {
        glGetFloatv(GL_MAX_TEXTURE_MAX_ANISOTROPY_EXT, &maxAniso);
        LOGI("GL_EXT_texture_filter_anisotropic supported: maxAniso=%.1fx", maxAniso);
    } else {
        LOGW("GL_EXT_texture_filter_anisotropic not advertised by GLES driver");
    }

    GLuint atlasTex = 0;
    GLuint atlasFbo = 0;
    glGenTextures(1, &atlasTex);
    glGenFramebuffers(1, &atlasFbo);
    int curAtlasW = 3840, curAtlasH = 2160;
    bool atlasIsSrgb = allocateAtlasTexture(atlasTex, atlasFbo, curAtlasW, curAtlasH, swapchainIsSrgb, maxAniso);

    std::string blitLog;
    GLuint blitProg = linkProgram(kFullscreenVertSrc, kAtlasBlitFragSrc, blitLog);
    if (!blitProg) LOGE("Blit shader failed: %s", blitLog.c_str());
    GLint blitU_oes = glGetUniformLocation(blitProg, "u_oes");
    GLint blitU_stMat = glGetUniformLocation(blitProg, "u_stMatrix");
    GLint blitU_decodeSrgb = glGetUniformLocation(blitProg, "u_decodeSrgb");

    std::string worldLog;
    GLuint worldProg = linkProgram(kFullscreenVertSrc, kFallbackWorldFragSrc, worldLog);
    if (!worldProg) LOGE("Fallback world shader failed: %s", worldLog.c_str());
    WorldUniforms wu = resolveWorldUniforms(worldProg, "fallback");
    int activeShaderId = 0;

    // Hand the OES texture ID to Kotlin so SurfaceTexture + MediaCodec can bind to it
    env->CallVoidMethod(g_activity, midOesReady, static_cast<jint>(oesTex));
    jfloatArray stMatArray = env->NewFloatArray(16);

    // 6. Main OpenXR 90/120 Hz loop
    XrSessionState sessionState = XR_SESSION_STATE_UNKNOWN;
    bool sessionRunning = false;
    auto tStart = std::chrono::steady_clock::now();
    auto tTelemetry = tStart;
    int presentedFrames = 0;
    double accumFrameMs = 0.0;
    uint64_t atlasBlitCount = 0;
    int diagLogCountdown = 3;
    bool diagReadEyeCenter = false;
    float lastHeadPos[3] = {0, 0, 0};
    float lastHeadFwd[3] = {0, 0, -1};
    auto tLastCtrl = tStart;
    auto tLastHeadPose = tStart - std::chrono::seconds(5);
    bool handHasPrevPos[2] = {false, false};
    bool handHasPrevOri[2] = {false, false};
    float handPrevPos[2][3] = {{0, 0, 0}, {0, 0, 0}};
    float handPrevDir[2][3] = {{0, 0, -1}, {0, 0, -1}};
    float handPrevQuat[2][4] = {{0, 0, 0, 1}, {0, 0, 0, 1}};
    float handLastValidPos[2][3] = {{0, 0, 0}, {0, 0, 0}};
    float handLastValidDir[2][3] = {{0, 0, -1}, {0, 0, -1}};
    float handLastValidQuat[2][4] = {{0, 0, 0, 1}, {0, 0, 0, 1}};
    int handPrevButtons[2] = {0, 0};
    std::chrono::steady_clock::time_point handLastActive[2] = {
        tStart - std::chrono::seconds(10),
        tStart - std::chrono::seconds(10)
    };

    bool userPresent = !supportsPresence;
    bool streaming = false;
    auto updateAvailability = [&]() {
        const bool visible = sessionState == XR_SESSION_STATE_FOCUSED
            || (supportsPresence && sessionState == XR_SESSION_STATE_VISIBLE);
        const bool available = g_running.load() && sessionRunning && visible && userPresent;
        if (streaming != available) {
            streaming = available;
            env->CallVoidMethod(g_activity, midXrAvailability, available ? JNI_TRUE : JNI_FALSE);
        }
    };

    while (g_running.load()) {
        // Poll OpenXR lifecycle events
        XrEventDataBuffer ev{XR_TYPE_EVENT_DATA_BUFFER};
        while (xrPollEvent(instance, &ev) == XR_SUCCESS) {
            if (ev.type == XR_TYPE_EVENT_DATA_SESSION_STATE_CHANGED) {
                auto* sc = reinterpret_cast<XrEventDataSessionStateChanged*>(&ev);
                if (sc->session != session) {
                    ev = {XR_TYPE_EVENT_DATA_BUFFER};
                    continue;
                }
                sessionState = sc->state;
                LOGI("OpenXR session state -> %d", sessionState);
                if (sessionState == XR_SESSION_STATE_READY) {
                    XrSessionBeginInfo bi{XR_TYPE_SESSION_BEGIN_INFO};
                    bi.primaryViewConfigurationType = XR_VIEW_CONFIGURATION_TYPE_PRIMARY_STEREO;
                    if (XR_SUCCEEDED(xrBeginSession(session, &bi))) {
                        sessionRunning = true;
                    }
                } else if (sessionState == XR_SESSION_STATE_STOPPING) {
                    sessionRunning = false;
                    userPresent = !supportsPresence;
                    xrEndSession(session);
                } else if (sessionState == XR_SESSION_STATE_EXITING || sessionState == XR_SESSION_STATE_LOSS_PENDING) {
                    g_running.store(false);
                }
            } else if (supportsPresence && ev.type == XR_TYPE_EVENT_DATA_USER_PRESENCE_CHANGED_EXT) {
                const auto* presence = reinterpret_cast<const XrEventDataUserPresenceChangedEXT*>(&ev);
                if (presence->session == session) {
                    userPresent = presence->isUserPresent == XR_TRUE;
                }
            }
            updateAvailability();
            ev = {XR_TYPE_EVENT_DATA_BUFFER};
        }

        if (!sessionRunning) {
            std::this_thread::sleep_for(std::chrono::milliseconds(16));
            continue;
        }

        // Check for live-pushed 3D world shader hot-reload
        bool hasNewShader = false;
        int nextShaderId = 0;
        std::string nextShaderSrc;
        {
            std::lock_guard<std::mutex> lk(g_shared.mutex);
            if (g_shared.hasPendingShader) {
                hasNewShader = true;
                nextShaderId = g_shared.pendingShaderId;
                nextShaderSrc = std::move(g_shared.pendingShaderSrc);
                g_shared.hasPendingShader = false;
            }
            if (g_shared.videoSizeDirty) {
                curAtlasW = std::max(16, g_shared.videoWidth);
                curAtlasH = std::max(16, g_shared.videoHeight);
                g_shared.videoSizeDirty = false;
                atlasIsSrgb = allocateAtlasTexture(atlasTex, atlasFbo, curAtlasW, curAtlasH, swapchainIsSrgb, maxAniso);
            }
        }
        if (hasNewShader) {
            std::string compileLog;
            GLuint nextProg = linkProgram(kFullscreenVertSrc, nextShaderSrc.c_str(), compileLog);
            if (nextProg != 0) {
                if (worldProg) glDeleteProgram(worldProg);
                worldProg = nextProg;
                wu = resolveWorldUniforms(worldProg, "host");
                activeShaderId = nextShaderId;
                jstring jlog = env->NewStringUTF(compileLog.c_str());
                env->CallVoidMethod(g_activity, midShaderStatus, nextShaderId, JNI_TRUE, jlog);
                env->DeleteLocalRef(jlog);
            } else {
                jstring jlog = env->NewStringUTF(compileLog.c_str());
                env->CallVoidMethod(g_activity, midShaderStatus, nextShaderId, JNI_FALSE, jlog);
                env->DeleteLocalRef(jlog);
            }
        }

        XrFrameWaitInfo waitInfo{XR_TYPE_FRAME_WAIT_INFO};
        XrFrameState frameState{XR_TYPE_FRAME_STATE};
        if (XR_FAILED(xrWaitFrame(session, &waitInfo, &frameState))) {
            continue;
        }

        auto tFrameBegin = std::chrono::steady_clock::now();

        XrFrameBeginInfo beginInfo{XR_TYPE_FRAME_BEGIN_INFO};
        xrBeginFrame(session, &beginInfo);

        // Sync controllers & compute active pointer ray
        float ptrOrigin[3] = {0, 0, 0};
        float ptrDir[3] = {0, 0, -1};
        int ptrActive = 0;

        if (sessionState == XR_SESSION_STATE_FOCUSED) {
            XrActiveActionSet activeSet{actionSet, XR_NULL_PATH};
            XrActionsSyncInfo syncInfo{XR_TYPE_ACTIONS_SYNC_INFO};
            syncInfo.countActiveActionSets = 1;
            syncInfo.activeActionSets = &activeSet;
            if (XR_SUCCEEDED(xrSyncActions(session, &syncInfo))) {
                auto nowCtrl = std::chrono::steady_clock::now();
                const bool intervalReady =
                    std::chrono::duration<double, std::milli>(nowCtrl - tLastCtrl).count() >= 14.0;
                // Prefer right hand (1), fallback left (0). Auto-hide laser after 2.5s idle on desk.
                for (int h = 1; h >= 0; --h) {
                    XrActionStateGetInfo gi{XR_TYPE_ACTION_STATE_GET_INFO};
                    gi.subactionPath = handPaths[h];
                    XrActionStateFloat stTrig{XR_TYPE_ACTION_STATE_FLOAT};
                    gi.action = actTrigger;
                    xrGetActionStateFloat(session, &gi, &stTrig);

                    XrActionStateFloat stGrip{XR_TYPE_ACTION_STATE_FLOAT};
                    gi.action = actGrip;
                    xrGetActionStateFloat(session, &gi, &stGrip);

                    XrActionStateVector2f stStick{XR_TYPE_ACTION_STATE_VECTOR2F};
                    gi.action = actStick;
                    xrGetActionStateVector2f(session, &gi, &stStick);

                    XrActionStateBoolean stPri{XR_TYPE_ACTION_STATE_BOOLEAN};
                    gi.action = actPrimary;
                    xrGetActionStateBoolean(session, &gi, &stPri);

                    XrActionStateBoolean stSec{XR_TYPE_ACTION_STATE_BOOLEAN};
                    gi.action = actSecondary;
                    xrGetActionStateBoolean(session, &gi, &stSec);

                    int buttons = 0;
                    if (stTrig.isActive && stTrig.currentState > 0.55f) buttons |= 1;
                    if (stGrip.isActive && stGrip.currentState > 0.55f) buttons |= 2;
                    if (stPri.isActive && stPri.currentState) buttons |= 4;
                    if (stSec.isActive && stSec.currentState) buttons |= 8;

                    float sx = (stStick.isActive && std::isfinite(stStick.currentState.x)) ? stStick.currentState.x : 0.0f;
                    float sy = (stStick.isActive && std::isfinite(stStick.currentState.y)) ? stStick.currentState.y : 0.0f;

                    const bool buttonsChanged = (buttons != handPrevButtons[h]);
                    const bool wasGripping = (handPrevButtons[h] & 2) != 0;
                    handPrevButtons[h] = buttons;

                    // Per Khronos OpenXR 1.1 xrLocateSpace / XrSpaceLocationFlagBits:
                    // never read pose.position unless POSITION_VALID_BIT is set, and never
                    // read pose.orientation unless ORIENTATION_VALID_BIT is set; track
                    // active sensor tracking via POSITION_TRACKED_BIT / ORIENTATION_TRACKED_BIT.
                    XrSpaceLocation loc{XR_TYPE_SPACE_LOCATION};
                    const bool located = XR_SUCCEEDED(
                        xrLocateSpace(aimSpaces[h], appSpace, frameState.predictedDisplayTime, &loc)
                    );
                    const XrSpaceLocationFlags locFlags = located ? loc.locationFlags : 0;
                    const bool rawPosValid = (locFlags & XR_SPACE_LOCATION_POSITION_VALID_BIT) != 0;
                    const bool rawPosTracked = rawPosValid && ((locFlags & XR_SPACE_LOCATION_POSITION_TRACKED_BIT) != 0);
                    const bool rawOriValid = (locFlags & XR_SPACE_LOCATION_ORIENTATION_VALID_BIT) != 0;
                    const bool rawOriTracked = rawOriValid && ((locFlags & XR_SPACE_LOCATION_ORIENTATION_TRACKED_BIT) != 0);

                    bool safePosValid = false;
                    if (rawPosValid &&
                        std::isfinite(loc.pose.position.x) &&
                        std::isfinite(loc.pose.position.y) &&
                        std::isfinite(loc.pose.position.z)) {
                        handLastValidPos[h][0] = loc.pose.position.x;
                        handLastValidPos[h][1] = loc.pose.position.y;
                        handLastValidPos[h][2] = loc.pose.position.z;
                        safePosValid = true;
                    }

                    bool safeOriValid = false;
                    if (rawOriValid &&
                        std::isfinite(loc.pose.orientation.x) &&
                        std::isfinite(loc.pose.orientation.y) &&
                        std::isfinite(loc.pose.orientation.z) &&
                        std::isfinite(loc.pose.orientation.w)) {
                        const float qx = loc.pose.orientation.x;
                        const float qy = loc.pose.orientation.y;
                        const float qz = loc.pose.orientation.z;
                        const float qw = loc.pose.orientation.w;
                        const float qLenSq = qx * qx + qy * qy + qz * qz + qw * qw;
                        if (qLenSq >= 0.5f && qLenSq <= 1.5f) {
                            const float invLen = 1.0f / std::sqrt(qLenSq);
                            const XrQuaternionf unitQ{qx * invLen, qy * invLen, qz * invLen, qw * invLen};
                            float dx, dy, dz;
                            quat_forward_neg_z(unitQ, dx, dy, dz);
                            handLastValidQuat[h][0] = unitQ.x;
                            handLastValidQuat[h][1] = unitQ.y;
                            handLastValidQuat[h][2] = unitQ.z;
                            handLastValidQuat[h][3] = unitQ.w;
                            handLastValidDir[h][0] = dx;
                            handLastValidDir[h][1] = dy;
                            handLastValidDir[h][2] = dz;
                            safeOriValid = true;
                        }
                    }

                    const bool safePosTracked = safePosValid && rawPosTracked;
                    const bool safeOriTracked = safeOriValid && rawOriTracked;

                    // Bit 7 marks explicit OpenXR 1.1 location flags; bits 0..3 mirror XrSpaceLocationFlagBits.
                    int poseFlags = 0x80;
                    if (safeOriValid) poseFlags |= 0x01;
                    if (safePosValid) poseFlags |= 0x02;
                    if (safeOriTracked) poseFlags |= 0x04;
                    if (safePosTracked) poseFlags |= 0x08;

                    const float px = handLastValidPos[h][0];
                    const float py = handLastValidPos[h][1];
                    const float pz = handLastValidPos[h][2];
                    const float dx = handLastValidDir[h][0];
                    const float dy = handLastValidDir[h][1];
                    const float dz = handLastValidDir[h][2];
                    const float qx = handLastValidQuat[h][0];
                    const float qy = handLastValidQuat[h][1];
                    const float qz = handLastValidQuat[h][2];
                    const float qw = handLastValidQuat[h][3];

                    bool moved = false;
                    if (safePosTracked) {
                        if (handHasPrevPos[h]) {
                            const float dpx = px - handPrevPos[h][0];
                            const float dpy = py - handPrevPos[h][1];
                            const float dpz = pz - handPrevPos[h][2];
                            if (dpx * dpx + dpy * dpy + dpz * dpz > 0.000016f) moved = true;
                        } else {
                            handHasPrevPos[h] = true;
                            handPrevPos[h][0] = px;
                            handPrevPos[h][1] = py;
                            handPrevPos[h][2] = pz;
                        }
                    }
                    if (safeOriTracked) {
                        if (handHasPrevOri[h]) {
                            const float dirDot = dx * handPrevDir[h][0] + dy * handPrevDir[h][1] + dz * handPrevDir[h][2];
                            const float quatDot = std::fabs(
                                qx * handPrevQuat[h][0] +
                                qy * handPrevQuat[h][1] +
                                qz * handPrevQuat[h][2] +
                                qw * handPrevQuat[h][3]
                            );
                            if (dirDot < 0.9994f || quatDot < 0.9997f) moved = true;
                        } else {
                            handHasPrevOri[h] = true;
                            handPrevDir[h][0] = dx;
                            handPrevDir[h][1] = dy;
                            handPrevDir[h][2] = dz;
                            handPrevQuat[h][0] = qx;
                            handPrevQuat[h][1] = qy;
                            handPrevQuat[h][2] = qz;
                            handPrevQuat[h][3] = qw;
                        }
                    }
                    if (moved || buttons != 0 || buttonsChanged || std::fabs(sx) > 0.15f || std::fabs(sy) > 0.15f) {
                        handLastActive[h] = nowCtrl;
                        if (safePosTracked) {
                            handPrevPos[h][0] = px;
                            handPrevPos[h][1] = py;
                            handPrevPos[h][2] = pz;
                        }
                        if (safeOriTracked) {
                            handPrevDir[h][0] = dx;
                            handPrevDir[h][1] = dy;
                            handPrevDir[h][2] = dz;
                            handPrevQuat[h][0] = qx;
                            handPrevQuat[h][1] = qy;
                            handPrevQuat[h][2] = qz;
                            handPrevQuat[h][3] = qw;
                        }
                    }

                    const double idleSec = std::chrono::duration<double>(nowCtrl - handLastActive[h]).count();
                    const bool activeHand = (idleSec < 2.5);
                    if (activeHand && !ptrActive && safePosTracked && safeOriTracked) {
                        ptrOrigin[0] = px;
                        ptrOrigin[1] = py;
                        ptrOrigin[2] = pz;
                        ptrDir[0] = dx; ptrDir[1] = dy; ptrDir[2] = dz;
                        ptrActive = 1;
                    }

                    if ((buttonsChanged || intervalReady) && (activeHand || buttonsChanged || wasGripping)) {
                        env->CallVoidMethod(
                            g_activity, midController,
                            h, buttons, poseFlags,
                            px, py, pz,
                            dx, dy, dz,
                            sx, sy,
                            qx, qy, qz, qw
                        );
                    }
                }
                if (intervalReady) tLastCtrl = nowCtrl;
            }
        }

        // Blit newly decoded H.264 2D atlas frame into mipmapped GL_TEXTURE_2D ONLY on update!
        if (env->CallBooleanMethod(g_activity, midPollSt, stMatArray) == JNI_TRUE) {
            float stMat[16];
            env->GetFloatArrayRegion(stMatArray, 0, 16, stMat);
            glBindFramebuffer(GL_FRAMEBUFFER, atlasFbo);
            glViewport(0, 0, curAtlasW, curAtlasH);
            glDisable(GL_DEPTH_TEST);
            glDisable(GL_BLEND);
            glUseProgram(blitProg);
            glActiveTexture(GL_TEXTURE0);
            glBindTexture(GL_TEXTURE_EXTERNAL_OES, oesTex);
            glUniform1i(blitU_oes, 0);
            glUniformMatrix4fv(blitU_stMat, 1, GL_FALSE, stMat);
            glUniform1i(blitU_decodeSrgb, (swapchainIsSrgb && atlasIsSrgb) ? 1 : 0);
            glBindVertexArray(emptyVao);
            glDrawArrays(GL_TRIANGLES, 0, 3);
            glBindTexture(GL_TEXTURE_EXTERNAL_OES, 0);
            glBindFramebuffer(GL_FRAMEBUFFER, 0);

            glBindTexture(GL_TEXTURE_2D, atlasTex);
            glGenerateMipmap(GL_TEXTURE_2D);
            glBindTexture(GL_TEXTURE_2D, 0);
            atlasBlitCount++;
            if (atlasBlitCount <= 3) {
                uint8_t apx0[4] = {0, 0, 0, 0};
                uint8_t apx1[4] = {0, 0, 0, 0};
                glBindFramebuffer(GL_FRAMEBUFFER, atlasFbo);
                glReadPixels(120, 120, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, apx0);
                glReadPixels(curAtlasW / 2 + 120, 120, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, apx1);
                glBindFramebuffer(GL_FRAMEBUFFER, 0);
                GLenum blitErr = glGetError();
                LOGI("Atlas blit #%llu (%dx%d, glErr=0x%x) slot0=(%u,%u,%u) slot1=(%u,%u,%u)",
                     static_cast<unsigned long long>(atlasBlitCount), curAtlasW, curAtlasH,
                     static_cast<unsigned>(blitErr),
                     apx0[0], apx0[1], apx0[2], apx1[0], apx1[1], apx1[2]);
            }
        }

        std::vector<XrCompositionLayerProjectionView> projViews;
        XrCompositionLayerProjection layer{XR_TYPE_COMPOSITION_LAYER_PROJECTION};
        const XrCompositionLayerBaseHeader* layers[1] = {
            reinterpret_cast<const XrCompositionLayerBaseHeader*>(&layer)
        };
        uint32_t layerCount = 0;

        if (frameState.shouldRender && worldProg != 0) {
            XrViewLocateInfo locateInfo{XR_TYPE_VIEW_LOCATE_INFO};
            locateInfo.viewConfigurationType = XR_VIEW_CONFIGURATION_TYPE_PRIMARY_STEREO;
            locateInfo.displayTime = frameState.predictedDisplayTime;
            locateInfo.space = appSpace;

            XrViewState viewState{XR_TYPE_VIEW_STATE};
            std::vector<XrView> views(viewCount, {XR_TYPE_VIEW});
            uint32_t locatedCount = 0;
            if (XR_SUCCEEDED(xrLocateViews(session, &locateInfo, &viewState, viewCount, &locatedCount, views.data())) &&
                (viewState.viewStateFlags & XR_VIEW_STATE_ORIENTATION_VALID_BIT) &&
                (viewState.viewStateFlags & XR_VIEW_STATE_POSITION_VALID_BIT)) {

                // Periodically push head center pose (~10 Hz) ONLY while FOCUSED
                // so desk-resting/pre-mount frames never lock panels away from the user.
                auto nowHead = std::chrono::steady_clock::now();
                if (locatedCount >= 1) {
                    float hx = views[0].pose.position.x;
                    float hy = views[0].pose.position.y;
                    float hz = views[0].pose.position.z;
                    if (locatedCount >= 2) {
                        hx = 0.5f * (hx + views[1].pose.position.x);
                        hy = 0.5f * (hy + views[1].pose.position.y);
                        hz = 0.5f * (hz + views[1].pose.position.z);
                    }
                    lastHeadPos[0] = hx; lastHeadPos[1] = hy; lastHeadPos[2] = hz;
                    quat_forward_neg_z(views[0].pose.orientation,
                                       lastHeadFwd[0], lastHeadFwd[1], lastHeadFwd[2]);
                    if (sessionState == XR_SESSION_STATE_FOCUSED &&
                        std::chrono::duration<double, std::milli>(nowHead - tLastHeadPose).count() >= 100.0) {
                        tLastHeadPose = nowHead;
                        env->CallVoidMethod(
                            g_activity, midHeadPose,
                            hx, hy, hz,
                            views[0].pose.orientation.x,
                            views[0].pose.orientation.y,
                            views[0].pose.orientation.z,
                            views[0].pose.orientation.w
                        );
                    }
                }

                // Snapshot current 3D window layout & host cursor
                int winCount = 0;
                float winInvModels[MAX_WINDOWS * 16];
                float winSizes[MAX_WINDOWS * 4];
                float winUvs[MAX_WINDOWS * 4];
                int curWinId = 0;
                float curU = 0.5f, curV = 0.5f;
                int curFlags = 0;
                {
                    std::lock_guard<std::mutex> lk(g_shared.mutex);
                    winCount = std::min(g_shared.windowCount, MAX_WINDOWS);
                    for (int i = 0; i < winCount; ++i) {
                        std::memcpy(&winInvModels[i * 16], g_shared.windows[i].invModel, sizeof(float) * 16);
                        std::memcpy(&winSizes[i * 4], g_shared.windows[i].sizeAndFlags, sizeof(float) * 4);
                        std::memcpy(&winUvs[i * 4], g_shared.windows[i].uvRect, sizeof(float) * 4);
                    }
                    curWinId = g_shared.hostCursorWinId;
                    curU = g_shared.hostCursorU;
                    curV = g_shared.hostCursorV;
                    curFlags = g_shared.hostCursorFlags;
                }

                const float elapsedSec = std::chrono::duration<float>(
                    std::chrono::steady_clock::now() - tStart).count();

                projViews.resize(locatedCount, {XR_TYPE_COMPOSITION_LAYER_PROJECTION_VIEW});

                glUseProgram(worldProg);
                glDisable(GL_DEPTH_TEST);
                glDisable(GL_BLEND);
                glActiveTexture(GL_TEXTURE0);
                glBindTexture(GL_TEXTURE_2D, atlasTex);
                if (wu.atlas >= 0) glUniform1i(wu.atlas, 0);
                if (wu.time >= 0) glUniform1f(wu.time, elapsedSec);
                if (wu.windowCount >= 0) glUniform1i(wu.windowCount, winCount);
                if (winCount > 0) {
                    if (wu.winInvModel >= 0) glUniformMatrix4fv(wu.winInvModel, winCount, GL_FALSE, winInvModels);
                    if (wu.winSize >= 0) glUniform4fv(wu.winSize, winCount, winSizes);
                    if (wu.winUvRect >= 0) glUniform4fv(wu.winUvRect, winCount, winUvs);
                }
                if (wu.pointerOrigin >= 0) glUniform3fv(wu.pointerOrigin, 1, ptrOrigin);
                if (wu.pointerDir >= 0) glUniform3fv(wu.pointerDir, 1, ptrDir);
                if (wu.pointerActive >= 0) glUniform1i(wu.pointerActive, ptrActive);
                if (wu.hostCursor >= 0) {
                    glUniform4f(wu.hostCursor, curU, curV, static_cast<float>(curWinId), static_cast<float>(curFlags));
                }
                glBindVertexArray(emptyVao);

                for (uint32_t i = 0; i < locatedCount; ++i) {
                    uint32_t imgIdx = 0;
                    XrSwapchainImageAcquireInfo acq{XR_TYPE_SWAPCHAIN_IMAGE_ACQUIRE_INFO};
                    if (XR_FAILED(xrAcquireSwapchainImage(eyes[i].handle, &acq, &imgIdx))) continue;

                    XrSwapchainImageWaitInfo waitImg{XR_TYPE_SWAPCHAIN_IMAGE_WAIT_INFO};
                    waitImg.timeout = XR_INFINITE_DURATION;
                    xrWaitSwapchainImage(eyes[i].handle, &waitImg);

                    float proj[16], view[16], vp[16], invVp[16];
                    mat4_projection_fov(views[i].fov, 0.05f, 150.0f, proj);
                    mat4_inv_pose(
                        views[i].pose.position.x, views[i].pose.position.y, views[i].pose.position.z,
                        views[i].pose.orientation.x, views[i].pose.orientation.y,
                        views[i].pose.orientation.z, views[i].pose.orientation.w,
                        view
                    );
                    mat4_mul(proj, view, vp);
                    mat4_inverse(vp, invVp);

                    glBindFramebuffer(GL_FRAMEBUFFER, eyes[i].fbos[imgIdx]);
                    glViewport(0, 0, eyes[i].width, eyes[i].height);
                    if (wu.invViewProj >= 0) glUniformMatrix4fv(wu.invViewProj, 1, GL_FALSE, invVp);
                    if (wu.eyePos >= 0) {
                        glUniform3f(wu.eyePos, views[i].pose.position.x, views[i].pose.position.y, views[i].pose.position.z);
                    }
                    if (wu.eye >= 0) glUniform1i(wu.eye, static_cast<int>(i));
                    if (wu.resolution >= 0) glUniform2f(wu.resolution, static_cast<float>(eyes[i].width), static_cast<float>(eyes[i].height));

                    glDrawArrays(GL_TRIANGLES, 0, 3);
                    if (i == 0 && diagReadEyeCenter) {
                        uint8_t px[4] = {0, 0, 0, 0};
                        glReadPixels(eyes[i].width / 2, eyes[i].height / 2, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, px);
                        // Also sample 4px down-right from center (right on top of cursor body when cursor=(0.5,0.5))
                        uint8_t pxCur[4] = {0, 0, 0, 0};
                        glReadPixels(eyes[i].width / 2 + 4, eyes[i].height / 2 - 8, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, pxCur);
                        LOGI("Eye0 center RGBA=(%u,%u,%u,%u) nearCur RGBA=(%u,%u,%u,%u)",
                             px[0], px[1], px[2], px[3], pxCur[0], pxCur[1], pxCur[2], pxCur[3]);
                        diagReadEyeCenter = false;
                    }
                    glBindFramebuffer(GL_FRAMEBUFFER, 0);

                    XrSwapchainImageReleaseInfo rel{XR_TYPE_SWAPCHAIN_IMAGE_RELEASE_INFO};
                    xrReleaseSwapchainImage(eyes[i].handle, &rel);

                    projViews[i].pose = views[i].pose;
                    projViews[i].fov = views[i].fov;
                    projViews[i].subImage.swapchain = eyes[i].handle;
                    projViews[i].subImage.imageRect.offset = {0, 0};
                    projViews[i].subImage.imageRect.extent = {eyes[i].width, eyes[i].height};
                    projViews[i].subImage.imageArrayIndex = 0;
                }

                layer.space = appSpace;
                layer.viewCount = locatedCount;
                layer.views = projViews.data();
                layerCount = 1;
            }
        }

        XrFrameEndInfo endInfo{XR_TYPE_FRAME_END_INFO};
        endInfo.displayTime = frameState.predictedDisplayTime;
        endInfo.environmentBlendMode = XR_ENVIRONMENT_BLEND_MODE_OPAQUE;
        endInfo.layerCount = layerCount;
        endInfo.layers = layers;
        xrEndFrame(session, &endInfo);

        auto tFrameEnd = std::chrono::steady_clock::now();
        if (layerCount > 0) {
            presentedFrames++;
            accumFrameMs += std::chrono::duration<double, std::milli>(tFrameEnd - tFrameBegin).count();
        }

        // Report real presented display FPS at 1 Hz
        double telDt = std::chrono::duration<double>(tFrameEnd - tTelemetry).count();
        if (telDt >= 1.0) {
            float dispFps = static_cast<float>(presentedFrames / telDt);
            float avgMs = presentedFrames > 0 ? static_cast<float>(accumFrameMs / presentedFrames) : 0.0f;
            env->CallVoidMethod(g_activity, midTelemetry, dispFps, avgMs, activeShaderId);
            if (diagLogCountdown > 0 && presentedFrames > 0) {
                diagLogCountdown--;
                diagReadEyeCenter = true;
                int wc = 0, cWin = 0, cFlg = 0;
                float w0p[3] = {0, 0, 0}, cU = 0, cV = 0;
                {
                    std::lock_guard<std::mutex> lk(g_shared.mutex);
                    wc = g_shared.windowCount;
                    if (wc > 0) {
                        std::memcpy(w0p, g_shared.windows[0].posDebug, sizeof(w0p));
                    }
                    cWin = g_shared.hostCursorWinId;
                    cU = g_shared.hostCursorU;
                    cV = g_shared.hostCursorV;
                    cFlg = g_shared.hostCursorFlags;
                }
                GLenum curErr = glGetError();
                LOGI("Render diag: fps=%.1f ms=%.2f state=%d winCount=%d atlasBlits=%llu glErr=0x%x head=(%.2f,%.2f,%.2f) fwd=(%.2f,%.2f,%.2f) win0=(%.2f,%.2f,%.2f) cursor=(w=%d,%.2f,%.2f,f=%d)",
                     dispFps, avgMs, static_cast<int>(sessionState), wc,
                     static_cast<unsigned long long>(atlasBlitCount), static_cast<unsigned>(curErr),
                     lastHeadPos[0], lastHeadPos[1], lastHeadPos[2],
                     lastHeadFwd[0], lastHeadFwd[1], lastHeadFwd[2],
                     w0p[0], w0p[1], w0p[2], cWin, cU, cV, cFlg);
            }
            presentedFrames = 0;
            accumFrameMs = 0.0;
            tTelemetry = tFrameEnd;
        }
    }

    // Cleanup
    env->DeleteLocalRef(stMatArray);
    if (worldProg) glDeleteProgram(worldProg);
    if (blitProg) glDeleteProgram(blitProg);
    glDeleteFramebuffers(1, &atlasFbo);
    glDeleteTextures(1, &atlasTex);
    glDeleteTextures(1, &oesTex);
    glDeleteVertexArrays(1, &emptyVao);
    for (auto& eye : eyes) {
        if (!eye.fbos.empty()) glDeleteFramebuffers(static_cast<GLsizei>(eye.fbos.size()), eye.fbos.data());
        if (eye.handle != XR_NULL_HANDLE) xrDestroySwapchain(eye.handle);
    }
    for (int h = 0; h < 2; ++h) {
        if (aimSpaces[h] != XR_NULL_HANDLE) xrDestroySpace(aimSpaces[h]);
    }
    if (actionSet != XR_NULL_HANDLE) xrDestroyActionSet(actionSet);
    if (appSpace != XR_NULL_HANDLE) xrDestroySpace(appSpace);
    xrDestroySession(session);
    xrDestroyInstance(instance);

    eglMakeCurrent(eglDisplay, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
    eglDestroySurface(eglDisplay, eglSurface);
    eglDestroyContext(eglDisplay, eglContext);
    eglTerminate(eglDisplay);
    updateAvailability();
    g_vm->DetachCurrentThread();
}

} // namespace

extern "C" {

JNIEXPORT jint JNICALL JNI_OnLoad(JavaVM* vm, void*) {
    g_vm = vm;
    return JNI_VERSION_1_6;
}

JNIEXPORT void JNICALL
Java_dev_minamorl_schorl_quest_MainActivity_nativeStart(JNIEnv* env, jobject, jobject activity, jfloat renderScale) {
    g_renderScale.store(renderScale);
    if (g_running.exchange(true)) return;
    if (g_activity) env->DeleteGlobalRef(g_activity);
    g_activity = env->NewGlobalRef(activity);
    g_renderThread = std::thread(renderLoop);
}

JNIEXPORT void JNICALL
Java_dev_minamorl_schorl_quest_MainActivity_nativeStop(JNIEnv* env, jobject) {
    if (!g_running.exchange(false)) return;
    if (g_renderThread.joinable()) g_renderThread.join();
    if (g_activity) {
        env->DeleteGlobalRef(g_activity);
        g_activity = nullptr;
    }
}

JNIEXPORT void JNICALL
Java_dev_minamorl_schorl_quest_MainActivity_nativeSetPaused(JNIEnv*, jobject, jboolean paused) {
    g_paused.store(paused == JNI_TRUE);
}

JNIEXPORT void JNICALL
Java_dev_minamorl_schorl_quest_MainActivity_nativeUpdateSceneLayout(
    JNIEnv* env, jobject, jint count, jfloatArray floatData, jintArray intData) {
    int n = std::clamp(static_cast<int>(count), 0, MAX_WINDOWS);
    std::vector<float> floats(static_cast<size_t>(n) * 13);
    std::vector<jint> ints(static_cast<size_t>(n) * 2);
    if (n > 0) {
        env->GetFloatArrayRegion(floatData, 0, n * 13, floats.data());
        env->GetIntArrayRegion(intData, 0, n * 2, ints.data());
    }
    std::lock_guard<std::mutex> lk(g_shared.mutex);
    int prevCount = g_shared.windowCount;
    g_shared.windowCount = n;
    for (int i = 0; i < n; ++i) {
        const float* f = &floats[static_cast<size_t>(i) * 13];
        g_shared.windows[i].posDebug[0] = f[0];
        g_shared.windows[i].posDebug[1] = f[1];
        g_shared.windows[i].posDebug[2] = f[2];
        mat4_inv_pose(f[0], f[1], f[2], f[3], f[4], f[5], f[6], g_shared.windows[i].invModel);
        g_shared.windows[i].sizeAndFlags[0] = f[7];
        g_shared.windows[i].sizeAndFlags[1] = f[8];
        g_shared.windows[i].sizeAndFlags[2] = static_cast<float>(ints[static_cast<size_t>(i) * 2]);
        g_shared.windows[i].sizeAndFlags[3] = static_cast<float>(ints[static_cast<size_t>(i) * 2 + 1]);
        g_shared.windows[i].uvRect[0] = f[9];
        g_shared.windows[i].uvRect[1] = f[10];
        g_shared.windows[i].uvRect[2] = f[11];
        g_shared.windows[i].uvRect[3] = f[12];
    }
    if (n != prevCount || n > 0) {
        if (n > 0) {
            LOGI("SceneLayout: count=%d win0 id=%d pos=(%.2f,%.2f,%.2f) size=(%.2f,%.2f) flags=%d uv=(%.3f,%.3f,%.3f,%.3f)",
                 n, ints[1], floats[0], floats[1], floats[2], floats[7], floats[8], ints[0],
                 floats[9], floats[10], floats[11], floats[12]);
        } else {
            LOGI("SceneLayout: count=0");
        }
    }
}

JNIEXPORT void JNICALL
Java_dev_minamorl_schorl_quest_MainActivity_nativeUpdateHostCursor(
    JNIEnv*, jobject, jint windowId, jfloat u, jfloat v, jint flags) {
    std::lock_guard<std::mutex> lk(g_shared.mutex);
    g_shared.hostCursorWinId = static_cast<int>(windowId);
    g_shared.hostCursorU = static_cast<float>(u);
    g_shared.hostCursorV = static_cast<float>(v);
    g_shared.hostCursorFlags = static_cast<int>(flags);
}

JNIEXPORT void JNICALL
Java_dev_minamorl_schorl_quest_MainActivity_nativePushShader(
    JNIEnv* env, jobject, jint shaderId, jstring glslSource) {
    const char* utf = env->GetStringUTFChars(glslSource, nullptr);
    if (!utf) return;
    {
        std::lock_guard<std::mutex> lk(g_shared.mutex);
        g_shared.pendingShaderId = static_cast<int>(shaderId);
        g_shared.pendingShaderSrc = utf;
        g_shared.hasPendingShader = true;
    }
    env->ReleaseStringUTFChars(glslSource, utf);
}

JNIEXPORT void JNICALL
Java_dev_minamorl_schorl_quest_MainActivity_nativeNotifyVideoSize(
    JNIEnv*, jobject, jint width, jint height) {
    std::lock_guard<std::mutex> lk(g_shared.mutex);
    if (g_shared.videoWidth != width || g_shared.videoHeight != height) {
        g_shared.videoWidth = width;
        g_shared.videoHeight = height;
        g_shared.videoSizeDirty = true;
    }
}

} // extern "C"
