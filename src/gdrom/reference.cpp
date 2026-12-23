// SPDX-License-Identifier: GPL-2.0-or-later
// Original ROM-free driver for the pinned Flycast implementation. Not part of
// Cargo builds. See docs/gdrom.md for the command and observation format.
#include "hw/gdrom/gdrom_if.h"
#include "hw/holly/holly_intc.h"
#include "imgread/common.h"
#include <cstdio>
#include <cstdlib>
#include <cstring>

extern Disc *disc;
static bool irq;
void GenericLog(LogTypes::LOG_LEVELS, LogTypes::LOG_TYPE, const char *, int, const char *, ...) {}
void fatal_error(const char *, ...) { std::abort(); }
void os_DebugBreak() { std::abort(); }
bool sh4_sched_is_scheduled(int) { return false; }
void asic_RaiseInterrupt(HollyInterruptID) { irq = true; }
void asic_CancelInterrupt(HollyInterruptID) { irq = false; }

struct Raw : TrackFile {
    bool Read(u32 fad, u8 *data, SectorFormat *fmt, u8 *, SubcodeFormat *) override {
        std::memset(data, 0, 2352);
        data[15] = fad == 45150 ? 1 : 2;
        std::memset(data + (data[15] == 1 ? 16 : 24), 1 + fad - 45150, 2048);
        *fmt = SECFMT_2352;
        return true;
    }
};

static void show() {
    std::printf("%u", unsigned(irq));
    for (u32 addr : {0x7018, 0x7084, 0x7088, 0x708c, 0x7090, 0x7094, 0x709c})
        std::printf(" %02x", ReadMem_gdrom(0x5f0000 + addr, 1));
    std::puts("");
}

static void packet(std::initializer_list<u16> in) {
    WriteMem_gdrom(0x5f709c, 0xa0, 1);
    for (u16 word : in)
        WriteMem_gdrom(0x5f7080, word, 2);
    show();
}

static void drain(int bytes) {
    u32 h = 0;
    for (int i = 0; i < bytes; i += 2)
        h = h * 33 + ReadMem_gdrom(0x5f7080, 2);
    std::printf("%08x ", h);
    show();
}

int main() {
    disc = new Disc();
    for (u32 i : {150, 151, 45150}) {
        Track t;
        t.StartFAD = i;
        t.EndFAD = i == 45150 ? 45182 : i;
        t.file = new Raw();
        t.CTRL = i == 151 ? 0 : 4;
        disc->tracks.push_back(t);
    }
    disc->FillGDSession();
    gd_setdisc();
    show();
    WriteMem_gdrom(0x5f709c, 8, 1);
    show();
    WriteMem_gdrom(0x5f709c, 0xa1, 1);
    show();
    drain(80);
    packet({0x114, 0x100, 0x98, 0, 0, 0});
    drain(408);
    packet({0x15, 2, 6, 0, 0, 0});
    drain(6);
    packet({0x2030, 0xb000, 0x5e, 0, 0, 33});
    drain(31 * 2048);
    drain(2 * 2048);
    packet({0x10, 0, 10, 0, 0, 0});
    drain(10);
    packet({0x40, 0, 100, 0, 0, 0});
    drain(100);
    packet({0xff, 0, 0, 0, 0, 0});
    packet({0x13, 0, 10, 0, 0, 0});
    drain(10);
    delete disc;
}
