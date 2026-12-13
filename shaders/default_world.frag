#version 320 es
precision highp float;

// =============================================================================
// Schorl Quest-Native Full-Dive 3D Shader (Default World)
//
// Hot-reloadable live from Linux host (`schorl-native --shader <file.frag>`).
// Runs locally at 90/120 Hz on Quest 3 XR2 Gen 2 using exact OpenXR per-eye
// pose & asymmetric FOV (`u_invViewProj`, `u_eyePos`), while sampling Linux
// 2D Wayland windows (`u_atlas`) directly inside the 3D equation!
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

uniform sampler2D u_atlas;

struct WinHit {
    bool hit;
    float t;
    int index;
    vec2 localUv; // (0,0)=top-left, (1,1)=bottom-right
    float edgeDist;
};

// Analytical ray intersection against all Linux 2D windows embedded in 3D space.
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
        // Include a sleek 4mm bezel around the window
        float bezel = 0.004;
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

// Bounded Contrast Adaptive Sharpening + negative LOD bias for razor-sharp
// monospace typography on Quest 3 pancake optics without halo ringing.
vec3 sampleAtlasCrisp(vec2 uv, vec4 rect) {
    vec2 texel = 1.0 / vec2(textureSize(u_atlas, 0));
    vec2 lo = rect.xy;
    vec2 hi = rect.zw;
    vec3 c = texture(u_atlas, clamp(uv, lo, hi), -0.45).rgb;
    vec3 n = texture(u_atlas, clamp(uv + vec2(0.0, -texel.y), lo, hi), -0.45).rgb;
    vec3 s = texture(u_atlas, clamp(uv + vec2(0.0,  texel.y), lo, hi), -0.45).rgb;
    vec3 e = texture(u_atlas, clamp(uv + vec2( texel.x, 0.0), lo, hi), -0.45).rgb;
    vec3 w = texture(u_atlas, clamp(uv + vec2(-texel.x, 0.0), lo, hi), -0.45).rgb;
    vec3 mn = min(c, min(min(n, s), min(e, w)));
    vec3 mx = max(c, max(max(n, s), max(e, w)));
    vec3 avg = (n + s + e + w) * 0.25;
    vec3 sharp = c + (c - avg) * 0.35;
    return clamp(sharp, mn * 0.92, mx * 1.04);
}

vec3 sampleWindowColor(WinHit h, out bool isBezel) {
    isBezel = (h.edgeDist > 0.0);
    int flags = int(u_winSize[h.index].z + 0.5);
    bool focused = (flags & 1) != 0;
    bool mapped  = (flags & 2) != 0;
    bool grabbed = (flags & 4) != 0;

    if (isBezel) {
        if (grabbed) return vec3(0.25, 0.95, 0.85);
        if (focused) return vec3(0.32, 0.65, 1.00);
        return vec3(0.11, 0.14, 0.20);
    }

    if (!mapped) {
        // Clean waiting placeholder pattern before first Wayland commit
        vec2 g = abs(fract(h.localUv * 12.0 - 0.5) - 0.5) / fwidth(h.localUv * 12.0);
        float line = 1.0 - min(min(g.x, g.y), 1.0);
        return mix(vec3(0.03, 0.04, 0.07), vec3(0.12, 0.20, 0.35), line * 0.4);
    }

    vec4 rect = u_winUvRect[h.index];
    vec2 uv = mix(rect.xy, rect.zw, clamp(h.localUv, 0.0, 1.0));
    return sampleAtlasCrisp(uv, rect);
}

// Hash for crisp subtle stars in the upper dome
float hash31(vec3 p) {
    p = fract(p * vec3(443.897, 441.423, 437.195));
    p += dot(p, p.yzx + 19.19);
    return fract((p.x + p.y) * p.z);
}

vec3 evalSky(vec3 rd) {
    float h = clamp(rd.y, -1.0, 1.0);
    vec3 zenith  = vec3(0.010, 0.014, 0.032);
    vec3 horizon = vec3(0.035, 0.052, 0.095);
    vec3 col = mix(horizon, zenith, pow(max(h, 0.0), 0.55));

    // Gentle animated aurora ribbon high in the sky
    float wave = sin(rd.x * 3.5 + u_time * 0.18) * cos(rd.z * 2.8 - u_time * 0.12);
    float band = exp(-pow((h - 0.28 - 0.07 * wave) * 6.5, 2.0));
    col += vec3(0.04, 0.12, 0.22) * band * 0.55;

    // Subtle procedural stars
    if (h > 0.04) {
        vec3 cell = floor(rd * 260.0);
        float s = hash31(cell);
        if (s > 0.9965) {
            float twinkle = 0.65 + 0.35 * sin(u_time * 2.0 + s * 600.0);
            col += vec3(0.75, 0.85, 1.0) * smoothstep(0.9965, 1.0, s) * twinkle * smoothstep(0.04, 0.25, h);
        }
    }

    // Distant floating horizon ring for stereo depth grounding
    float ring = exp(-pow(abs(h - 0.008) * 140.0, 2.0));
    col += vec3(0.12, 0.28, 0.52) * ring * 0.45;
    return col;
}

// Infinite obsidian grid floor at y = 0 with live window reflections!
vec3 evalFloor(vec3 ro, vec3 rd, out float tFloor) {
    tFloor = 1e9;
    if (rd.y >= -1e-4 || ro.y <= 0.0) return vec3(0.0);
    float t = -ro.y / rd.y;
    if (t <= 0.0 || t > 120.0) return vec3(0.0);
    tFloor = t;

    vec3 p = ro + rd * t;
    float dist = length(p.xz);

    // Anti-aliased 1m major + 0.25m minor grid
    vec2 gMajor = abs(fract(p.xz - 0.5) - 0.5) / max(fwidth(p.xz), vec2(1e-4));
    float majorLine = 1.0 - min(min(gMajor.x, gMajor.y), 1.0);
    vec2 gMinor = abs(fract(p.xz * 4.0 - 0.5) - 0.5) / max(fwidth(p.xz * 4.0), vec2(1e-4));
    float minorLine = 1.0 - min(min(gMinor.x, gMinor.y), 1.0);

    float fade = exp(-dist * 0.065);
    vec3 base = vec3(0.012, 0.015, 0.024);
    base += vec3(0.05, 0.11, 0.22) * minorLine * 0.28 * fade;
    base += vec3(0.11, 0.28, 0.52) * majorLine * 0.65 * fade;

    // Subtle origin ring beneath the user
    float rRing = exp(-pow((dist - 1.5) * 18.0, 2.0));
    base += vec3(0.14, 0.40, 0.72) * rRing * 0.35;

    // Live reflection of the 2D Linux windows on the obsidian floor!
    vec3 reflDir = vec3(rd.x, -rd.y, rd.z);
    WinHit rh = traceWindows(p + vec3(0.0, 0.002, 0.0), reflDir);
    if (rh.hit) {
        bool reflBezel = false;
        vec3 reflCol = sampleWindowColor(rh, reflBezel);
        float fresnel = pow(1.0 - clamp(-rd.y, 0.0, 1.0), 3.0);
        float reflAtten = (0.10 + 0.26 * fresnel) * exp(-rh.t * 0.35);
        base += reflCol * reflAtten;
    }

    vec3 fogCol = vec3(0.024, 0.036, 0.065);
    return mix(fogCol, base, fade);
}

// Distance from ray (ro, rd) to pointer beam segment (po, pd, maxLen)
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
    // Reconstruct exact world-space eye ray from OpenXR per-eye asymmetric FOV
    vec4 farClip = u_invViewProj * vec4(v_ndc, 1.0, 1.0);
    vec3 ro = u_eyePos;
    vec3 rd = normalize(farClip.xyz / farClip.w - ro);

    // 1. Evaluate 3D background (sky + reflective grid floor)
    float tFloor = 1e9;
    vec3 bg = evalSky(rd);
    if (rd.y < -1e-4 && ro.y > 0.0) {
        vec3 floorCol = evalFloor(ro, rd, tFloor);
        if (tFloor < 1e8) bg = floorCol;
    }

    // 2. Intersect embedded 2D Linux windows inside the 3D space
    WinHit wh = traceWindows(ro, rd);
    vec3 col = bg;
    float sceneT = tFloor;

    if (wh.hit && wh.t < tFloor) {
        bool isBezel = false;
        col = sampleWindowColor(wh, isBezel);
        sceneT = wh.t;

        // Draw crisp cursor dot if controller pointer hits this window
        if (u_pointerActive != 0 && !isBezel) {
            WinHit ph = traceWindows(u_pointerOrigin, normalize(u_pointerDir));
            if (ph.hit && ph.index == wh.index) {
                vec2 delta = (wh.localUv - ph.localUv) * u_winSize[wh.index].xy;
                float r = length(delta);
                float dotMask = smoothstep(0.0085, 0.0045, r);
                float ringMask = smoothstep(0.011, 0.008, r) - dotMask;
                col = mix(col, vec3(0.05, 0.10, 0.18), ringMask * 0.9);
                col = mix(col, vec3(0.35, 0.92, 1.0), dotMask * 0.95);
            }
        }
    }

    // 3. Draw 3D controller laser beam
    if (u_pointerActive != 0) {
        vec3 pdir = normalize(u_pointerDir);
        WinHit ph = traceWindows(u_pointerOrigin, pdir);
        float maxLen = ph.hit ? ph.t : 4.0;
        float glow = pointerBeamGlow(ro, rd, u_pointerOrigin, pdir, maxLen, sceneT);
        col += vec3(0.25, 0.78, 1.0) * glow * 0.85;
    }

    // Display output (OpenXR GL_SRGB8_ALPHA8 swapchain applies linear->sRGB if enabled;
    // u_atlas is already sampled in sRGB/linear consistently; keep crisp contrast)
    fragColor = vec4(col, 1.0);
}
