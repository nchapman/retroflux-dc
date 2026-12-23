// SPDX-License-Identifier: GPL-2.0-or-later
// Boundary adapters only: Flycast owns the ARM, interrupt controller, timers and mixer.
#include "audio/audiostream.h"
#include "cfg/option.h"
#include "hw/aica/aica.h"
#include "hw/aica/aica_if.h"
#include "hw/aica/aica_mem.h"
#include "hw/aica/sgc_if.h"
#include "hw/arm7/arm7.h"
#include "hw/arm7/arm_mem.h"
#include "hw/gdrom/gdrom_if.h"
#include "hw/holly/holly_intc.h"
#include "hw/holly/sb.h"
#include <cstdio>
#include <cstdlib>
#include <cstring>

settings_t settings;
config::Option<bool> config::DSPEnabled("", true);
config::Option<bool> config::VmuSound("", false);
void libCore_CDDA_Sector(s16 *sector) { std::memset(sector, 0, 2352); }
void GenericLog(LogTypes::LOG_LEVELS, LogTypes::LOG_TYPE, const char *, int, const char *, ...) {}
void fatal_error(const char *s, ...) { std::fprintf(stderr, "%s\n", s); std::abort(); }
void os_DebugBreak() { std::abort(); }

u32 sb_regs[0x540];
constexpr u32 spu = 1u << (holly_SPU_IRQ & 31);
void asic_RaiseInterrupt(HollyInterruptID id) {
    if (id != holly_SPU_IRQ) std::abort();
    SB_ISTEXT |= spu;
}
void asic_CancelInterrupt(HollyInterruptID id) {
    if (id != holly_SPU_IRQ) std::abort();
    SB_ISTEXT &= ~spu;
}

static unsigned pairs;
static s16 pcm[2];
void WriteSample(s16 right, s16 left) {
    ++pairs;
    pcm[0] = left;
    pcm[1] = right;
}

int main() {
    using namespace aica;
    alignas(4) static u8 wave[1 << 21];
    settings.platform.system = DC_PLATFORM_DREAMCAST;
    ARAM_SIZE = sizeof wave;
    ARAM_MASK = sizeof wave - 1;
    aica_ram.setRegion(wave, sizeof wave);
    initMem();
    sgc::init();
    for (unsigned i = 0; i < 3; ++i) timers[i].Init(aica_reg, i);
    arm::init();

    char line[256];
    unsigned offset = 0;
    while (std::fgets(line, sizeof line, stdin)) {
        unsigned opcode;
        if (offset >= 0x400 || std::sscanf(line, "%x", &opcode) != 1) return 2;
        std::memcpy(wave + offset, &opcode, 4);
        offset += 4;
    }
    if (std::ferror(stdin)) return 2;
    for (unsigned i = 0; i < 64; ++i) wave[0x800 + i] = i * 73 + 19;
    for (unsigned tick = 0; tick < 384; ++tick) {
        if (tick == 2) writeAicaReg<u8>(0x2c00, 0);
        if (tick % 16 == 1) {
            u32 commands[] = {(tick * 13) & 1023, 0xf00 | ((tick / 16 * 7) & 31),
                              0x31be8023u * tick};
            std::memcpy(wave + 0x400, commands, sizeof commands);
        }
        if (tick % 16 == 3) writeAicaReg<u16>(0x28bc, 64);
        if (tick % 16 == 5) writeAicaReg<u16>(0x28bc, 32);
        pairs = 0;
        arm::run(1);
        if (pairs != 1) return 3;
#if FEAT_AREC == DYNAREC_NONE
        int debt = arm::arm7ClockTicks;
#else
        int debt = -int(arm::arm_Reg[arm::CYCL_CNT].I);
#endif
        std::printf("%u %d %d %d %d %d", tick, pcm[0], pcm[1], debt,
                    arm::e68k_out, !!(SB_ISTEXT & spu));
        for (unsigned addr : {0x2890, 0x28a0, 0x28b8, 0x18, 0x24, 0x2810, 0x2814})
            std::printf(" %u", unsigned(readAicaReg<u16>(addr)));
        for (unsigned addr : {0x40c, 0x410, 0x414, 0x418, 0x80c}) {
            u32 word;
            std::memcpy(&word, wave + addr, 4);
            std::printf(" %u", word);
        }
        std::putchar('\n');
    }
    arm::term();
    sgc::term();
    return std::fflush(stdout) || std::ferror(stdout);
}
