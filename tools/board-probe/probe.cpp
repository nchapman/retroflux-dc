// SPDX-License-Identifier: GPL-2.0-or-later
// Original device stimuli. All register handlers, arbitration, scheduling and
// transfers run in the pinned Flycast translation units, not this driver.
#include "emulator.h"
#include "cfg/option.h"
#include "hw/aica/aica_if.h"
#include "hw/holly/holly_intc.h"
#include "hw/holly/sb.h"
#include "hw/mem/addrspace.h"
#include "hw/pvr/pvr_mem.h"
#include "hw/pvr/pvr_sb_regs.h"
#include "hw/sh4/sh4_core.h"
#include "hw/sh4/sh4_interrupts.h"
#include "hw/sh4/sh4_mmr.h"
#include "hw/sh4/sh4_sched.h"
#include <cstdio>
#include <cstdlib>
#include <cstring>

// Select Flycast's fixed RTC epoch; never load or save host settings.
namespace config {
Option<bool> GGPOEnable("GGPO", true, "network");
bool loadBool(const std::string&, const std::string&, bool) { std::abort(); }
void saveBool(const std::string&, const std::string&, bool) { std::abort(); }
bool isTransient(const std::string&, const std::string&) { std::abort(); }
void deleteEntry(const std::string&, const std::string&) { std::abort(); }
}

u32 CCN[18], INTC[5], DMAC[17], RTC[16], TMU[12];
settings_t settings;
Emulator emu;
void Emulator::requestReset() { std::abort(); }
void TAWrite(u32, const SQBuffer *, u32) { std::abort(); }
void ta_vtx_data(const SQBuffer *, u32) { std::abort(); }
template<> void pvr_write32p<u32>(u32, u32) { std::abort(); }
void GenericLog(LogTypes::LOG_LEVELS, LogTypes::LOG_TYPE, const char *, int, const char *, ...) {}
void fatal_error(const char *s, ...) { std::fprintf(stderr, "%s\n", s); std::abort(); }
void os_DebugBreak() { std::abort(); }

static_assert(SH4_TIMESLICE == 448, "update the trace protocol before changing the slice");
static Sh4RCB storage;
alignas(256) static u8 ram[1 << 24], video[1 << 23], wave[1 << 21];
constexpr u32 R = 0xc000100, V = 0x4000200, W = 0x800300;
constexpr u32 A = 0x710000, C = 0xffc80000;
constexpr u32 D = 0xffa00000, I = 0xffd00000, T = 0xffd80000;

static void reset(const char *name) {
    std::printf("@%s\n", name);
    std::memset(ram, 0, sizeof ram);
    std::memset(video, 0, sizeof video);
    std::memset(wave, 0, sizeof wave);
    Sh4cntx = {};
    Sh4cntx.sr.MD = 1;
    Sh4cntx.cycle_counter = SH4_TIMESLICE;
    sh4_sched_reset(true);
    hollyRegs.reset();
    asic_reg_Reset(true);
    aica::sbReset(true);
    dmac.reset();
    intc.reset();
    rtc.reset();
    tmu.reset();
}

template<typename U = u32> static void put(u32 a, u32 v) {
    std::printf("w%zu %x %x\n", sizeof(U), a, v);
    if (a >> 16 == T >> 16) tmu.write<U>(a, v);
    else if (a >> 16 == C >> 16) rtc.write<U>(a, v);
    else if (a >> 16 == A >> 16) aica::writeRtcReg<U>(a, v);
    else if (a >> 16 == I >> 16) intc.write<U>(a, v);
    else if (a >> 16 == D >> 16) dmac.write<U>(a, v);
    else if (a >> 16 == 0x5f) sb_WriteMem(a, v);
    else addrspace::write32(a, v);
}

template<typename U = u32> static void get(u32 a) {
    u32 v;
    if (a >> 16 == T >> 16) v = tmu.read<U>(a);
    else if (a >> 16 == C >> 16) v = rtc.read<U>(a);
    else if (a >> 16 == A >> 16) v = aica::readRtcReg<U>(a);
    else if (a >> 16 == I >> 16) v = intc.read<U>(a);
    else if (a >> 16 == D >> 16) v = dmac.read<U>(a);
    else if (a >> 16 == 0x5f) v = sb_ReadMem(a);
    else v = addrspace::read32(a);
    std::printf("r%zu %x %x\n", sizeof(U), a, v);
}

// Observe actual exception selection, then restore an unblocked CPU so the
// next observation doesn't depend on a synthetic interrupt handler.
static void irq(bool advance = false) {
    auto before = Sh4cntx;
    bool taken = advance ? UpdateSystem_INTC() : UpdateINTC();

    before.sh4_sched_next = Sh4cntx.sh4_sched_next;
    Sh4cntx = before;
    // The first SR.IMASK suppressing every source is the winning level.
    unsigned level = 0;
    while (SRdecode()) {
        if (++level > 15) std::abort();
        Sh4cntx.sr.IMASK = level;
    }
    Sh4cntx.sr.IMASK = 0;
    SRdecode();
    std::printf("%s %x %x\n", advance ? "slice" : "irq", level, taken ? CCN_INTEVT : 0);
}

// Compress long runs only after verifying every slice is interrupt-free.
static void quiet(u32 slices) {
    for (u32 i = 0; i < slices; ++i)
        if (UpdateSystem_INTC()) std::abort();
    std::printf("quiet %x 0\n", slices);
}

static void clocks() {
    reset("sh4_rtc");
    for (int offset = 0; offset < 64; offset += 4) {
        if (offset == 28) {
            get<u16>(C + offset);
            put<u16>(C + offset, 0x2024);
            get<u16>(C + offset);
        } else {
            get<u8>(C + offset);
            put<u8>(C + offset, 0xff);
            get<u8>(C + offset);
        }
    }
    put<u16>(I + 4, 15);
    irq(true);
    get<u8>(C + 4);
    get<u8>(C + 60);

    reset("rtc_gate");
    aica::resetRtc(true);
    put<u16>(A + 8, 1);
    get<u16>(A + 8);
    put(A + 4, 0x1234abcd);
    get(A + 4);
    put<u16>(A + 4, 0xcdef);
    put(A, 0xface7654);
    put<u16>(A + 4, 0);
    put<u16>(A, 0);
    get(A);
    get(A + 4);
    get<u8>(A);
    get<u8>(A + 4);
    put<u8>(A + 8, 3);
    put<u8>(A + 4, 0x42);
    put<u8>(A + 8, 2);
    put<u8>(A, 0x67);
    get<u16>(A);
    get<u16>(A + 4);
    irq();

    reset("rtc_rollover");
    aica::resetRtc(true);
    put<u16>(I + 4, 15);
    put<u8>(C + 4, 0x59);
    put<u8>(C + 56, 0x99);
    put<u16>(A + 8, 1);
    put<u16>(A + 4, 0xffff);
    put<u16>(A, 3);
    for (u32 second : {1, 2}) {
        quiet(second * SH4_MAIN_CLOCK / SH4_TIMESLICE - sh4_sched_now64() / SH4_TIMESLICE);
        if (second == 2) {
            put<u16>(A + 8, 1);
            put<u16>(A + 4, 0xffff);
            put<u16>(A, 0xffff);
        }
        get<u16>(A);
        get<u16>(A + 4);
        irq(true);
        get<u16>(A);
        get<u16>(A + 4);
        get<u8>(C + 4);
        get<u8>(C + 56);
    }
}

static void timer(unsigned ch, u32 count, u32 reload, u16 control = 0x20) {
    put(T + 8 + ch * 12, reload);
    put(T + 12 + ch * 12, count);
    put<u16>(T + 16 + ch * 12, control);
}

static void timer_edges() {
    reset("rtc_spacing");
    put<u8>(C + 4, 0x56);
    put<u8>(C + 5, 0x12);
    get<u8>(C + 5);
    get<u8>(C + 4);
    get<u8>(C + 0x104);
    put<u16>(C + 0xff1c, 0x1999);
    get<u16>(C + 28);

    reset("timer_spacing");
    timer(0, 0, 64);
    put<u8>(T + 5, 1);
    get<u8>(T + 4);
    put<u8>(T + 0x104, 0xff);
    get<u8>(T + 4);
    irq(true);
    get(T + 0x10c);
    get<u16>(T + 16);

    reset("intc_spacing");
    put<u16>(I + 4, 0x7000);
    put<u16>(I + 6, 0x3000);
    get<u16>(I + 6);
    get<u16>(I + 0x104);
    put<u16>(T + 16, 0x120);
    irq();
    put<u16>(I + 0x104, 0);
    irq();

    reset("timer_zero_reload");
    put<u16>(I + 4, 0xf000);
    timer(0, 0, 0, 0);
    put<u8>(T + 4, 1);
    irq();
    irq(true);
    get(T + 12);
    get<u16>(T + 16);
    put<u8>(T + 4, 0);
    put<u16>(T + 16, 0x120);
    irq();
    put<u16>(T + 16, 0x100);
    irq();
    put<u16>(T + 16, 0x20);
    irq(true);
    put<u8>(T + 4, 1);
    for (int i = 0; i < 2; ++i) {
        irq(true);
        get(T + 12);
        put<u16>(T + 16, 0x20);
        irq();
    }

    reset("timer_reprogram");
    put<u16>(I + 4, 0x8700);
    timer(0, 2, 4, 0x23);
    timer(1, 1, 3, 0x24);
    put<u8>(T + 4, 3);
    for (int i = 0; i < 19; ++i) {
        irq(true);
        get(T + 12);
        get(T + 24);
        if (i == 2) put<u16>(T + 16, 0x22); // change divisor mid-count
        if (i == 3) {
            put(T + 8, 100);
            put(T + 12, 7);
            put<u16>(T + 16, 0x21);
            irq();
        }
        if (i == 5) put<u8>(T + 4, 2);
        if (i == 6) {
            put<u16>(T + 16, 0x21);
            irq();
        }
    }
    get<u16>(T + 28);
}

static void timers() {
    reset("dividers");
    put<u16>(I + 4, 0x5370);
    timer(0, 56, 40);
    timer(1, 14, 10, 0x21);
    timer(2, 7, 20, 0x22);
    put<u8>(T + 4, 7);
    for (u8 mask : {5, 7, 0}) {
        irq(true);
        for (int ch = 0; ch < 3; ++ch) get(T + 12 + ch * 12);
        put<u8>(T + 4, mask);
    }
    irq(true);
    get(T + 24);
    get(T + 36);

    reset("timer_priority");
    put<u16>(I + 4, 0x5920);
    for (int ch = 0; ch < 3; ++ch) timer(ch, 27, 96);
    put<u8>(T + 4, 7);
    irq();
    irq(true);
    for (int ch = 0; ch < 3; ++ch) get<u16>(T + 16 + ch * 12);
    put<u16>(I + 4, 0x2190);
    irq();
    for (int ch : {2, 0, 1}) {
        put<u16>(T + 16 + ch * 12, 32);
        irq();
    }

    reset("timer_tie");
    put<u16>(I + 4, 0x5550);
    for (int ch = 0; ch < 3; ++ch) timer(ch, 1, 100);
    put<u8>(T + 4, 7);
    irq(true);
    for (int ch : {2, 1, 0}) {
        put<u16>(T + 16 + ch * 12, 32);
        irq();
    }

    reset("timer_reload");
    put<u16>(I + 4, 0x7000);
    timer(0, 28, 50);
    put<u8>(T + 4, 1);
    for (int i = 0; i < 4; ++i) {
        irq(true);
        get<u16>(T + 16);
        get(T + 12);
        put<u16>(T + 16, 32);
    }

    reset("timer_overshoot");
    timer(0, 1, 4, 0);
    put<u8>(T + 4, 1);
    irq(true);
    get<u16>(T + 16);
    get(T + 12);
}

static void seed(u32 base, unsigned bytes) {
    for (unsigned i = 0; i < bytes; i += 4) put(base + i, 0x40302010 + i * 0x01010101);
}

static void inspect(u32 base, unsigned bytes) {
    for (unsigned i = 0; i < bytes; i += 4) get(base + i);
}

static void manual(unsigned channel, u32 dst, u32 count, u32 control) {
    u32 base = D + channel * 16;
    put(base, R);
    put(base + 4, dst);
    put(base + 8, count);
    put(base + 12, control);
    inspect(base, 16);
    irq();
}

static void transfers() {
    reset("manual_widths");
    seed(R, 32);
    put<u16>(I + 12, 0x900);
    put(D + 64, 1);
    manual(0, R + 40, 5, 0x5415); // byte
    manual(1, R + 54, 4, 0x9421); // decreasing halfword destination
    manual(2, R + 56, 3, 0x1401); // fixed 64-bit destination
    manual(3, R + 64, 1, 0x5441); // block
    inspect(R + 36, 64);

    reset("forward_overlap");
    seed(R, 24);
    put(D + 64, 1);
    manual(3, R + 4, 4, 0x5431);
    inspect(R, 24);

    reset("fixed_block");
    seed(R, 32);
    put(D + 64, 1);
    manual(1, R + 32, 1, 0x4441);
    inspect(R + 32, 32);

    reset("enable_last");
    seed(R, 4);
    manual(0, R + 4, 1, 0x5431);
    put(D + 64, 1);
    get(R + 4);
    inspect(D, 16);

    reset("dma_ack");
    put<u16>(I + 12, 0x900);
    put(D + 64, 1);
    manual(0, R + 4, 1, 0x5435);
    put(D + 12, 0);
    get(D + 12);
    irq();

    put(D + 12, 1); // DE without a manual request re-evaluates pending
    irq();

    reset("dma_tie");
    put<u16>(I + 12, 0x900);
    put(D + 64, 1);
    manual(0, R + 4, 1, 0x5435);
    manual(1, R + 8, 1, 0x5435);
    manual(2, R + 12, 1, 0x5435);
    manual(3, R + 16, 1, 0x5435);
    for (int ch : {3, 2, 1, 0}) {
        put(D + ch * 16 + 12, 1);
        irq();
    }
}

static void graphics() {
    reset("texture_then_pvr");
    seed(R, 32);
    put(D + 64, 0x8201);
    put(D + 32, R);
    put(D + 40, 1);
    put(SB_C2DSTAT_addr, 0x11000200);
    put(SB_C2DLEN_addr, 32);
    put(SB_C2DST_addr, 1);
    inspect(V, 32);
    inspect(D + 32, 16);
    inspect(SB_C2DSTAT_addr, 12);
    get(SB_ISTNRM_addr);
    irq();
    put(SB_IML4NRM_addr, 1 << 19);
    irq();
    put(SB_IML6NRM_addr, 1 << 11);
    put(SB_PDSTAP_addr, V);
    put(SB_PDSTAR_addr, R + 32);
    put(SB_PDLEN_addr, 32);
    put(SB_PDDIR_addr, 1);
    put(SB_PDST_addr, 1);
    inspect(R + 32, 32);
    inspect(D, 16);
    get(SB_PDST_addr);
    get(SB_ISTNRM_addr);
    irq();
    for (int bit : {11, 19}) {
        put(SB_ISTNRM_addr, 1 << bit);
        get(SB_ISTNRM_addr);
        irq();
    }

    reset("invalid_texture_source");
    put(D + 64, 0x8201);
    put(D + 32, V);
    put(SB_IML2NRM_addr, 1 << 19);
    put(SB_C2DSTAT_addr, 0x11000200);
    put(SB_C2DLEN_addr, 32);
    put(SB_C2DST_addr, 1);
    get(D + 64);
    inspect(SB_C2DSTAT_addr, 12);
    get(SB_ISTNRM_addr);
    irq();
}

static void sound(u32 length, bool reverse = false) {
    put(SB_IML6NRM_addr, 1 << 15);
    put(SB_ADSTAG_addr, W);
    put(SB_ADSTAR_addr, R);
    put(SB_ADLEN_addr, length);
    put(SB_ADDIR_addr, reverse);
    put(SB_ADEN_addr, 1);
    put(SB_ADST_addr, 1);
    irq();
}

static void pending_order() {
    reset("pending_remap");
    put(D + 64, 1);
    manual(3, R + 4, 1, 0x5435);
    timer(2, 1, 100);
    put<u8>(T + 4, 4);
    sound(160);
    irq(true);
    get<u16>(T + 40);
    put<u16>(I + 4, 0x40);
    irq();
    irq(true);
    get(SB_ISTNRM_addr);
    put<u16>(I + 12, 0x600);
    irq();
    put<u16>(I + 4, 0x60);
    irq();
    put<u16>(I + 12, 0x700);
    irq();
    put<u16>(I + 12, 0);
    irq();
    put<u16>(T + 40, 0x100);
    irq();
    put(SB_IML4NRM_addr, 1 << 15);
    put(SB_IML2NRM_addr, 1 << 15);
    put(SB_IML6NRM_addr, 0);
    irq();
    put(SB_IML4NRM_addr, 0);
    irq();
    put<u16>(I + 12, 0x200);
    irq();
    put<u16>(T + 40, 0x120);
    irq();
    put(SB_ISTNRM_addr, 1 << 15);
    irq();
    put<u16>(T + 40, 0x20);
    irq();
    put(D + 60, 1);
    irq();
}

static void audio() {
    reset("timer_and_sound");
    put<u16>(I + 4, 0x7000);
    timer(0, 55, 64);
    put<u8>(T + 4, 1);
    seed(R, 160);
    sound(0x800000a0);
    inspect(W, 160);
    get(SB_ADST_addr);
    irq(true);
    get(SB_ISTNRM_addr);
    irq(true);
    get(SB_ISTNRM_addr);
    get<u16>(T + 16);
    put<u16>(T + 16, 32);
    irq();
    put(SB_ISTNRM_addr, 1 << 15);
    irq();
    inspect(SB_ADSTAG_addr, 32);

    reset("three_way_tie");
    put<u16>(I + 4, 0x6000);
    put<u16>(I + 12, 0x600);
    put(D + 64, 1);
    timer(0, 40, 92);
    put<u8>(T + 4, 1);
    sound(160);
    irq(true);
    manual(1, R + 4, 1, 0x5435);
    irq(true);
    get(SB_ISTNRM_addr);
    put<u16>(T + 16, 32);
    irq();
    put(D + 28, 1);
    irq();
    put(SB_ISTNRM_addr, 1 << 15);
    irq();

    reset("sound_pending_read");
    seed(W, 128);
    sound(128, true);
    inspect(R, 128);
    get(SB_ISTNRM_addr);
    get(SB_ADST_addr);
    get(SB_ADST_addr);
    put(SB_ISTNRM_addr, 1 << 15);
    get(SB_ADST_addr);
    irq();

    reset("sound_slice_boundary");
    sound(224);
    for (int i = 0; i < 3; ++i) {
        irq(true);
        get(SB_ISTNRM_addr);
        get(SB_ADLEN_addr);
    }
}

int main() {
    p_sh4rcb = &storage;
    settings.platform.system = DC_PLATFORM_DREAMCAST;
    settings.platform.ram_size = sizeof ram;
    settings.platform.ram_mask = sizeof ram - 1;
    addrspace::mapBlock(ram, 0xc, 0xc, sizeof ram - 1);
    addrspace::mapBlock(video, 4, 4, sizeof video - 1);
    addrspace::mapBlock(video, 0xa4, 0xa4, sizeof video - 1);
    addrspace::mapBlock(wave, 0, 0, sizeof wave - 1);
    // mem_Init registers area 0 (G2) before the on-chip timers.
    hollyRegs.init();
    asic_reg_Init();
    pvr_sb_Init();
    aica::sbInit();
    dmac.init();
    intc.init();
    rtc.init();
    tmu.init();
    clocks();
    timers();
    timer_edges();
    transfers();
    graphics();
    audio();
    pending_order();
}
