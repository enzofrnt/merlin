// Fused character MLP compute shaders (`trunk_main` + `wide_main`).
// Compiled to OUT_DIR/trunk.dxil and OUT_DIR/wide.dxil by crates/merlin-gpu/build.rs
// with `dxc -T cs_6_2 -HV 2021 -enable-16bit-types -O3 -Qstrip_reflect -Qstrip_debug`.

#define CHAR_GRAPH_RS "CBV(b0), SRV(t0), SRV(t1), SRV(t2), UAV(u0), UAV(u1)"

struct Matrix {
    uint weights;
    uint inputs;
    uint outputs;
    uint near;
    uint source;
    uint target;
    uint addend;
    uint first_output;
};

struct Part {
    uint skip_weights;
    uint skip_inputs;
    uint skip_at;
    uint skip_outputs;
    uint expand_weights;
    uint expand_inputs;
    uint expand_at;
    uint output_at;
};

cbuffer Shape : register(b0) {
    uint pass_count;
    uint level_count;
    uint total_outputs;
    uint expand_outputs;
    uint operations_at;
    uint scatter_at;
    uint2 _pad0;
    uint4 passes[16];
    uint4 levels[8];
    Matrix matrices[40];
    Part parts[8];
};

ByteAddressBuffer plan_buf : register(t0);
ByteAddressBuffer weights_buf : register(t1);
ByteAddressBuffer input_buf : register(t2);
RWByteAddressBuffer trunk_buf : register(u0);
RWByteAddressBuffer result_buf : register(u1);

groupshared uint16_t cells[2048];

half bits_to_half(uint16_t b) {
    return asfloat16(b);
}

uint16_t half_to_bits(half x) {
    return asuint16(x);
}

half flush_neg_zero(half x) {
    return (half_to_bits(x) == 0x8000u) ? half(0.0h) : x;
}

// Emulates hardware-accurate rounded sum of two half products using Knuth TwoSum
// with round-to-odd adjustment prior to fp16 truncation.
half fma_pair(half a0, half b0, half a1, half b1) {
    half prod1 = a1 * b1;
    precise float p0 = float(a0) * float(b0);
    precise float p1 = float(prod1);
    precise float s = p0 + p1;
    precise float v = s - p0;
    precise float t = s - v;
    precise float e = (p1 - v) + (p0 - t);
    uint bits = asuint(s);
    if (abs(e) > 0.0f && (bits & 1u) == 0u) {
        bits += ((e > 0.0f) != (s > 0.0f)) ? 0xFFFFFFFFu : 1u;
    }
    return half(asfloat(bits));
}

half dot4_h(half4 a, half4 w) {
    return fma_pair(a.z, w.z, a.w, w.w) + fma_pair(a.x, w.x, a.y, w.y);
}

half4 load_cell4(uint base, uint off, uint count) {
    half4 r = half4(0.0h, 0.0h, 0.0h, 0.0h);
    if (off + 0u < count) r.x = bits_to_half(cells[base + off + 0u]);
    if (off + 1u < count) r.y = bits_to_half(cells[base + off + 1u]);
    if (off + 2u < count) r.z = bits_to_half(cells[base + off + 2u]);
    if (off + 3u < count) r.w = bits_to_half(cells[base + off + 3u]);
    return r;
}

half4 load_weight4(Matrix m, uint row, uint off) {
    if (m.near != 0u) {
        uint addr = m.weights + ((m.inputs * row + off) << 1);
        return weights_buf.Load<half4>(addr);
    }
    half4 w = half4(0.0h, 0.0h, 0.0h, 0.0h);
    if (off + 0u < m.inputs) w.x = weights_buf.Load<half>(m.weights + ((m.outputs * (off + 0u) + row) << 1));
    if (off + 1u < m.inputs) w.y = weights_buf.Load<half>(m.weights + ((m.outputs * (off + 1u) + row) << 1));
    if (off + 2u < m.inputs) w.z = weights_buf.Load<half>(m.weights + ((m.outputs * (off + 2u) + row) << 1));
    if (off + 3u < m.inputs) w.w = weights_buf.Load<half>(m.weights + ((m.outputs * (off + 3u) + row) << 1));
    return w;
}

half eval_feature_op(uint kind, uint a, uint b) {
    if (kind == 0u) {
        return bits_to_half(input_buf.Load<uint16_t>(a << 1));
    }
    if (kind == 1u) {
        return bits_to_half(uint16_t(a));
    }
    half va = bits_to_half(cells[a]);
    if (kind == 2u) {
        half lo = (va == half(0.0h)) ? half(0.0h) : half(max(float(va), 0.0f));
        return (lo == half(1.0h)) ? half(1.0h) : half(min(float(lo), 1.0f));
    }
    half vb = bits_to_half(cells[b]);
    if (kind == 3u) {
        return half(float(vb) + float(va));
    }
    if (kind == 4u) {
        return half(float(va) - float(vb));
    }
    if (kind == 5u) {
        return half(float(vb) * float(va));
    }
    if (kind == 6u) {
        half inv = half(1.0h) / vb;
        return half(float(va) * float(inv));
    }
    if (kind == 8u) {
        return bits_to_half(cells[a] ^ uint16_t(0x8000u));
    }
    if (kind == 9u) {
        if (va == vb) {
            return bits_to_half(cells[a] | cells[b]);
        }
        return half(min(float(va), float(vb)));
    }
    if (kind == 10u) {
        if (va == vb) {
            return bits_to_half(cells[a] & cells[b]);
        }
        return half(max(float(va), float(vb)));
    }
    if (kind == 11u) {
        precise float k = f16tof32(12568u);
        precise float fa = float(va);
        half t = half(fa * k);
        precise float tr = float(half(trunc(float(t))));
        half r = half(mad(fa, k, -tr));
        precise float rf = (r == half(0.0h)) ? float(r) : (float(r) - round(float(r)));
        if (abs(rf) == 0.5f) {
            return half(0.0h);
        }
        precise float angle = rf * 6.2831854820251465f;
        return half(sin(angle));
    }
    return half(0.0h);
}

[RootSignature(CHAR_GRAPH_RS)]
[numthreads(256, 1, 1)]
void trunk_main(uint gtid : SV_GroupIndex) {
    [loop]
    for (uint p = 0u; p < pass_count; ++p) {
        uint4 pass_desc = passes[p];
        [loop]
        for (uint idx = gtid; idx < pass_desc.y; idx += 256u) {
            uint2 op = plan_buf.Load2(operations_at + ((pass_desc.x + idx) << 3));
            uint kind = op.x & 0xFFFFu;
            uint target = op.x >> 16;
            uint a = op.y & 0xFFFFu;
            uint b = op.y >> 16;
            uint16_t out_bits = half_to_bits(eval_feature_op(kind, a, b));
            if (kind == 2u) {
                trunk_buf.Store<uint16_t>(b << 1, out_bits);
            }
            cells[target] = out_bits;
        }
        GroupMemoryBarrierWithGroupSync();
    }

    [loop]
    for (uint l = 0u; l < level_count; ++l) {
        uint4 level_desc = levels[l];
        [loop]
        for (uint out_idx = gtid; out_idx < level_desc.z; out_idx += 256u) {
            uint chosen = level_desc.x;
            uint end = level_desc.x + level_desc.y;
            [loop]
            for (uint mi = level_desc.x + 1u; mi < end; ++mi) {
                if (out_idx >= matrices[mi].first_output) {
                    chosen = mi;
                }
            }
            Matrix m = matrices[chosen];
            uint row = out_idx - m.first_output;
            uint groups = (m.inputs + 3u) >> 2;
            half acc = half(0.0h);

            if (m.near != 0u) {
                half partials[4] = { half(0.0h), half(0.0h), half(0.0h), half(0.0h) };
                if (groups != 0u) {
                    uint last_blk = (groups - 1u) >> 3;
                    [loop]
                    for (uint blk = 0u; blk <= last_blk; ++blk) {
                        half vals[8];
                        [loop]
                        for (uint lane = 0u; lane < 8u; ++lane) {
                            uint g = (blk << 3) + lane;
                            half v = half(0.0h);
                            if (g < groups) {
                                uint off = g << 2;
                                v = dot4_h(load_cell4(m.source, off, m.inputs), load_weight4(m, row, off));
                            }
                            vals[lane] = v;
                        }
                        partials[blk & 3u] =
                            ((vals[0] + vals[1]) + (vals[2] + vals[3])) +
                            ((vals[4] + vals[5]) + (vals[6] + vals[7]));
                    }
                }
                acc = (partials[0] + partials[1]) + (partials[2] + partials[3]);
            } else {
                half vals[8];
                [loop]
                for (uint i = 0u; i < 8u; ++i) {
                    uint lane = reversebits(i) >> 29;
                    half v = half(0.0h);
                    if (lane < groups) {
                        uint off = lane << 2;
                        v = dot4_h(load_cell4(m.source, off, m.inputs), load_weight4(m, row, off));
                    }
                    [loop]
                    for (uint step = 32u; step > 0u; step -= 16u) {
                        uint g = lane | step;
                        if (g < groups) {
                            uint off = g << 2;
                            v = v + dot4_h(load_cell4(m.source, off, m.inputs), load_weight4(m, row, off));
                        }
                    }
                    if ((lane | 8u) < groups) {
                        uint off8 = (lane | 8u) << 2;
                        half t = dot4_h(load_cell4(m.source, off8, m.inputs), load_weight4(m, row, off8));
                        if ((lane | 24u) < groups) {
                            uint off24 = (lane | 24u) << 2;
                            t = t + dot4_h(load_cell4(m.source, off24, m.inputs), load_weight4(m, row, off24));
                        }
                        v = v + t;
                    }
                    vals[i] = v;
                }
                acc = ((vals[0] + vals[1]) + (vals[2] + vals[3])) +
                      ((vals[4] + vals[5]) + (vals[6] + vals[7]));
            }

            acc = flush_neg_zero(acc);
            if (m.addend != 0xFFFFu) {
                acc = acc + bits_to_half(cells[m.addend + row]);
            }
            if (m.target >= 0x8000u) {
                trunk_buf.Store<half>((m.target - 0x8000u + row) << 1, acc);
            } else {
                cells[m.target + row] = half_to_bits(acc);
            }
        }
        GroupMemoryBarrierWithGroupSync();
    }
}

half4 load_trunk4(uint base, uint off, uint count) {
    half4 r = half4(0.0h, 0.0h, 0.0h, 0.0h);
    if (off + 0u < count) r.x = trunk_buf.Load<half>((base + off + 0u) << 1);
    if (off + 1u < count) r.y = trunk_buf.Load<half>((base + off + 1u) << 1);
    if (off + 2u < count) r.z = trunk_buf.Load<half>((base + off + 2u) << 1);
    if (off + 3u < count) r.w = trunk_buf.Load<half>((base + off + 3u) << 1);
    return r;
}

half skip_dot4(Part p, uint row, uint off) {
    if (off >= p.skip_inputs) {
        return half(0.0h);
    }
    half4 a = load_trunk4(p.skip_at, off, p.skip_inputs);
    half4 w = half4(0.0h, 0.0h, 0.0h, 0.0h);
    if (off + 0u < p.skip_inputs) w.x = weights_buf.Load<half>(p.skip_weights + ((p.skip_outputs * (off + 0u) + row) << 1));
    if (off + 1u < p.skip_inputs) w.y = weights_buf.Load<half>(p.skip_weights + ((p.skip_outputs * (off + 1u) + row) << 1));
    if (off + 2u < p.skip_inputs) w.z = weights_buf.Load<half>(p.skip_weights + ((p.skip_outputs * (off + 2u) + row) << 1));
    if (off + 3u < p.skip_inputs) w.w = weights_buf.Load<half>(p.skip_weights + ((p.skip_outputs * (off + 3u) + row) << 1));
    return dot4_h(a, w);
}

half expand_dot4(Part p, uint row, uint off) {
    if (off >= p.expand_inputs) {
        return half(0.0h);
    }
    half4 a = load_trunk4(p.expand_at, off, p.expand_inputs);
    uint addr = p.expand_weights + ((p.expand_inputs * row + off) << 1);
    half4 w = weights_buf.Load<half4>(addr);
    return dot4_h(a, w);
}

[RootSignature(CHAR_GRAPH_RS)]
[numthreads(64, 1, 1)]
void wide_main(uint gid : SV_DispatchThreadID) {
    if (gid >= total_outputs) {
        return;
    }
    uint part_idx = min(gid / expand_outputs, 7u);
    Part p = parts[part_idx];
    uint row = gid - p.output_at;

    half s[8];
    [unroll]
    for (uint i = 0u; i < 8u; ++i) {
        half lo = skip_dot4(p, row, i << 2);
        half hi = skip_dot4(p, row, (i + 8u) << 2);
        s[i] = hi + lo;
    }
    half skip_val = ((s[0] + s[4]) + (s[2] + s[6])) + ((s[1] + s[5]) + (s[3] + s[7]));
    skip_val = flush_neg_zero(skip_val);

    half b[4] = { half(0.0h), half(0.0h), half(0.0h), half(0.0h) };
    [unroll]
    for (uint blk = 0u; blk < 4u; ++blk) {
        uint base_off = blk << 5;
        if (p.expand_inputs > base_off) {
            half g[8];
            [unroll]
            for (uint j = 0u; j < 8u; ++j) {
                g[j] = expand_dot4(p, row, base_off + (j << 2));
            }
            b[blk] = ((g[1] + g[0]) + (g[3] + g[2])) + ((g[5] + g[4]) + (g[7] + g[6]));
        }
    }
    half expand_val = flush_neg_zero((b[0] + b[1]) + (b[2] + b[3]));
    half out_val = half(float(skip_val) + float(expand_val));
    uint dst = plan_buf.Load<uint16_t>(scatter_at + (gid << 1));
    result_buf.Store<half>(dst << 1, out_val);
}
