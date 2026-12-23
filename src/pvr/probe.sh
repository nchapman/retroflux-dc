#!/usr/bin/env bash
# Build a temporary probe against the pinned machine sources, not an installed core.
set -euo pipefail
cd "$(dirname "$0")/../.."
root=$PWD
pin=6c97987589022eb883dcdc02c02ed69f1c44d247
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
git -C .retroflux/upstream archive "$pin" core | tar -x -C "$tmp"
cd "$tmp/core"
case $(uname) in
    Darwin) strip=-Wl,-dead_strip ;;
    Linux) strip=-Wl,--gc-sections ;;
    *) exit 1 ;;
esac
"${CXX:-clang++}" -std=c++17 -O2 -fno-strict-aliasing -fwrapv -ffunction-sections \
    -fdata-sections "$strip" -DNDEBUG -DTARGET_NO_REC -I. -Ideps -Ideps/xxHash \
    -Ideps/glm -Ideps/nowide/include -x c++ - -o "$tmp/probe" <<'CPP'
#include "hw/pvr/pvr_regs.cpp"
#include "hw/pvr/spg.cpp"
#include "hw/pvr/pvr_mem.cpp"
#include "rend/TexCache.cpp"
#include "rend/texconv.cpp"
#include "hw/pvr/ta.cpp"
#include "hw/pvr/ta_util.cpp"
void GenericLog(LogTypes::LOG_LEVELS, LogTypes::LOG_TYPE, const char*, int, const char*, ...) {}
settings_t settings;
Renderer *renderer = nullptr;
bool fb_dirty;
u32 fb_watch_addr_start, fb_watch_addr_end;
u32 sb_regs[0x540], irq;
void asic_RaiseInterrupt(HollyInterruptID id) { irq |= 1u << id; }
void sh4_sched_request(int, int) {}
u64 sh4_sched_now64() { return 0; }
u64 getTimeMs() { return 0; }
void maple_vblank() {}
void rend_vblank() {}
void rend_start_render() {}
void rend_swap_frame(u32) {}
void rend_set_fb_write_addr(u32) {}
void check_framebuffer_write() {}
TA_context context;
TA_context *ta_ctx;
tad_context ta_tad;
void SetCurrentTARC(u32) { ta_ctx=&context; }
void asic_RaiseInterruptBothCLX(HollyInterruptID id) { abort(); }
void ta_parse_reset() {}
void fatal_error(const char*, ...) { abort(); }
void os_DebugBreak() { abort(); }
int main() {
    static u8 mem[8<<20];
    settings.platform.vram_mask = sizeof(mem)-1;
    vram.setRegion(mem, sizeof(mem));
    Regs_Reset(true);
    CalculateSync();
    printf("reset %08x %08x %u\n",pvr_ReadReg(0),pvr_ReadReg(0xd8),Line_Cycles);
    for (int r: {4,8,0x50,0x60,0xc8,0x148,0x150}) {
        pvr_WriteReg(r,~0u);
        printf("%04x %08x\n",r,pvr_ReadReg(r));
    }
    pvr_WriteReg(0xd8,0x3001a); pvr_WriteReg(0xcc,0x20001); pvr_WriteReg(0xdc,0x30001);
    pvr_WriteReg(0xc8,0x2000); pvr_WriteReg(0xd0,16);
    for (int cycles: {199,1,600,200,600}) {
        irq=0;
        spg_line_sched(0,cycles,0,nullptr);
        printf("cycles %d %04x %02x\n",cycles,SPG_STATUS.full,irq);
    }
    u32 colors[8] = {0xff466888,0x00ff9933,0x77248ace,0xff9531cc,0xff0000ff,0x8800ff00,0x22ff0000,0x11223344};
    pvr_WriteReg(0xd0,0); pvr_WriteReg(0x50,0x400000);
    for (int mode=0;mode<7;mode++) {
        FB_W_CTRL_type ctrl; ctrl.full = 0x80aa00 | mode;
        WriteFramebuffer<2,1,0,3>(4,2,(u8*)colors,0x400000,ctrl,16,Rect({0,0},{4,2}));
        int fmt = mode==1 ? 1 : mode<4 ? 0 : mode==4 ? 2 : 3;
        int bytes = mode<4 ? 8 : mode==4 ? 12 : 16;
        pvr_WriteReg(0x44,(fmt<<2)|0x51); pvr_WriteReg(0x5c,((5-bytes/4)<<20)|1024|(bytes/4-1));
        FramebufferInfo info; info.update();
        PixelBuffer<u32> pixels; int w,h;
        ReadFramebuffer<BGRAPacker>(info,pixels,w,h);
        u32 hash=0;
        for (int i=0;i<w*h;i++) hash=hash*31+pixels.data()[i];
        printf("frame %d %d %d %08x %08x\n",mode,w,h,pvr_read32p<u32>(0x400000),hash);
    }
    memset(mem,0,1024);
    SQBuffer data[24];
    for (int i=0;i<768;i++) ((u8*)data)[i]=i*13+1;
    pvr_WriteReg(0x148,0); pvr_WriteReg(0x14c,1);
    int offset=0;
    for (int n: {2,10,12}) {
        irq=0;
        YUV_data(data+offset,n); offset+=n;
        u32 hash=0;
        for (int i=0;i<1024;i++) hash=hash*31+mem[i];
        printf("yuv %d %08x %02x\n",TA_YUV_TEX_CNT,hash,irq);
    }
    for (int i=0;i<4096;i++) mem[i]=i*13+1;
    vq_codebook=mem;
    using namespace directx;
    int num=0;
    for (TexConvFP32 convert : {tex1555_TW32, tex565_TW32, tex4444_TW32, texYUV422_TW,
                                tex1555_PL32, tex565_PL32, tex4444_PL32, texYUV422_PL,
                                tex1555_VQ32, tex565_VQ32, tex4444_VQ32, texYUV422_VQ}) {
        PixelBuffer<u32> pb; pb.init(16,8);
        convert(&pb,mem+(num>=8 ? 2048 : 0),16,8);
        u32 hash=0;
        for (int i=0;i<128;i++) hash=hash*31+pb.data()[i];
        printf("texture %d %08x\n",num++,hash);
    }
    alignas(32) u8 buffer[2048];
    ta_tad.Reset(buffer);
    pvr_WriteReg(0x144,0x80000000);
    for (int i=0;i<5;i++) {
        SQBuffer packets[4]{};
        ((u32*)&packets[0])[0]=0x80000018|(i<<24);
        ((u32*)&packets[1])[0]=0xe0000000;
        irq=0;
        ta_vtx_data(packets,3);
        printf("list %d %08x ",i,irq);
        ta_vtx_data32(packets+3);
        printf("%08x\n",irq);
    }
}
CPP
"$tmp/probe" > "$tmp/first"
"$tmp/probe" > "$tmp/second"
cmp "$tmp/first" "$tmp/second"
diff -u "$root/src/pvr/trace.txt" "$tmp/first"
echo "Flycast: $(wc -l < "$tmp/first") records matched on both runs"
