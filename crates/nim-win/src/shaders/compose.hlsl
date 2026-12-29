// NIM's graphics pipeline compositor on the GPU (MS-RDPEGFX): H.264 views combined
// into a surface's YUV 4:4:4 picture and converted to RGBA, exactly as IronRDP's
// CPU code does it (vendor/ironrdp-egfx/src/avc444.rs), plus solid fills. Each
// kernel covers `area` (left, top, right, bottom; right and bottom exclusive), one
// thread per pixel.

cbuffer Params : register(b0)
{
    uint4 area;
    // Main view: the update's own rectangle, where luma is taken.
    uint4 luma;
    // The decoded view: width, height, then for AVC444v2 the auxiliary row's V
    // offset (half the macroblock-rounded width) and its quarter.
    uint4 view;
    // Surface width and height; a fill's colour as R | G << 8 | B << 16.
    uint4 extra;
};

// The decoded NV12 picture: luma, and interleaved U and V at half resolution.
Texture2D<float> view_luma : register(t0);
Texture2D<float2> view_chroma : register(t1);
// The surface's YUV 4:4:4 picture, read when converting.
Texture2D<uint> plane_y : register(t2);
Texture2D<uint> plane_u : register(t3);
Texture2D<uint> plane_v : register(t4);

RWTexture2D<uint> out_y : register(u0);
RWTexture2D<uint> out_u : register(u1);
RWTexture2D<uint> out_v : register(u2);
RWTexture2D<unorm float4> out_rgba : register(u3);

uint byte_of(float value)
{
    return (uint)round(saturate(value) * 255.0);
}

uint L(uint x, uint y)
{
    return byte_of(view_luma.Load(int3(x, y, 0)));
}

uint2 C(uint x, uint y)
{
    float2 c = view_chroma.Load(int3(x, y, 0));
    return uint2(byte_of(c.x), byte_of(c.y));
}

int clamp_channel(int value)
{
    return clamp(value, 0, 255);
}

float4 yuv_to_rgba(uint y, uint u, uint v)
{
    int luma = 256 * (int)y;
    int cu = (int)u - 128;
    int cv = (int)v - 128;
    // Arithmetic shifts of signed values, as Rust's `>>` on i32.
    int r = clamp_channel((luma + 403 * cv) >> 8);
    int g = clamp_channel((luma - 48 * cu - 120 * cv) >> 8);
    int b = clamp_channel((luma + 475 * cu) >> 8);
    return float4(r, g, b, 255) / 255.0;
}

uint reverse_filter(uint average, uint right, uint below, uint diagonal)
{
    int reversed = clamp_channel(4 * (int)average - (int)right - (int)below - (int)diagonal);
    return abs(reversed - (int)average) < 30 ? average : (uint)reversed;
}

bool pixel(uint3 id, out uint x, out uint y)
{
    x = area.x + id.x;
    y = area.y + id.y;
    return x < area.z && y < area.w;
}

// Yuv444Frame::apply_main_view, for one rectangle: `area` is its chroma block area.
[numthreads(8, 8, 1)]
void main_view(uint3 id : SV_DispatchThreadID)
{
    uint x, y;
    if (!pixel(id, x, y) || y >= view.y || x >= view.x)
        return;
    if (y >= luma.y && y < luma.w && x >= luma.x && x < luma.z)
        out_y[uint2(x, y)] = L(x, y);
    uint2 c = C(x / 2, y / 2);
    out_u[uint2(x, y)] = c.x;
    out_v[uint2(x, y)] = c.y;
}

// Yuv444Frame::apply_auxiliary_v1 (AVC444).
[numthreads(8, 8, 1)]
void aux_v1(uint3 id : SV_DispatchThreadID)
{
    uint x, y;
    if (!pixel(id, x, y))
        return;
    if (y % 2 == 1)
    {
        uint u_row = y - y % 16 + (y % 16) / 2;
        if (u_row + 8 >= view.y || x >= view.x)
            return;
        out_u[uint2(x, y)] = L(x, u_row);
        out_v[uint2(x, y)] = L(x, u_row + 8);
    }
    else
    {
        if (x % 2 == 0 || y / 2 >= (view.y + 1) / 2 || x / 2 >= (view.x + 1) / 2)
            return;
        uint2 c = C(x / 2, y / 2);
        out_u[uint2(x, y)] = c.x;
        out_v[uint2(x, y)] = c.y;
    }
}

// Yuv444Frame::apply_auxiliary_v2 (AVC444v2). view.z: half width, view.w: quarter.
[numthreads(8, 8, 1)]
void aux_v2(uint3 id : SV_DispatchThreadID)
{
    uint x, y;
    if (!pixel(id, x, y))
        return;
    if (x % 2 == 1)
    {
        // B4 and B5: odd columns from the auxiliary luma row.
        if (y < view.y && view.z + x / 2 < view.x)
        {
            out_u[uint2(x, y)] = L(x / 2, y);
            out_v[uint2(x, y)] = L(view.z + x / 2, y);
        }
    }
    else if (y % 2 == 1)
    {
        // B6 to B9: even columns of odd rows.
        uint chroma_width = (view.x + 1) / 2;
        if (y / 2 >= (view.y + 1) / 2 || view.w + x / 4 >= chroma_width)
            return;
        // Multiples of four from the auxiliary U plane, the others from V.
        uint2 a = C(x / 4, y / 2);
        uint2 b = C(view.w + x / 4, y / 2);
        bool first = x % 4 == 0;
        out_u[uint2(x, y)] = first ? a.x : a.y;
        out_v[uint2(x, y)] = first ? b.x : b.y;
    }
}

// Yuv444Frame::to_rgba, into the surface. `area` is clipped to the surface.
[numthreads(8, 8, 1)]
void convert444(uint3 id : SV_DispatchThreadID)
{
    uint x, y;
    if (!pixel(id, x, y))
        return;
    uint2 at = uint2(x, y);
    uint u = plane_u[at];
    uint v = plane_v[at];
    if (x % 2 == 0 && y % 2 == 0)
    {
        uint2 right = at + uint2(1, 0);
        uint2 below = at + uint2(0, 1);
        uint2 diagonal = at + uint2(1, 1);
        u = reverse_filter(u, plane_u[right], plane_u[below], plane_u[diagonal]);
        v = reverse_filter(v, plane_v[right], plane_v[below], plane_v[diagonal]);
    }
    out_rgba[at] = yuv_to_rgba(plane_y[at], u, v);
}

// AVC420: part of the decoded picture straight into the surface. luma.xy: where in
// the picture `area` starts (the same place for region rectangles, the origin for an
// update without them).
[numthreads(8, 8, 1)]
void convert420(uint3 id : SV_DispatchThreadID)
{
    uint x, y;
    if (!pixel(id, x, y))
        return;
    uint sx = luma.x + (x - area.x);
    uint sy = luma.y + (y - area.y);
    uint2 c = C(sx / 2, sy / 2);
    out_rgba[uint2(x, y)] = yuv_to_rgba(L(sx, sy), c.x, c.y);
}

// SolidFill: opaque colour extra.z.
[numthreads(8, 8, 1)]
void fill(uint3 id : SV_DispatchThreadID)
{
    uint x, y;
    if (!pixel(id, x, y))
        return;
    uint c = extra.z;
    out_rgba[uint2(x, y)] = float4(c & 0xff, (c >> 8) & 0xff, (c >> 16) & 0xff, 255) / 255.0;
}
