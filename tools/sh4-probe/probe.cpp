// SPDX-License-Identifier: GPL-2.0-or-later
// Standalone test bus for Flycast. No CPU dispatch or instruction semantics here.
#include "hw/sh4/sh4_core.h"
#include "hw/sh4/sh4_cycles.h"
#include "hw/sh4/sh4_interpreter.h"
#include "hw/sh4/sh4_mem.h"
#include "hw/sh4/sh4_mmr.h"
#include "hw/sh4/modules/mmu.h"
#include "hw/sh4/sh4_interrupts.h"
#include "hw/mem/addrspace.h"
#include <array>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <vector>

u32 CCN[18], INTC[5];
settings_t settings;
RamRegion mem_b;
void SetMemoryHandlers() { std::abort(); }
void setSqwHandler() { std::abort(); }
u8 *GetMemPtr(u32, u32) { std::abort(); }
// Fault-only MMU cases must never reach physical memory.
template<> u32 addrspace::readt<u32>(u32) { std::abort(); }
template<> void addrspace::writet<u32>(u32, u32) { std::abort(); }
void sh4_sched_tick(int) { std::abort(); }
void reios_trap(Sh4Context *, u32) { std::abort(); }
void GenericLog(LogTypes::LOG_LEVELS, LogTypes::LOG_TYPE, const char *, int, const char *, ...) {}
void fatal_error(const char *s, ...) { std::fprintf(stderr, "%s\n", s); std::abort(); }
void os_DebugBreak() { std::abort(); }

constexpr u32 base = 0x8c000000;
constexpr u32 data = base + 0x800;
static std::array<u8, 4096> ram;
static u8 *access(u32 addr, size_t size) {
    if (addr - base > ram.size() - size || addr % size) {
        std::fprintf(stderr, "Bad probe access %08x/%zu\n", addr, size);
        std::abort();
    }
    return ram.data() + (addr - base);
}

template<typename T> static T load(u32 addr) {
    T value;
    std::memcpy(&value, access(addr, sizeof(T)), sizeof(T));
    return value;
}

template<typename T> static T readBus(u32 addr) {
    T value = load<T>(addr);
    std::printf(" r%zu:%x:%llx", sizeof(T), addr, (unsigned long long)value);
    return value;
}

template<typename T> static void writeBus(u32 addr, T value) {
    std::memcpy(access(addr, sizeof(T)), &value, sizeof(T));
    std::printf(" w%zu:%x:%llx", sizeof(T), addr, (unsigned long long)value);
}

ReadMem16Func IReadMem16 = load<u16>;
ReadMem8Func ReadMem8 = readBus<u8>;
ReadMem16Func ReadMem16 = readBus<u16>;
ReadMem32Func ReadMem32 = readBus<u32>;
ReadMem64Func ReadMem64 = readBus<u64>;
WriteMem8Func WriteMem8 = writeBus<u8>;
WriteMem16Func WriteMem16 = writeBus<u16>;
WriteMem32Func WriteMem32 = writeBus<u32>;
WriteMem64Func WriteMem64 = writeBus<u64>;

static Sh4RCB storage;
static Sh4Interpreter cpu;

// Capture the complete visible register file, including inactive banks. Delta
// compression is lossless: an omitted register must still compare unchanged.
struct State {
    Sh4Context c;
    u32 event, tra, intevt, tea, pteh;
};

static State capture() {
    return {*cpu.getContext(), CCN_EXPEVT, CCN_TRA, CCN_INTEVT, CCN_TEA, CCN_PTEH.reg_data};
}

static void delta(State before, State after) {
    auto field = [](const char *name, u32 a, u32 b) {
        if (a != b) std::printf(" %s=%x", name, b);
    };
    auto &a = before.c;
    auto &b = after.c;
    std::printf(" pc=%x", b.pc);
    field("sr", a.sr.getFull(), b.sr.getFull());
    field("fpscr", a.fpscr.full, b.fpscr.full);
    field("fpul", a.fpul, b.fpul);
    field("pr", a.pr, b.pr);
    field("mach", a.mac.h, b.mac.h);
    field("macl", a.mac.l, b.mac.l);
    field("gbr", a.gbr, b.gbr);
    field("vbr", a.vbr, b.vbr);
    field("ssr", a.ssr, b.ssr);
    field("spc", a.spc, b.spc);
    field("sgr", a.sgr, b.sgr);
    field("dbr", a.dbr, b.dbr);
    field("expevt", before.event, after.event);
    field("tra", before.tra, after.tra);
    field("intevt", before.intevt, after.intevt);
    field("tea", before.tea, after.tea);
    field("pteh", before.pteh, after.pteh);
    for (int i = 0; i < 16; ++i) {
        auto reg = [i](const char *name, u32 old, u32 value) {
            if (old != value) std::printf(" %s%d=%x", name, i, value);
        };
        reg("r", a.r[i], b.r[i]);
        if (i < 8) reg("b", a.r_bank[i], b.r_bank[i]);
        reg("f", a.fr_hex(i), b.fr_hex(i));
        reg("x", a.xd_hex(i / 2) >> (32 * (i % 2)), b.xd_hex(i / 2) >> (32 * (i % 2)));
    }
    std::puts("");
}

static Sh4Context &reset(u32 sr = 0x40000000, u32 fpscr = 0) {
    cpu.Reset(true);
    ram.fill(0);
    std::memset(CCN, 0, sizeof(CCN));
    std::memset(INTC, 0, sizeof(INTC));
    interrupts_reset();
    mmuOn = false;
    ReadMem32 = readBus<u32>;
    WriteMem32 = writeBus<u32>;
    auto &c = *cpu.getContext();
    c.pc = base;
    c.sr.setFull(sr);
    UpdateSR();
    c.fpscr.full = fpscr;
    Sh4Context::UpdateFPSCR(&c);
    return c;
}

static void begin(const std::string &name, const std::vector<u16> &words) {
    auto bytes = 2 * words.size();
    if (bytes > ram.size()) std::abort();
    std::memcpy(ram.data(), words.data(), bytes);
    std::printf("@%s", name.c_str());
    for (u16 op : words) std::printf(" %04x", op);
    std::printf("\n=");
    if (mmuOn) std::printf(" at=1");
    delta({}, capture());
}

static void finish(const State &before) {
    auto after = capture();
    int cycles = before.c.cycle_counter - after.c.cycle_counter;
    if (cycles < 0 || cycles % 8) std::abort();
    std::printf(" ticks=%x", unsigned(cycles / 8));
    delta(before, after);
}

static void step() {
    auto before = capture();
    u32 pc = before.c.pc;
    std::printf("%x %04x", pc, load<u16>(pc));
    cpu.Step();
    finish(before);
}

static void run(const std::string &name, const std::vector<u16> &words, size_t steps = 0) {
    begin(name, words);
    for (size_t i = 0; i < (steps ? steps : words.size()); ++i) {
        if (cpu.getContext()->pc - base >= words.size() * 2 || CCN_EXPEVT) std::abort();
        step();
    }
}

static void poll(u32 lines, u16 ipra = 0) {
    constexpr InterruptID sources[] = {sh4_IRL_9, sh4_IRL_11, sh4_IRL_13,
        sh4_TMU0_TUNI0, sh4_TMU1_TUNI1, sh4_TMU2_TUNI2};
    auto before = capture();
    std::printf("! %x %x", lines, ipra);
    INTC_IPRA.reg_data = ipra;
    SIIDRebuild();
    for (unsigned i = 0; i < 6; ++i) InterruptPend(sources[i], lines & (1u << i));
    UpdateINTC();
    finish(before);
}

static void irqStart(const std::string &name, u32 sr) {
    auto &c = reset(sr);
    c.vbr = base + 8 - 0x600;
    c.r[15] = data;
    c.r[8] = 0x40000001;
    for (unsigned i = 0; i < 8; ++i) {
        c.r[i] = 0x100 + i;
        c.r_bank[i] = 0x200 + i;
    }
    // LDC R8,SR can unmask a pending source. Handler touches the bank,
    // then saves the restored status in the RTE slot.
    begin(name, {0x480e,0x7101,0x0009,0x0009,0x7001,0x002b,0x0202});
}

static void interrupts() {
    for (unsigned lines : {1, 2, 4, 3, 6, 7}) {
        for (unsigned mask : {0, 2, 4, 6, 15}) {
            irqStart("irl" + std::to_string(lines) + "-" + std::to_string(mask),
                0x40000001 | (mask << 4));
            poll(lines);
        }
    }
    for (u32 sr : {1u, 0x40000001u, 0x60000001u, 0x70000001u, 0x40000061u}) {
        irqStart("irq-return" + std::to_string(sr), sr);
        poll(1);
        if (cpu.getContext()->pc == base) step(); // LDC unmasks IRL9
        step(); // handler
        poll(2); // blocked until RTE
        step(); // RTE immediately re-enters for IRL11
        poll(0);
        step();
        step();
        step();
    }
    irqStart("tmu-reprioritize", 0x40000040);
    poll(0x18, 0x5600);
    step();
    poll(0x18, 0x6500); // swap priorities while both sources remain pending
    step();
    step();
    poll(0x18, 0x4400); // both now masked by the returning SR
    step();
    poll(0);
    step();
    for (unsigned channel = 0; channel < 3; ++channel) {
        for (unsigned level = 0; level < 16; ++level) {
            irqStart("tmu" + std::to_string(channel) + "-" + std::to_string(level), 0x40000030);
            poll(8 << channel, level << (12 - channel * 4));
        }
    }
    for (unsigned ipra : {0x1230, 0x7890, 0xfed0, 0x8f80}) {
        irqStart("priority" + std::to_string(ipra), 0x40000000);
        poll(0x3f, ipra);
    }
    irqStart("tie-irl9-tmu0", 0x40000000);
    poll(0x09, 0x6000);
    irqStart("tie-tmu0-tmu1", 0x40000000);
    poll(0x18, 0x9900);
    irqStart("tie-all", 0x40000000);
    poll(0x3f, 0x6660);
    irqStart("tie-timers", 0x40000000);
    poll(0x3f, 0x9990);
}

static void trapReturn() {
    auto &c = reset(0x40000031);
    c.vbr = base + 4 - 0x100;
    c.r[0] = 0x12;
    c.r_bank[0] = 0x34;
    c.r[15] = data;
    begin("trap-return", {0xc37f,0x7001,0x7002,0x002b,0x0102});
    step(); // TRAPA saves the next PC, unlike a retryable fault
    step();
    step();
    step();
}

static void addresses() {
    // P3 is translated but cannot trigger the WinCE userspace page walker.
    for (u32 addr : {data + 1, 0xd2345678u}) {
        for (u16 op : {0x6216, 0x2126}) { // post-increment load, pre-decrement store
            for (bool slot : {false, true}) {
                auto &c = reset();
                c.r[1] = addr + (op == 0x2126 ? 4 : 0);
                c.r[2] = 0xabcdef12;
                c.vbr = base + 0x200;
                c.r[15] = data;
                mmuOn = true;
                CCN_MMUCR.AT = 1;
                CCN_PTEH.ASID = 0xa5;
                ReadMem32 = mmu_ReadMem<u32>;
                WriteMem32 = mmu_WriteMem<u32>;
                run("address" + std::to_string(addr) + "-" + std::to_string(op)
                    + (slot ? "-slot" : ""), {u16(slot ? 0xb000 : 0x0009), op}, slot ? 1 : 2);
            }
        }
    }
}

static void integer() {
    constexpr u32 edges[] = {0, 1, ~0u, 0x80000000, 0x7fffffff, 0x8000, 0xffff8000,
        0x7fff, 0x80, 0xffffff80, 31, 32, -32u, -31u, 0xaaaaaaaa, 0x55555555};
    u32 seed = 0x01234567;
    auto next = [&] { return seed = seed * 1664525 + 1013904223; };
    for (int i = 0; i < 32; ++i) {
        auto &c = reset(0x40000000 | (i & 1));
        c.r[1] = c.r[3] = i < 16 ? edges[(i * 7 + 3) % 16] : next();
        c.r[2] = i < 16 ? edges[i] : next();
        std::vector<u16> words;
        // Restore the destination between independent ops, but propagate flags.
        for (u16 op : {0x312c,0x312e,0x312f,0x3128,0x312a,0x312b,0x3120,0x3122,
                0x3123,0x3126,0x3127,0x2128,0x2129,0x212a,0x212b,0x212c,0x212d,
                0x412c,0x412d,0x4100,0x4101,0x4104,0x4105,0x4108,0x4109,0x4110,
                0x4111,0x4115,0x4118,0x4119,0x4120,0x4121,0x4124,0x4125,0x4128,0x4129}) {
            words.push_back(op);
            words.push_back(0x6133);
        }
        words.insert(words.end(), {0x6127,0x6128,0x6129,0x612a,0x612b,0x612c,0x612d,
            0x612e,0x612f,0x6133,0x0127,0x212e,0x212f,0x3125,0x312d,0x0028,0x2127});
        for (int j = 0; j < 8; ++j) words.push_back(0x3124);
        words.insert(words.end(), {0x0019,0x3124,0x311e,0x311a,0x611a,0x0129});
        run("alu" + std::to_string(i), words);
    }
    for (int i = 0; i < 16; ++i) {
        auto &c = reset(0x40000000 | (i & 1));
        c.r[1] = edges[i];
        c.r[2] = i & 2 ? ~0u : 1;
        c.r[3] = c.r[1];
        run("carry" + std::to_string(i), {0x312e,0x332a,0x312f,0x332b,0x4110,0x4125,0x4124});
    }
    reset();
    run("immediate", {0xe080,0x8880,0xc880,0xc97f,0xca55,0xcb80,0x70ff,0x707f,
        0x7080,0x0018,0x0058,0x0008,0x0048,0x0009,0x0000});
}

static void control() {
    for (int t : {0, 1}) {
        for (u16 op : {0x8901,0x8b01,0x8d01,0x8f01,0xa001,0xb001,0x0123,0x0103,
                0x420b,0x422b,0x000b}) {
            auto &c = reset(0x40000000 | t);
            c.r[1] = 2;
            c.r[2] = c.pr = base + 6;
            run("branch" + std::to_string(op) + "-" + std::to_string(t),
                {op,0x012a,0xe333,0x7401,0x7502}, 3);
        }
    }
    reset();
    run("loop", {0xe104,0x4110,0x8ffc,0x7203,0x7301}, 11);
    reset();
    run("call", {0xb002,0x022a,0xa003,0x7401,0x032a,0x000b,0x7501,0x7601}, 5);
    for (u16 op : {0x8980, 0x8d7f, 0xa800, 0xb7ff}) {
        reset(0x40000001);
        run("limit" + std::to_string(op), {op,0x7201}, 1);
    }
    auto &c = reset(0x70000000);
    c.ssr = 1;
    c.spc = base + 6;
    c.r_bank[2] = 0x1234;
    run("return", {0x002b,0x0202,0xffff,0x0329}, 2);
    for (u16 op : {0xc37f,0xffff,0xf09d,0xa000,0xb000}) {
        auto &fault = reset(op == 0xf09d || op == 0xb000 ? 0x40008001 : 0x40000001);
        fault.vbr = base + 0x400;
        fault.r[15] = data;
        fault.r[0] = 42;
        fault.r_bank[1] = 17;
        run("fault" + std::to_string(op), {op, u16(op == 0xb000 ? 0xf09d : 0xffff)}, 1);
    }
}

static void memory() {
    for (int i = 0; i < 3; ++i) {
        auto &c = reset();
        c.r[0] = 8;
        c.r[1] = c.r[4] = data;
        c.r[2] = 0xa5b680ff;
        c.r[5] = data + 32;
        // Byte/word/long, indexed, pre-decrement, post-increment, aliasing.
        std::vector<u16> words;
        for (u16 op : {0x2120,0x6310,0x0124,0x061c,0x2524,0x6754,0x2444,0x6444,0x6114})
            words.push_back(op + i);
        run("width" + std::to_string(1 << i), words);
    }
    auto &c = reset();
    c.r[0] = 0xcdef8099;
    c.r[1] = data;
    c.r[2] = data + 32;
    c.gbr = data + 256;
    run("disp", {0x801f,0x811f,0x110f,0x531f,0xc0ff,0xc1ff,0xc2ff,0x841f,0x851f,
        0xc4ff,0xc5ff,0xc6ff,0x421b,0x421b,0xe010,0xcc80,0xcf99,0xcd7f,0xce5a,0xcc80,0x01c3});
    reset();
    run("literal", {0x9104,0xd202,0xc702,0xd301,0x9401,0x0009,0x8123,0xfedc}, 5);
    auto &m = reset();
    m.r[1] = m.r[5] = m.r[7] = data;
    m.r[2] = m.r[6] = data + 4;
    m.r[3] = 0x8000ffff;
    m.r[4] = 0x12345678;
    m.mac.full = 0xffffffffull;
    run("mac", {0x2132,0x2242,0x012f,0x456f,0x077f,0x415f,0x422f});
    auto &slot = reset();
    slot.r[1] = data;
    slot.r[2] = 0x87654321;
    run("slot-store", {0xa001,0x2122,0xffff,0x6312}, 2);
}

static void systemRegisters() {
    auto &bank = reset();
    bank.r[1] = 0x12345678;
    bank.r[8] = 0x60000001;
    bank.r[9] = 0x40000002;
    bank.r[10] = data;
    run("banks", {0x418e,0x41fe,0x0282,0x03f2,0x480e,0x0102,0x490e,0x2a82,0x4a07});
    auto &c = reset();
    c.r[1] = 0xfeed8081;
    c.r[2] = 0x0037f001;
    c.r[15] = data;
    // Load, push, overwrite, pop, read back each system register.
    std::vector<u16> words;
    for (int special : {0, 1}) {
        for (int sel = 0; sel < 16; ++sel) {
            if (special ? (sel == 4 || (sel > 6 && sel < 15)) : (sel == 0 || (sel > 4 && sel < 8)))
                continue;
            int rn = special && sel == 6 ? 2 : 1;
            int field = sel << 4;
            words.push_back((special ? 0x400a : 0x400e) | (rn << 8) | field);
            words.push_back((special ? 0x4f02 : 0x4f03) | field);
            words.push_back((special ? 0x400a : 0x400e) | field);
            words.push_back((special ? 0x4f06 : 0x4f07) | field);
            words.push_back((special ? 0x030a : 0x0302) | field);
        }
    }
    run("system", words);
}

static void floating() {
    for (int i = 0; i < 16; ++i) {
        auto &c = reset(0x40000000, i / 8);
        c.fr[0] = -1.25f;
        c.fr[2] = (i % 8 + 1) * 1.125f;
        c.fr[4] = (i % 8 + 2) * 0.5f;
        c.fpul = i % 2 ? 0xfedcba98 : 0x1234567f;
        run("single" + std::to_string(i), {0xf62d,0xf63d,0xf240,0xf242,0xf241,0xf243,
            0xf244,0xf245,0xf22c,0xf26d,0xf27d,0xf24d,0xf25d,0xf24e,0xf21d,0xf30d,0xf38d,0xf39d});
        auto &d = reset(0x40000000, 0x80000 | (i / 8));
        d.setDR(1, 1.0000000000000002 + i % 8);
        d.setDR(2, 2.25 + i % 8);
        d.fpul = 0x80000001;
        run("double" + std::to_string(i), {0xf62d,0xf63d,0xf240,0xf242,0xf241,0xf243,
            0xf244,0xf245,0xf26d,0xf24d,0xf25d,0xf2bd,0xf8ad});
    }
    auto &fused = reset();
    fused.fr_hex(0) = 0x3f800001;
    fused.fr_hex(1) = 0x3f7ffffe;
    fused.fr[2] = -1;
    run("fused", {0xf21e});
    auto &v = reset();
    for (int i = 0; i < 16; ++i) {
        v.fr[i] = i - 6;
        v.xf[i] = (i % 5 == 0 ? 2 : i - 8);
    }
    run("vector", {0xf4ed,0xf1fd,0xf9fd,0xfbfd,0xf08d,0xfbfd});
    for (int angle : {0, 1, 0x1234, 0x4000, 0x8000, 0xdead, 0xffff}) {
        reset().fpul = angle;
        run("angle" + std::to_string(angle), {0xf2fd});
    }
    for (int size : {0, 1}) {
        auto &c = reset(0x40000000, size << 20);
        c.r[0] = 16;
        c.r[1] = data;
        c.r[2] = data + 32;
        c.fr[4] = 1.5f;
        c.fr[5] = -2.5f;
        c.xf[4] = -0.25f;
        c.xf[5] = 1.75f;
        run("fmov" + std::to_string(size), {0xf14a,0xf618,0xf157,0xf716,0xf25b,0xf829,
            0xfa4c,0xfb4c,0xfc5c,0xfd5c,0xf319,0xf3fd,0xfbfd});
    }
}

// Ratio-one decoder accounting (dyna/decoder.cpp), independent of Step().
static void blockCosts() {
    Sh4Cycles timing;
    for (const std::vector<u16>& block : std::vector<std::vector<u16>>{
             {0x6212, 0xaffd, 0x0009}, {0x6212, 0xaffd, 0x0009},
             {0x6212, 0x8bfc}, {0x6212, 0x8ffc, 0x7301},
             {0x6212, 0x6312, 0x6412, 0x6512, 0x000b, 0x0009}}) {
        timing.reset();
        int cycles = 0;
        for (auto op : block) {
            std::printf("%04x ", op);
            cycles += timing.countCycles(op);
        }
        std::printf("cycles=%d\n", cycles);
    }
}

int main(int argc, char **argv) {
    const u16 little = 1;
    if (*reinterpret_cast<const u8 *>(&little) != 1) std::abort();
    p_sh4rcb = &storage;
    cpu.Init();
    if (argc == 2 && std::strcmp(argv[1], "--blocks") == 0) {
        blockCosts();
        return 0;
    }
    integer();
    control();
    memory();
    systemRegisters();
    floating();
    trapReturn();
    addresses();
    interrupts();
}
