#version 320 es
precision highp float;

// =============================================================================
// Schorl Pure-Black Hyprland Desktop World Shader
//
// Zero sky, zero stars, zero floor, zero grid, zero reflections — pure #000000
// void with crisp 4K Linux desktop panel(s) floating at eye level.
// Runs at 90 Hz locally on Quest 3 XR2 Gen 2 with minimal GPU load.
// =============================================================================

in vec2 v_ndc;
out vec4 fragColor;

uniform mat4  u_invViewProj;
uniform vec3  u_eyePos;
uniform float u_time;
uniform int   u_eye;
uniform vec2  u_resolution;

uniform int   u_windowCount;
uniform mat4  u_winInvModel[16];
uniform vec4  u_winSize[16];     // xy = (width_m, height_m), z = flags (bit0=focused, bit1=mapped, bit2=grabbed), w = id
uniform vec4  u_winUvRect[16];   // (u0, v0, u1, v1) inside u_atlas (v0=top, v1=bottom)

uniform vec3  u_pointerOrigin;
uniform vec3  u_pointerDir;
uniform int   u_pointerActive;
uniform vec4  u_hostCursor;      // xy = (u, v) in [0,1], z = window_id, w = flags (bit0=active, bit1=pressed)

uniform sampler2D u_atlas;

struct WinHit {
    bool hit;
    float t;
    int index;
    vec2 localUv; // (0,0)=top-left, (1,1)=bottom-right
    float edgeDist;
};

WinHit traceWindows(vec3 ro, vec3 rd) {
    WinHit best;
    best.hit = false;
    best.t = 1e9;
    best.index = -1;
    best.localUv = vec2(0.0);
    best.edgeDist = 0.0;

    int count = min(u_windowCount, 16);
    for (int i = 0; i < count; i++) {
        vec3 lro = (u_winInvModel[i] * vec4(ro, 1.0)).xyz;
        vec3 lrd = (u_winInvModel[i] * vec4(rd, 0.0)).xyz;
        if (abs(lrd.z) < 1e-5) continue;

        float t = -lro.z / lrd.z;
        if (t <= 0.02 || t >= best.t) continue;

        vec2 p = lro.xy + lrd.xy * t;
        vec2 halfSz = u_winSize[i].xy * 0.5;
        vec2 d = abs(p) - halfSz;

        // Frameless pure-black presentation by default; show thin teal outline only while grabbed.
        int flags = int(u_winSize[i].z + 0.5);
        float bezel = ((flags & 4) != 0) ? 0.008 : 0.0;
        if (d.x <= bezel && d.y <= bezel) {
            best.hit = true;
            best.t = t;
            best.index = i;
            best.localUv = vec2(p.x / u_winSize[i].x + 0.5, 0.5 - p.y / u_winSize[i].y);
            best.edgeDist = max(d.x, d.y);
        }
    }
    return best;
}

// Bounded Contrast Adaptive Sharpening + slight negative LOD bias for razor-sharp
// 4K desktop typography on Quest 3 pancake optics without halo ringing.
vec3 sampleAtlasCrisp(vec2 uv, vec4 rect) {
    vec2 texel = 1.0 / vec2(textureSize(u_atlas, 0));
    vec2 lo = rect.xy;
    vec2 hi = rect.zw;
    vec3 c = texture(u_atlas, clamp(uv, lo, hi), -0.40).rgb;
    vec3 n = texture(u_atlas, clamp(uv + vec2(0.0, -texel.y), lo, hi), -0.40).rgb;
    vec3 s = texture(u_atlas, clamp(uv + vec2(0.0,  texel.y), lo, hi), -0.40).rgb;
    vec3 e = texture(u_atlas, clamp(uv + vec2( texel.x, 0.0), lo, hi), -0.40).rgb;
    vec3 w = texture(u_atlas, clamp(uv + vec2(-texel.x, 0.0), lo, hi), -0.40).rgb;
    vec3 mn = min(c, min(min(n, s), min(e, w)));
    vec3 mx = max(c, max(max(n, s), max(e, w)));
    vec3 avg = (n + s + e + w) * 0.25;
    vec3 sharp = c + (c - avg) * 0.30;
    return clamp(sharp, mn * 0.94, mx * 1.03);
}

// Optional crisp 90 Hz cursor overlay (disabled when host bakes real OS cursor into video).
vec3 compositeHostCursor(vec3 baseCol, vec2 localUv, vec2 winSizeM, int winId) {
    int curFlags = int(u_hostCursor.w + 0.5);
    if ((curFlags & 1) == 0 || int(u_hostCursor.z + 0.5) != winId) return baseCol;
    vec2 dM = (localUv - u_hostCursor.xy) * winSizeM;
    if (dM.x < -0.012 || dM.x > 0.044 || dM.y < -0.012 || dM.y > 0.050) return baseCol;

    vec2 q = dM / 0.036;
    float dLeft = -q.x;
    float dDiag = (q.x * 0.62 - q.y * 0.64) / 0.891067;
    float dBot = dot(q - vec2(0.0, 0.90), normalize(vec2(0.28, 0.64)));
    float dTri = max(dLeft, max(dDiag, dBot));

    vec2 pa = q - vec2(0.24, 0.68);
    vec2 ba = vec2(0.20, 0.40);
    float dStem = length(pa - ba * clamp(dot(pa, ba) / dot(ba, ba), 0.0, 1.0)) - 0.085;

    float d = min(dTri, dStem);
    bool pressed = (curFlags & 2) != 0;
    float aa = 0.045;
    float outlineMask = 1.0 - smoothstep(0.085, 0.085 + aa, d);
    float fillMask    = 1.0 - smoothstep(-0.015, -0.015 + aa, d);

    vec3 fillCol = pressed ? vec3(0.25, 0.96, 1.0) : vec3(0.99, 0.99, 1.0);
    vec3 col = mix(baseCol, vec3(0.02, 0.03, 0.06), outlineMask * 0.96);
    col = mix(col, fillCol, fillMask);
    return col;
}

float pointerBeamGlow(vec3 ro, vec3 rd, vec3 po, vec3 pd, float maxLen, float sceneT) {
    vec3 w0 = ro - po;
    float a = dot(rd, rd);
    float b = dot(rd, pd);
    float c = dot(pd, pd);
    float d = dot(rd, w0);
    float e = dot(pd, w0);
    float denom = a * c - b * b;
    if (denom < 1e-6) return 0.0;

    float s = (b * e - c * d) / denom;
    float t = (a * e - b * d) / denom;
    if (s <= 0.02 || s >= sceneT || t < 0.03 || t > maxLen) return 0.0;

    vec3 pRay = ro + rd * s;
    vec3 pPtr = po + pd * t;
    float dist = length(pRay - pPtr);
    return exp(-dist * 450.0) * smoothstep(maxLen, 0.0, t);
}

void main() {
    vec4 farClip = u_invViewProj * vec4(v_ndc, 1.0, 1.0);
    vec3 ro = u_eyePos;
    vec3 rd = normalize(farClip.xyz / farClip.w - ro);

    // Pure #000000 void background
    vec3 col = vec3(0.0);
    float sceneT = 1e9;

    WinHit wh = traceWindows(ro, rd);
    if (wh.hit) {
        sceneT = wh.t;
        int flags = int(u_winSize[wh.index].z + 0.5);
        if (wh.edgeDist > 0.0) {
            col = vec3(0.25, 1.00, 0.85);
        } else if ((flags & 2) == 0) {
            col = vec3(0.02, 0.02, 0.03);
        } else {
            vec4 rect = u_winUvRect[wh.index];
            vec2 uv = mix(rect.xy, rect.zw, clamp(wh.localUv, 0.0, 1.0));
            col = sampleAtlasCrisp(uv, rect);
            int winId = int(u_winSize[wh.index].w + 0.5);
            col = compositeHostCursor(col, wh.localUv, u_winSize[wh.index].xy, winId);
        }
    }

    // Show controller laser only while user is actively holding/moving a Quest controller
    if (u_pointerActive != 0) {
        vec3 pdir = normalize(u_pointerDir);
        WinHit ph = traceWindows(u_pointerOrigin, pdir);
        float maxLen = ph.hit ? ph.t : 4.0;
        float glow = pointerBeamGlow(ro, rd, u_pointerOrigin, pdir, maxLen, sceneT);
        col += vec3(0.25, 0.78, 1.0) * glow * 0.75;
    }

    fragColor = vec4(col, 1.0);
}
