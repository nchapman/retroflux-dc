// SPDX-License-Identifier: GPL-2.0-or-later
// One process per timed_voice case: no mixer or DSP state crosses cases.
#include "hw/aica/aica.h"
#include "hw/aica/aica_if.h"
#include "hw/aica/aica_mem.h"
#include "hw/aica/sgc_if.h"
#include "audio/audiostream.h"
#include "cfg/option.h"
#include "hw/gdrom/gdrom_if.h"
#include <cstdio>
#include <cstdlib>
#include <cstring>

settings_t settings;
config::Option<bool> config::DSPEnabled("", true);
config::Option<bool> config::VmuSound("", false);
RamRegion aica::aica_ram;
std::deque<u8> aica::midiSendBuffer;
template<> void aica::writeTimerAndIntReg<u16>(u32, u16) { std::abort(); }
void libCore_CDDA_Sector(s16 *sector) { std::memset(sector, 0, 2352); }
void GenericLog(LogTypes::LOG_LEVELS, LogTypes::LOG_TYPE, const char *, int, const char *, ...) {}
void fatal_error(const char *s, ...) { std::fprintf(stderr, "%s\n", s); std::abort(); }
void os_DebugBreak() { std::abort(); }

static bool emitted;
static void word(u16 v) {
    std::putchar(v & 255);
    std::putchar(v >> 8);
}
void WriteSample(s16 right, s16 left) {
    if (emitted) std::abort();
    emitted = true;
    word(left);
    word(right);
}

int main(int argc, char **argv) {
    if (argc != 2) return 2;
    struct Case { const char *name; u16 format, filter; };
    constexpr Case cases[] = {
        {"pcm16", 0, 32}, {"pcm8", 128, 32}, {"adpcm", 256, 32},
        {"stream", 384, 32}, {"noise", 1024, 32}, {"filter", 0, 8}, {"dsp", 256, 8},
    };
    const Case *voice = nullptr;
    for (const auto &c : cases)
        if (!std::strcmp(argv[1], c.name)) voice = &c;
    if (!voice) return 2;

    alignas(4) static u8 wave[1 << 21];
    settings.platform.system = DC_PLATFORM_DREAMCAST;
    ARAM_SIZE = sizeof wave;
    ARAM_MASK = sizeof wave - 1;
    aica::aica_ram.setRegion(wave, sizeof wave);
    aica::initMem();
    aica::sgc::init();
    for (int i = 0; i < 128; ++i) wave[i] = (57 * i + 89) ^ (i >> 4);
    auto put = aica::writeRegInternal<u16>;
    put(0x2800, 15);
    put(8, 3);
    put(12, 41);
    put(16, 31 | (22 << 6) | (25 << 11));
    put(20, 31 | (12 << 5));
    put(24, 0x36c);
    put(28, 0xfe74);
    put(36, 0xf05);
    put(40, voice->filter);
    put(44, 0x1d83);
    put(48, 0x1f00);
    put(52, 0x1c00);
    put(56, 0x1fff);
    put(60, 0x1ffe);
    put(64, 0x1c19);
    put(68, 0x1e1f);
    put(0, 0xc200 | voice->format);
    if (!std::strcmp(argv[1], "dsp")) {
        put(32, 0xf3);
        put(36, 0);
        put(0x3000, 0x4000);
        put(0x3404, 0xb180);
        put(0x3408, 2);
        put(0x3418, 0x1500);
        put(0x2014, 0xf0f);
    }
    for (int tick = 0; tick < 768; ++tick) {
        if (tick == 512) put(0, 0x8200 | voice->format);
        emitted = false;
        aica::sgc::AICA_Sample();
        if (!emitted) std::abort();
        word(aica::readRegInternal<u16>(0x2810));
        word(aica::readRegInternal<u16>(0x2814));
    }
    aica::sgc::term();
    return std::fflush(stdout) || std::ferror(stdout);
}
