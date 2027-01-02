// fxc /nologo /O3 /Qstrip_debug /Qstrip_reflect /T vs_4_0 /E vs /Fo d3d11_vs.cso monitor.hlsl
// fxc /nologo /O3 /Qstrip_debug /Qstrip_reflect /T ps_4_0 /E ps /Fo d3d11_ps.cso monitor.hlsl
// fxc /nologo /O3 /Qstrip_debug /Qstrip_reflect /T ps_4_0 /E ps_scrgb /Fo d3d11_ps_scrgb.cso monitor.hlsl
// fxc /nologo /O3 /Qstrip_debug /Qstrip_reflect /T ps_4_0 /E ps_hdr10 /Fo d3d11_ps_hdr10.cso monitor.hlsl
// For D3D12 the pixels are in a buffer, which needs no descriptor heap:
// fxc /nologo /O3 /Qstrip_debug /Qstrip_reflect /D BUFFER /T vs_5_0 /E vs /Fo d3d12_vs.cso monitor.hlsl
// fxc /nologo /O3 /Qstrip_debug /Qstrip_reflect /D BUFFER /T ps_5_0 /E ps /Fo d3d12_ps.cso monitor.hlsl
// fxc /nologo /O3 /Qstrip_debug /Qstrip_reflect /D BUFFER /T ps_5_0 /E ps_scrgb /Fo d3d12_ps_scrgb.cso monitor.hlsl
// fxc /nologo /O3 /Qstrip_debug /Qstrip_reflect /D BUFFER /T ps_5_0 /E ps_hdr10 /Fo d3d12_ps_hdr10.cso monitor.hlsl
// The viewport is the panel; the picture has sRGB codes with premultiplied alpha.
#ifdef BUFFER
// The root signature is read from d3d12_vs.cso.
#define ROOT [RootSignature("RootConstants(num32BitConstants=3, b0), SRV(t0, visibility=SHADER_VISIBILITY_PIXEL)")]

ByteAddressBuffer picture : register(t0);

cbuffer Light : register(b0) {
    // White of the picture in nits.
    float white;
    uint width;
    uint height;
};

float2 picture_size() {
    return float2(width, height);
}

float4 load(float2 texel) {
    // A buffer in the root signature has no limits that the GPU checks. Along the edges it also runs the
    // shader for pixels just outside, which would read past the end: a page fault, and the game loses its device.
    uint2 place = min(uint2(texel), uint2(width, height) - 1);
    uint code = picture.Load(4 * (place.y * width + place.x));
    return float4(code >> 16 & 255, code >> 8 & 255, code & 255, code >> 24) / 255;
}
#else
#define ROOT

Texture2D<float4> picture : register(t0);

cbuffer Light : register(b0) {
    // White of the picture in nits.
    float white;
};

float2 picture_size() {
    float2 size;
    picture.GetDimensions(size.x, size.y);
    return size;
}

float4 load(float2 texel) {
    return picture.Load(int3(texel, 0));
}
#endif

struct Corner {
    float4 position : SV_Position;
    float2 texel : TEXEL;
};

ROOT Corner vs(uint id : SV_VertexID) {
    float2 corner = float2(id & 1, id >> 1);
    Corner result;
    result.position = float4(corner.x * 2 - 1, 1 - corner.y * 2, 0, 1);
    result.texel = corner * picture_size();
    return result;
}

float4 ps(Corner input) : SV_Target {
    return load(input.texel);
}

float3 linear_light(float3 code) {
    return code <= 0.04045 ? code / 12.92 : pow((code + 0.055) / 1.055, 2.4);
}

float3 pq(float3 nits) {
    float3 p = pow(saturate(nits / 10000), 0.1593017578125);
    return pow((0.8359375 + 18.8515625 * p) / (1 + 18.6875 * p), 78.84375);
}

float3 plain(float4 color) {
    return saturate(color.rgb / max(color.a, 1e-4));
}

// The targets below do not blend sRGB codes, so the same alpha would darken the game differently.
// `rest` is what a black panel must leave of it; bright pixels keep their alpha, or the edges of
// letters would turn dark.
float cover(float4 color, float rest) {
    float3 code = plain(color);
    return lerp(1 - rest, color.a, max(code.r, max(code.g, code.b)));
}

// Linear light, 1 = 80 nits.
float4 ps_scrgb(Corner input) : SV_Target {
    float4 color = load(input.texel);
    float rest = linear_light(1 - color.aaa).r;
    float alpha = cover(color, rest);
    return float4(linear_light(plain(color)) * white / 80 * alpha, alpha);
}

// PQ codes, BT.2020. What remains of the game is exact for a game pixel as bright as `white`.
float4 ps_hdr10(Corner input) : SV_Target {
    static const float3x3 bt2020 = {
        0.627404, 0.329283, 0.043313,
        0.069097, 0.919540, 0.011362,
        0.016391, 0.088013, 0.895595
    };
    float4 color = load(input.texel);
    float rest = pq(white * linear_light(1 - color.aaa)).r / pq(white).r;
    float alpha = cover(color, rest);
    return float4(pq(mul(bt2020, linear_light(plain(color))) * white) * alpha, alpha);
}
