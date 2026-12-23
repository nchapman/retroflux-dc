//! Single-request BIOS GD server. Command completion is consumed by polling,
//! independent of the drive's packet interface and of DMA transfer callbacks.
use super::{Bus, Cpu, Disc, ERROR, Fault, audio::Audio, sectors, store};

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
enum State {
    Idle = 0,
    Busy = 1,
    Complete = 2,
    More = 3,
    Failed = ERROR,
}

const PIO_CHUNK: u32 = 0x10c;
const DMA_CHUNK: u32 = 0x106;

#[derive(Clone, Default)]
struct Stream {
    fad: u32,
    offset: u32,
    left: u32,
    total: u32,
}

#[derive(Clone)]
pub(super) struct Server {
    id: u32,
    next: u32,
    state: State,
    command: u32,
    args: [u32; 4],
    result: [u32; 4],
    current: u32,
    stream: Stream,
    callback: u32,
    argument: u32,
    dma_done: bool,
    deadline: u32,
    mode: [u32; 4],
    audio: Audio,
}

retroflux_state::state_tags!(crate::snapshot::Field,retroflux_state::Error,fn size, save,load;
 State {Idle=0,Busy=1,Complete=2,More=3,Failed=255});
crate::snapshot::record!(Stream {fad,offset,left,total}
 check |s| s.left<=s.total => crate::snapshot::invalid("GD remaining length"));
crate::snapshot::record!(Server {id,next,state,command,args,result,current,stream,callback,argument,dma_done,deadline,mode,audio}
 check |s| (s.state!=State::More || s.stream.offset<2048) && (s.deadline==0 || s.stream.total<=u32::MAX/2048) => crate::snapshot::invalid("GD transfer offset"));

impl Default for Server {
    fn default() -> Self {
        Self {
            id: ERROR,
            next: 2,
            state: State::Idle,
            command: 0,
            args: [0; 4],
            result: [0; 4],
            current: 0,
            stream: Stream::default(),
            callback: 0,
            argument: 0,
            dma_done: false,
            deadline: 0,
            mode: [0, 180, 0x19, 8],
            audio: Audio::default(),
        }
    }
}

fn words(bus: &mut impl Bus, addr: u32, values: &[u32]) -> Result<(), Fault> {
    for (i, &word) in values.iter().enumerate() {
        bus.write32(addr.wrapping_add(4 * i as u32), word)?;
    }
    Ok(())
}

impl Server {
    pub(super) fn call(
        &mut self,
        cpu: &mut Cpu,
        bus: &mut impl Bus,
        disc: &mut impl Disc,
    ) -> Result<(), Fault> {
        let (a, b, op) = (cpu.r[4], cpu.r[5], cpu.r[7]);
        if cpu.r[6] != 0 {
            if op == 0 {
                cpu.r[0] = 0;
            }
            return Ok(());
        }
        match op {
            0 => cpu.r[0] = self.enqueue(a, b, bus),
            1 => {
                // Some commands are polled with an unmapped result pointer.
                let _ = words(bus, b, &self.result);
                cpu.r[0] = self.poll(a);
            }
            2 if self.state == State::Busy
                || (self.state == State::More && self.command == PIO_CHUNK) =>
            {
                self.execute(cpu, bus, disc)?
            }
            3 => {
                *self = Self {
                    mode: self.mode,
                    audio: self.audio,
                    ..Self::default()
                }
            }
            4 => {
                let playing = self.state == State::More || self.audio.playing();
                words(bus, a, &[if playing { 3 } else { 1 }, 0x80])?;
                cpu.r[0] = 0;
            }
            5 | 11 => {
                self.callback = a;
                self.argument = b;
                cpu.r[0] = 0;
                if op == 5 {
                    if a != 0 && self.dma_done {
                        self.invoke(cpu);
                        self.dma_done = false;
                    }
                    disc.dma_irq(false);
                }
            }
            6 | 12 => {
                let dest = bus.read32(b)?;
                let size = bus.read32(b.wrapping_add(4))?;
                if self.state != State::More || size > self.stream.left || (op == 6 && size == 0) {
                    cpu.r[0] = ERROR;
                } else {
                    self.args[..2].copy_from_slice(&[dest, size]);
                    if op == 6 {
                        self.chunk(true, cpu, bus, disc)?;
                    } else {
                        self.command = PIO_CHUNK;
                    }
                    cpu.r[0] = 0;
                }
            }
            7 | 13 => {
                if op == 13 && self.state != State::More {
                    cpu.r[0] = ERROR;
                } else {
                    bus.write32(b, self.stream.left)?;
                    cpu.r[0] = u32::from(self.state != State::More);
                }
            }
            8 => {
                if a == self.id && matches!(self.state, State::Busy | State::More | State::Complete)
                {
                    self.stream.left = 0;
                    cpu.r[0] = 0;
                } else {
                    cpu.r[0] = ERROR;
                }
            }
            9 => {
                self.id = ERROR;
                self.state = State::Idle;
                self.deadline = 0;
            }
            10 => {
                // Flycast consumes all four words but reads remain 2048 bytes.
                for offset in [0, 4, 8, 12] {
                    bus.read32(a.wrapping_add(offset))?;
                }
                cpu.r[0] = 0;
            }
            _ => (),
        }
        Ok(())
    }

    fn enqueue(&mut self, code: u32, ptr: u32, bus: &mut impl Bus) -> u32 {
        if self.state != State::Idle {
            return 0;
        }
        // Parameterless calls can have garbage pointers, even across pages.
        self.args = std::array::from_fn(|i| {
            if ptr == 0 {
                0
            } else {
                bus.read32(ptr.wrapping_add(i as u32 * 4)).unwrap_or(0)
            }
        });
        if matches!(self.next, 0 | ERROR) {
            self.next = 1;
        }
        self.id = self.next;
        self.next += 1;
        self.state = State::Busy;
        self.command = code;
        self.result = [0; 4];
        self.stream = Stream::default();
        self.id
    }

    fn poll(&mut self, id: u32) -> u32 {
        match self.state {
            State::Idle | State::Busy => self.state as u32,
            _ if self.id != id => 0,
            State::More => {
                if self.stream.left == 0 {
                    self.state = State::Complete;
                    self.result[3] = 0;
                }
                if self.command == PIO_CHUNK { 1 } else { 3 }
            }
            done => {
                self.id = ERROR;
                self.state = State::Idle;
                done as u32
            }
        }
    }

    fn execute(
        &mut self,
        cpu: &mut Cpu,
        bus: &mut impl Bus,
        disc: &mut impl Disc,
    ) -> Result<(), Fault> {
        let [a, b, c, d] = self.args;
        let fad = a & 0xffffff;
        match self.command {
            0x10 => {
                let size = b.checked_mul(2048).ok_or(Fault::Read)?;
                sectors(bus, disc, fad, size, c)?;
                self.current = (fad + b).wrapping_sub(1);
                self.result[2] = size;
                self.audio.stop();
            }
            0x11 => {
                if self.deadline != 0 {
                    return Ok(());
                }
                b.checked_mul(2048).ok_or(Fault::Read)?;
                self.current = fad;
                self.audio.stop();
                if b != 0 {
                    // Regular DMA counts sectors. Split requests below count bytes.
                    self.stream = Stream {
                        fad,
                        offset: c,
                        left: b,
                        total: b,
                    };
                    self.deadline = delay(b);
                    return Ok(());
                }
            }
            0x13 => {
                let mut table = disc.toc(a == 1);
                for word in table.as_chunks_mut::<4>().0 {
                    word.reverse();
                }
                store(bus, b, &table)?;
            }
            0x14..=0x17 | 0x1b | 0x21 => self.audio.command(self.command, self.args, disc),
            0x18 => {
                self.callback = 0;
                self.stream.left = 0;
                self.audio.stop();
            }
            0x1c | 0x26 | 0x27 => {
                let total = b.checked_mul(2048).ok_or(Fault::Read)?;
                self.stream = Stream {
                    fad,
                    offset: 0,
                    left: total,
                    total,
                };
                self.state = State::More;
                if self.command == 0x1c {
                    self.result = [0, 0, 2048, u32::from(b > 0)];
                }
            }
            0x1e => {
                words(bus, a, &self.mode)?;
                self.result[2] = 10;
            }
            0x1f => {
                self.mode = [a & 255, b & 65535, c & 255, d & 255];
                self.result[2] = 10;
            }
            0x22 => {
                if self.audio.playing() {
                    self.current = self.audio.position(self.current);
                }
                let data = self.audio.subcode(disc, self.current, a);
                if b == u32::from(data[3]) {
                    store(bus, c, &data[..b as usize])?;
                    self.result[2] = b;
                } else {
                    self.state = State::Failed;
                    self.result[0] = 5;
                }
            }
            0x24 => {
                let status = self.audio.status(disc, self.current);
                for (addr, value) in self.args.into_iter().zip(status) {
                    bus.write32(addr, value)?;
                }
                self.result[2] = 10;
            }
            0x28 => store(bus, a, b"GDC Version 1.10 1999-03-31\x02")?,
            DMA_CHUNK | PIO_CHUNK => self.chunk(self.command == DMA_CHUNK, cpu, bus, disc)?,
            // GETTOC (old), REQ_SES and unrecognized commands complete without data.
            _ => (),
        }
        if self.state == State::Busy {
            self.state = State::Complete;
        }
        self.command = 0;
        Ok(())
    }

    fn invoke(&self, cpu: &mut Cpu) {
        if self.callback != 0 {
            cpu.r[4] = self.argument;
            cpu.pc = self.callback;
        }
    }

    fn chunk(
        &mut self,
        dma: bool,
        cpu: &mut Cpu,
        bus: &mut impl Bus,
        disc: &mut impl Disc,
    ) -> Result<(), Fault> {
        let stream = &mut self.stream;
        let mut dest = if dma {
            physical(self.args[0])
        } else {
            self.args[0]
        };
        let mut left = self.args[1].min(stream.left);
        let mut sector = [0; 2048];
        while left != 0 {
            disc.read_sector(stream.fad, &mut sector)?;
            let size = left.min(2048 - stream.offset);
            store(
                bus,
                dest,
                &sector[stream.offset as usize..(stream.offset + size) as usize],
            )?;
            stream.left -= size;
            stream.offset += size;
            if stream.offset == 2048 {
                stream.offset = 0;
                stream.fad += 1;
            }
            dest = dest.wrapping_add(size);
            left -= size;
        }
        if dma {
            self.result[2] = 2048;
            self.result[3] = u32::from(stream.left != 0);
            self.dma_done = true;
            if stream.left == 0 {
                self.state = State::Complete;
            }
            disc.dma_irq(true);
        } else {
            self.result[2] = stream.total - stream.left;
            self.result[3] = 0;
            self.invoke(cpu);
        }
        Ok(())
    }

    pub(super) fn advance(
        &mut self,
        mut cycles: u32,
        bus: &mut impl Bus,
        disc: &mut impl Disc,
    ) -> Result<(), Fault> {
        self.audio.advance(cycles);
        while self.deadline != 0 && cycles >= self.deadline {
            cycles -= self.deadline;
            let stream = &mut self.stream;
            let count = stream.left.min(5);
            sectors(bus, disc, stream.fad, count * 2048, physical(stream.offset))?;
            stream.fad += count;
            stream.offset = stream.offset.wrapping_add(count * 2048);
            stream.left -= count;
            self.current = stream.fad;
            self.result[2] = (stream.total - stream.left) * 2048;
            self.deadline = delay(stream.left);
            if stream.left == 0 {
                self.state = State::Complete;
                self.command = 0;
            }
        }
        self.deadline = self.deadline.saturating_sub(cycles);
        Ok(())
    }
}

fn delay(count: u32) -> u32 {
    if count > 5 { 1_000_000 } else { count * 4096 }
}

// Use the untranslated P2 window for physical DMA on the CPU bus.
fn physical(addr: u32) -> u32 {
    0xa000_0000 | (addr & 0x1fff_ffff)
}
