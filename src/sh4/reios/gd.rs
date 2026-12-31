//! Single-request BIOS GD server. Command completion is consumed by polling,
//! independent of the drive's packet interface and of DMA transfer callbacks.
use super::{Bus, Cpu, ERROR, Fault, GdBus, sectors, sectors_to};

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
enum State {
    Idle = 0,
    Busy = 1,
    Complete = 2,
    More = 3,
    Failed = ERROR,
}

const READ_DMA: u32 = 0x11;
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
    /// One more than the cycles until DMA brings more sectors, or zero without any.
    deadline: u32,
    mode: [u32; 4],
}

retroflux_state::state_tags!(crate::snapshot::Field,retroflux_state::Error,fn size, save,load;
 State {Idle=0,Busy=1,Complete=2,More=3,Failed=255});
crate::snapshot::record!(Stream {fad,offset,left,total}
 check |s| s.left<=s.total => crate::snapshot::invalid("GD remaining length"));
crate::snapshot::record!(Server {id,next,state,command,args,result,current,stream,callback,argument,dma_done,deadline,mode}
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
        }
    }
}

fn words(bus: &mut impl Bus, addr: u32, values: &[u32]) -> Result<(), Fault> {
    for (i, &word) in values.iter().enumerate() {
        bus.write32(addr.wrapping_add(4 * i as u32), word)?;
    }
    Ok(())
}

/// All that a call does if it leaves the server as it is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Answer {
    pub r0: Option<u32>,
    /// Where to store the result of the command, and what that is.
    pub result: Option<(u32, [u32; 4])>,
}

impl Server {
    /// The answer to a poll, or to running the server when there is nothing
    /// to run. `None` for calls that change or observe anything else.
    pub(super) fn answer(&self, cpu: &Cpu) -> Option<Answer> {
        let r0 = match (cpu.r[6], cpu.r[7]) {
            (0, 1) => match self.state {
                State::Idle | State::Busy => self.state as u32,
                _ if self.id != cpu.r[4] => 0,
                State::More if self.stream.left != 0 => self.more(),
                _ => return None,
            },
            (0, 2) => {
                let runs = match self.state {
                    State::Busy => self.command != READ_DMA || self.deadline == 0,
                    State::More => self.command == PIO_CHUNK,
                    _ => false,
                };
                return (!runs).then(Answer::default);
            }
            _ => return None,
        };
        Some(Answer {
            r0: Some(r0),
            result: Some((cpu.r[5], self.result)),
        })
    }

    /// The status of a command that has more to transfer.
    fn more(&self) -> u32 {
        if self.command == PIO_CHUNK { 1 } else { 3 }
    }

    pub(super) fn call(&mut self, cpu: &mut Cpu, bus: &mut impl GdBus) -> Result<(), Fault> {
        if let Some(answer) = self.answer(cpu) {
            if let Some((addr, result)) = answer.result {
                // Some commands are polled with an unmapped result pointer.
                let _ = words(bus, addr, &result);
            }
            cpu.r[0] = answer.r0.unwrap_or(cpu.r[0]);
            return Ok(());
        }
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
                let _ = words(bus, b, &self.result);
                cpu.r[0] = self.finish();
            }
            2 => self.execute(cpu, bus)?,
            3 => {
                *self = Self {
                    mode: self.mode,
                    ..Self::default()
                }
            }
            4 => {
                let playing = self.state == State::More || bus.drive().unit_playing();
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
                    bus.dma_irq(false);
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
                        self.chunk(true, cpu, bus)?;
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

    /// The status of a command whose transfer or whole work is over, told
    /// once to its owner.
    fn finish(&mut self) -> u32 {
        if self.state == State::More {
            self.state = State::Complete;
            self.result[3] = 0;
            return self.more();
        }
        self.id = ERROR;
        std::mem::replace(&mut self.state, State::Idle) as u32
    }

    fn execute(&mut self, cpu: &mut Cpu, bus: &mut impl GdBus) -> Result<(), Fault> {
        let [a, b, c, d] = self.args;
        let fad = a & 0xffffff;
        match self.command {
            0x10 => {
                let size = b.checked_mul(2048).ok_or(Fault::Read)?;
                // A missing page ends the call, and the guest repeats it.
                if self.stream.total == 0 {
                    self.stream = Stream {
                        fad,
                        offset: c,
                        left: b,
                        total: b,
                    };
                }
                let stream = &mut self.stream;
                while stream.left != 0 {
                    sectors(bus, stream.fad, 2048, stream.offset)?;
                    stream.fad += 1;
                    stream.offset = stream.offset.wrapping_add(2048);
                    stream.left -= 1;
                }
                self.current = (fad + b).wrapping_sub(1);
                self.result[2] = size;
                bus.drive().hle_audio(self.command, self.args);
            }
            READ_DMA => {
                b.checked_mul(2048).ok_or(Fault::Read)?;
                self.current = fad;
                bus.drive().hle_audio(self.command, self.args);
                if b != 0 {
                    // Regular DMA counts sectors. Split requests below count bytes.
                    self.stream = Stream {
                        fad,
                        offset: c,
                        left: b,
                        total: b,
                    };
                    self.deadline = delay(b) + 1;
                    return Ok(());
                }
            }
            0x13 => {
                let mut table = bus.drive().toc(a == 1);
                for word in table.as_chunks_mut::<4>().0 {
                    word.reverse();
                }
                bus.write_all(b, &table)?;
            }
            0x14..=0x17 | 0x1b | 0x21 => bus.drive().hle_audio(self.command, self.args),
            0x18 => {
                self.callback = 0;
                self.stream.left = 0;
                bus.drive().hle_audio(self.command, self.args);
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
                let data = bus.drive().hle_subcode(&mut self.current, a);
                if b == u32::from(data[3]) {
                    bus.write_all(c, &data[..b as usize])?;
                    self.result[2] = b;
                } else {
                    self.state = State::Failed;
                    self.result[0] = 5;
                }
            }
            0x24 => {
                let status = bus.drive().hle_status(self.current);
                for (addr, value) in self.args.into_iter().zip(status) {
                    bus.write32(addr, value)?;
                }
                self.result[2] = 10;
            }
            0x28 => bus.write_all(a, b"GDC Version 1.10 1999-03-31\x02")?,
            DMA_CHUNK | PIO_CHUNK => self.chunk(self.command == DMA_CHUNK, cpu, bus)?,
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

    fn chunk(&mut self, dma: bool, cpu: &mut Cpu, bus: &mut impl GdBus) -> Result<(), Fault> {
        let stream = &mut self.stream;
        // The guest repeats a call that a missing page ended. Keep what is
        // left of it in the arguments, in step with the stream.
        let [dest, left, ..] = &mut self.args;
        *left = (*left).min(stream.left);
        let mut sector = [0; 2048];
        while *left != 0 {
            bus.read_sector(stream.fad, &mut sector)?;
            let size = (*left).min(2048 - stream.offset);
            let bytes = &sector[stream.offset as usize..(stream.offset + size) as usize];
            if dma {
                bus.dma_write(*dest, bytes)?;
            } else {
                bus.write_all(*dest, bytes)?;
            }
            stream.left -= size;
            stream.offset += size;
            if stream.offset == 2048 {
                stream.offset = 0;
                stream.fad += 1;
            }
            *dest = dest.wrapping_add(size);
            *left -= size;
        }
        if dma {
            self.result[2] = 2048;
            self.result[3] = u32::from(stream.left != 0);
            self.dma_done = true;
            if stream.left == 0 {
                self.state = State::Complete;
            }
            bus.dma_irq(true);
        } else {
            self.result[2] = stream.total - stream.left;
            self.result[3] = 0;
            self.invoke(cpu);
        }
        Ok(())
    }

    pub(super) fn cycles_to_dma(&self) -> u32 {
        self.deadline.checked_sub(1).unwrap_or(u32::MAX)
    }

    /// Bring what is due within some cycles, and just at the end of them only
    /// if the devices `dispatch` then.
    pub(super) fn advance(
        &mut self,
        mut cycles: u32,
        dispatch: bool,
        bus: &mut impl GdBus,
    ) -> Result<(), Fault> {
        loop {
            let left = self.cycles_to_dma();
            if left > cycles || left == cycles && !dispatch {
                break;
            }
            cycles -= left;
            let stream = &mut self.stream;
            let count = stream.left.min(5);
            sectors_to(
                bus,
                stream.fad,
                count * 2048,
                stream.offset,
                GdBus::dma_write,
            )?;
            stream.fad += count;
            stream.offset = stream.offset.wrapping_add(count * 2048);
            stream.left -= count;
            self.current = stream.fad;
            self.result[2] = (stream.total - stream.left) * 2048;
            if stream.left == 0 {
                bus.drive().hle_dma_complete();
                self.state = State::Complete;
                self.command = 0;
                self.deadline = 0;
            } else {
                self.deadline = delay(stream.left) + 1;
            }
        }
        self.deadline = self.deadline.saturating_sub(cycles);
        Ok(())
    }
}

fn delay(count: u32) -> u32 {
    if count > 5 { 1_000_000 } else { count * 4096 }
}
