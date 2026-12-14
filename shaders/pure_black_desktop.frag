#version 320 es
precision highp float;

// =============================================================================
// Schorl Pure-Black Hyprland Desktop World Shader (Multi-Panel Anti-Shimmer Ed.)
//
// Zero sky, zero stars, zero floor, zero grid, zero reflections — pure #000000
// void with crisp multi-panel Linux desktop surfaces floating in 3D space.
//
// Anti-shimmer & fullscreen edge-flicker hardening:
// 1. Quad-consistent `fwidth` 1.35px smooth edge AA feather (no hard binary
//    cutout stair-step flicker when the head moves micro-angles).
// 2. Mild `-0.08` LOD bias + gentle `0.12` bounded CAS (eliminates pancake-lens
//    high-frequency shimmering while pairing with 16x anisotropic mipmaps).
// 3. Smoothly fades CAS + negative LOD bias to 0 within 4px of every panel
//    border, and trims 2.0 atlas texels at the outer edge so Hyprland border /
//    rounding / fullscreen edge compression pixels never shimmer on #000000.
// 4. Teal grab outline ONLY when `(flags & 4) != 0` (`WIN_FLAG_GRABBED`).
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

// Tunable optical constants
const float ATLAS_LOD_BIAS = -0.08;
const float CAS_STRENGTH   = 0.12;
const float EDGE_TRIM_PX   = 2.0;
const float AA_FEATHER_PX  = 1.35;
const float SHARP_FADE_PX  = 4.0;
const float AA_GUARD_M     = 0.012;
const float GRAB_BEZEL_M   = 0.008;

struct WinHit {
    bool hit;
    bool inside;
    float t;
    int index;
    vec2 localPos;
    vec2 halfSz;
    vec2 localUv; // (0,0)=top-left, (1,1)=bottom-right
};

WinHit traceWindows(vec3 ro, vec3 rd, bool includeAaGuard) {
    WinHit best;
    best.hit = false;
    best.inside = false;
    best.t = 1e9;
    best.index = -1;
    best.localPos = vec2(0.0);
    best.halfSz = vec2(1.0);
    best.localUv = vec2(0.0);

    int count = min(u_windowCount, 16);
    for (int i = 0; i < count; i++) {
        vec3 lro = (u_winInvModel[i] * vec4(ro, 1.0)).xyz;
        vec3 lrd = (u_winInvModel[i] * vec4(rd, 0.0)).xyz;
        if (abs(lrd.z) < 1e-5) continue;

        float t = -lro.z / lrd.z;
        if (t <= 0.02) continue;

        vec2 p = lro.xy + lrd.xy * t;
        vec2 halfSz = u_winSize[i].xy * 0.5;
        vec2 d = abs(p) - halfSz;

        int flags = int(u_winSize[i].z + 0.5);
        float bezel = ((flags & 4) != 0) ? GRAB_BEZEL_M : 0.0;
        bool isInside = (d.x <= bezel && d.y <= bezel);
        float margin = includeAaGuard ? (bezel + AA_GUARD_M) : bezel;
        if (d.x > margin || d.y > margin) continue;

        // Always prioritize true panel hits over an AA guard apron of another panel.
        bool take = false;
        if (!best.hit) {
            take = true;
        } else if (isInside && !best.inside) {
            take = true;
        } else if (isInside == best.inside && t < best.t) {
            take = true;
        }

        if (take) {
            best.hit = true;
            best.inside = isInside;
            best.t = t;
            best.index = i;
            best.localPos = p;
            best.halfSz = halfSz;
            best.localUv = vec2(p.x / u_winSize[i].x + 0.5, 0.5 - p.y / u_winSize[i].y);
        }
    }
    return best;
}

// Gentle bounded CAS with edge-attenuated LOD bias & 2px outer border trim.
// Pairs with 16x anisotropic mipmaps so oblique side/bottom cockpit panels and
// fullscreen video borders stay rock-steady without pancake-lens shimmer.
vec3 sampleAtlasStable(vec2 localUv, vec4 rect, float sharpWeight) {
    vec2 texel = 1.0 / vec2(textureSize(u_atlas, 0));
    vec2 rectSpan = max(rect.zw - rect.xy, texel * 2.0);
    // Trim up to EDGE_TRIM_PX texels from panel edges (clamped safely for tiny slots)
    // to strip Hyprland border_size/rounding or fullscreen edge artifacts.
    vec2 trim = min(texel * EDGE_TRIM_PX, rectSpan * 0.02);
    vec2 lo = rect.xy + trim;
    vec2 hi = rect.zw - trim;
    vec2 uv = mix(lo, hi, clamp(localUv, 0.0, 1.0));

    float lodBias = ATLAS_LOD_BIAS * sharpWeight;
    vec3 c = texture(u_atlas, clamp(uv, lo, hi), lodBias).rgb;
    float strength = CAS_STRENGTH * sharpWeight;
    if (strength <= 0.002) {
        return c;
    }

    vec3 n = texture(u_atlas, clamp(uv + vec2(0.0, -texel.y), lo, hi), lodBias).rgb;
    vec3 s = texture(u_atlas, clamp(uv + vec2(0.0,  texel.y), lo, hi), lodBias).rgb;
    vec3 e = texture(u_atlas, clamp(uv + vec2( texel.x, 0.0), lo, hi), lodBias).rgb;
    vec3 w = texture(u_atlas, clamp(uv + vec2(-texel.x, 0.0), lo, hi), lodBias).rgb;
    vec3 mn = min(c, min(min(n, s), min(e, w)));
    vec3 mx = max(c, max(max(n, s), max(e, w)));
    vec3 avg = (n + s + e + w) * 0.25;
    vec3 sharp = c + (c - avg) * strength;
    return clamp(sharp, mn * 0.97, mx * 1.02);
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

    WinHit wh = traceWindows(ro, rd, true);
    if (wh.hit) {
        // Compute screen-space pixel footprint on the panel plane inside the
        // continuous AA guard band so 2x2 derivatives never diverge at edges.
        vec2 fw = clamp(fwidth(wh.localPos), vec2(1e-5), vec2(0.02));
        vec2 innerDist = wh.halfSz - abs(wh.localPos);

        int flags = int(u_winSize[wh.index].z + 0.5);
        bool grabbed = (flags & 4) != 0;
        bool mapped = (flags & 2) != 0;

        vec2 contentCov = smoothstep(vec2(0.0), fw * AA_FEATHER_PX, innerDist);
        float contentAlpha = contentCov.x * contentCov.y;

        if (grabbed) {
            vec2 outerDist = (wh.halfSz + vec2(GRAB_BEZEL_M)) - abs(wh.localPos);
            vec2 outerCov = smoothstep(vec2(0.0), fw * AA_FEATHER_PX, outerDist);
            float outerAlpha = outerCov.x * outerCov.y;
            if (outerAlpha > 0.001) {
                sceneT = wh.t;
                vec3 panelCol = vec3(0.02, 0.02, 0.03);
                if (mapped && contentAlpha > 0.001) {
                    vec2 sf = smoothstep(vec2(0.0), fw * SHARP_FADE_PX, innerDist);
                    panelCol = sampleAtlasStable(wh.localUv, u_winUvRect[wh.index], sf.x * sf.y);
                    int winId = int(u_winSize[wh.index].w + 0.5);
                    panelCol = compositeHostCursor(panelCol, wh.localUv, u_winSize[wh.index].xy, winId);
                }
                vec3 bezelCol = vec3(0.25, 1.00, 0.85);
                vec3 combined = mix(bezelCol, panelCol, contentAlpha);
                col = mix(col, combined, outerAlpha);
            }
        } else if (contentAlpha > 0.001) {
            sceneT = wh.t;
            vec3 panelCol = vec3(0.02, 0.02, 0.03);
            if (mapped) {
                vec2 sf = smoothstep(vec2(0.0), fw * SHARP_FADE_PX, innerDist);
                panelCol = sampleAtlasStable(wh.localUv, u_winUvRect[wh.index], sf.x * sf.y);
                int winId = int(u_winSize[wh.index].w + 0.5);
                panelCol = compositeHostCursor(panelCol, wh.localUv, u_winSize[wh.index].xy, winId);
            }
            col = mix(col, panelCol, contentAlpha);
        }
    }

    // Show controller laser only while user is actively holding/moving a Quest controller
    if (u_pointerActive != 0) {
        vec3 pdir = normalize(u_pointerDir);
        WinHit ph = traceWindows(u_pointerOrigin, pdir, false);
        float maxLen = ph.hit ? ph.t : 4.0;
        float glow = pointerBeamGlow(ro, rd, u_pointerOrigin, pdir, maxLen, sceneT);
        col += vec3(0.25, 0.78, 1.0) * glow * 0.75;
    }

    fragColor = vec4(col, 1.0);
}
