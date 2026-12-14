#version 320 es
precision highp float;

// =============================================================================
// Schorl Example Full-Dive SDF Raymarched World (`synth_sdf_world.frag`)
//
// Demonstrates true 3D SDF raymarching (monolith pillars + glowing orbital ring)
// evaluated locally on Quest 3 at 90 Hz with Linux 2D windows embedded inside
// the 3D scene with real depth occlusion!
// Push live with: `schorl-native --shader shaders/synth_sdf_world.frag`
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
uniform vec4  u_winSize[16];
uniform vec4  u_winUvRect[16];

uniform vec3  u_pointerOrigin;
uniform vec3  u_pointerDir;
uniform int   u_pointerActive;
uniform vec4  u_hostCursor;

uniform sampler2D u_atlas;

struct WinHit {
    bool hit;
    float t;
    int index;
    vec2 localUv;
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
        vec2 d = abs(p) - u_winSize[i].xy * 0.5;
        if (d.x <= 0.008 && d.y <= 0.008) {
            best.hit = true;
            best.t = t;
            best.index = i;
            best.localUv = vec2(p.x / u_winSize[i].x + 0.5, 0.5 - p.y / u_winSize[i].y);
            best.edgeDist = max(d.x, d.y);
        }
    }
    return best;
}

float sdTorus(vec3 p, vec2 t) {
    vec2 q = vec2(length(p.xz) - t.x, p.y);
    return length(q) - t.y;
}

float sdBox(vec3 p, vec3 b) {
    vec3 q = abs(p) - b;
    return length(max(q, 0.0)) + min(max(q.x, max(q.y, q.z)), 0.0);
}

// 3D SDF scene: keep a clear 2.4m work sanctuary around the user, surround with monoliths + halo
float mapScene(vec3 p) {
    float floorD = p.y;

    // Overhead slowly rotating halo torus
    vec3 hp = p - vec3(0.0, 3.6 + 0.15 * sin(u_time * 0.7), 0.0);
    float c = cos(u_time * 0.15), s = sin(u_time * 0.15);
    hp.xy = mat2(c, -s, s, c) * hp.xy;
    float halo = sdTorus(hp, vec2(4.2, 0.06));

    // Repeated obsidian monolith pillars outside a 3.2m clear radius
    float r = length(p.xz);
    vec2 cell = mod(p.xz + 3.0, 6.0) - 3.0;
    float pillar = sdBox(vec3(cell.x, p.y - 3.0, cell.y), vec3(0.28, 3.0, 0.28));
    if (r < 3.4) pillar = max(pillar, 3.4 - r);

    return min(floorD, min(halo, pillar));
}

vec3 calcNormal(vec3 p) {
    const vec2 e = vec2(0.003, 0.0);
    return normalize(vec3(
        mapScene(p + e.xyy) - mapScene(p - e.xyy),
        mapScene(p + e.yxy) - mapScene(p - e.yxy),
        mapScene(p + e.yyx) - mapScene(p - e.yyx)
    ));
}

void main() {
    vec4 farClip = u_invViewProj * vec4(v_ndc, 1.0, 1.0);
    vec3 ro = u_eyePos;
    vec3 rd = normalize(farClip.xyz / farClip.w - ro);

    WinHit wh = traceWindows(ro, rd);
    float maxT = wh.hit ? wh.t : 36.0;

    // Lightweight 36-step SDF raymarch bounded by window distance
    float t = 0.05;
    bool hitSdf = false;
    for (int i = 0; i < 36; i++) {
        float d = mapScene(ro + rd * t);
        if (d < 0.004) {
            hitSdf = true;
            break;
        }
        t += d;
        if (t >= maxT) break;
    }

    vec3 col;
    if (hitSdf && t < maxT) {
        vec3 p = ro + rd * t;
        vec3 n = calcNormal(p);
        vec3 lightDir = normalize(vec3(0.4, 0.8, 0.3));
        float diff = max(dot(n, lightDir), 0.0);
        float rim = pow(1.0 - max(dot(n, -rd), 0.0), 3.0);
        vec3 matCol = (p.y > 2.8)
            ? vec3(0.25, 0.72, 1.0) // glowing halo
            : vec3(0.025, 0.032, 0.055) + vec3(0.06, 0.14, 0.28) * diff + vec3(0.18, 0.42, 0.85) * rim;
        float fog = exp(-t * 0.055);
        col = mix(vec3(0.015, 0.022, 0.045), matCol, fog);
    } else if (wh.hit) {
        if (wh.edgeDist > 0.0) {
            int flags = int(u_winSize[wh.index].z + 0.5);
            col = ((flags & 4) != 0) ? vec3(0.25, 0.98, 0.85)
                : ((flags & 1) != 0) ? vec3(0.24, 0.78, 1.0) : vec3(0.16, 0.20, 0.30);
        } else {
            vec4 rect = u_winUvRect[wh.index];
            vec2 uv = mix(rect.xy, rect.zw, clamp(wh.localUv, 0.0, 1.0));
            vec2 texel = 1.0 / vec2(textureSize(u_atlas, 0));
            vec3 c = texture(u_atlas, clamp(uv, rect.xy, rect.zw), -0.45).rgb;
            vec3 n = texture(u_atlas, clamp(uv + vec2(0.0, -texel.y), rect.xy, rect.zw), -0.45).rgb;
            vec3 s = texture(u_atlas, clamp(uv + vec2(0.0,  texel.y), rect.xy, rect.zw), -0.45).rgb;
            vec3 e = texture(u_atlas, clamp(uv + vec2( texel.x, 0.0), rect.xy, rect.zw), -0.45).rgb;
            vec3 w = texture(u_atlas, clamp(uv + vec2(-texel.x, 0.0), rect.xy, rect.zw), -0.45).rgb;
            vec3 mn = min(c, min(min(n, s), min(e, w)));
            vec3 mx = max(c, max(max(n, s), max(e, w)));
            col = clamp(c + (c - (n + s + e + w) * 0.25) * 0.35, mn * 0.92, mx * 1.04);

            int curFlags = int(u_hostCursor.w + 0.5);
            int winId = int(u_winSize[wh.index].w + 0.5);
            if ((curFlags & 1) != 0 && int(u_hostCursor.z + 0.5) == winId) {
                vec2 dM = (wh.localUv - u_hostCursor.xy) * u_winSize[wh.index].xy;
                if (dM.x >= -0.008 && dM.x <= 0.032 && dM.y >= -0.008 && dM.y <= 0.038) {
                    vec2 q = dM / 0.028;
                    float dLeft = -q.x;
                    float dDiag = (q.x * 0.62 - q.y * 0.64) / 0.891067;
                    float dBot = dot(q - vec2(0.0, 0.90), normalize(vec2(0.28, 0.64)));
                    float dTri = max(dLeft, max(dDiag, dBot));
                    vec2 pa = q - vec2(0.24, 0.68);
                    vec2 ba = vec2(0.20, 0.40);
                    float dStem = length(pa - ba * clamp(dot(pa, ba) / dot(ba, ba), 0.0, 1.0)) - 0.085;
                    float dc = min(dTri, dStem);
                    float outM = 1.0 - smoothstep(0.085, 0.130, dc);
                    float fillM = 1.0 - smoothstep(-0.015, 0.030, dc);
                    vec3 fillCol = ((curFlags & 2) != 0) ? vec3(0.30, 0.95, 1.0) : vec3(0.98, 0.99, 1.0);
                    col = mix(col, vec3(0.02, 0.03, 0.06), outM * 0.95);
                    col = mix(col, fillCol, fillM);
                }
            }
        }
    } else {
        float h = clamp(rd.y, 0.0, 1.0);
        col = mix(vec3(0.02, 0.03, 0.06), vec3(0.005, 0.008, 0.022), pow(h, 0.6));
    }

    fragColor = vec4(col, 1.0);
}
