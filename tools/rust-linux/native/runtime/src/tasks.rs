//! Each suspended Linux task retains its Rust call stack on a parked thread.
//! There is only one CPU. Moving the state through a channel gives the active
//! task exclusive access to RAM, the console and the open initrd.
use crate::{Error, host::State, vsock::Bus};
use rust_linux_kernel::{Instance, Wasm2RsTrap};
use std::sync::{Arc, atomic::Ordering};
use std::{
    collections::HashMap,
    mem,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::mpsc::{Sender, channel},
    thread,
    time::Instant,
};

const MAX_TASKS: usize = 256;
const MIN_RAM: usize = 175 * 65536;

pub struct Task {
    pub state: State,
    pub bus: Arc<Bus>,
    pub started: Instant,
    resume: Option<crate::Snapshot>,
    events: Sender<Event>,
}

struct Resume {
    prev: i64,
    state: State,
}

enum Event {
    Switch {
        next: i64,
        new: bool,
        resume: Option<Sender<Resume>>,
        cpu: Resume,
    },
    Done(Result<(), Error>),
}

// A retired task has no return address in the guest. Unwind its host stack
// to the task boundary just as wasm2rs does for a trap.
struct Retired;

impl Task {
    pub fn check_deadline(&mut self) {
        if self.bus.closed.load(Ordering::Acquire) {
            self.finish(Ok(()));
        }
        // Only the active task writes the kernel IRQ word. Host threads
        // publish pending work without borrowing linear memory.
        if self.bus.pending.load(Ordering::Acquire) {
            let irq = self.bus.irq.load(Ordering::Acquire);
            self.state.memory[irq] |= 1 << 6;
        }
        if self.bus.checkpoint.requested.swap(false, Ordering::AcqRel) {
            let irq = self.bus.irq.load(Ordering::Acquire);
            // The guest parks all runnable tasks before wasm_snapshot_point.
            self.state.memory[irq + 1] |= 0x09;
        }
    }

    pub fn finish(&self, result: Result<(), Error>) -> ! {
        let _ = self.events.send(Event::Done(result));
        resume_unwind(Box::new(Retired));
    }

    pub fn switch(&mut self, prev: i64, next: i64, new: bool, dead: bool) -> i64 {
        self.check_deadline();
        let (tx, rx) = channel();
        let event = Event::Switch {
            next,
            new,
            resume: (!dead).then_some(tx),
            cpu: Resume {
                prev,
                state: mem::take(&mut self.state),
            },
        };
        if self.events.send(event).is_err() || dead {
            resume_unwind(Box::new(Retired));
        }
        let Ok(cpu) = rx.recv() else {
            // Shutdown drops all outstanding resume senders.
            resume_unwind(Box::new(Retired));
        };
        self.state = cpu.state;
        cpu.prev
    }

    fn run(mut self, fork: Option<(i64, i64)>) {
        // Instance::new initializes data segments and clears BSS. Never
        // perform this initialization on RAM inherited from a running kernel.
        if let Some((prev, next)) = fork {
            let ram = mem::replace(&mut self.state.memory, vec![0; MIN_RAM]);
            let mut instance = Instance::new(Box::new(self));
            *instance.memory() = ram;
            instance.ret_from_fork(prev, next);
        } else {
            let bus = self.bus.clone();
            let resume = self.resume.take();
            let mut instance = Instance::new(Box::new(self));
            let irq = instance.wasm_host_irqs() as usize;
            bus.irq.store(irq, Ordering::Release);
            if let Some(snapshot) = resume {
                snapshot.load(instance.memory(), &bus);
                instance.memory()[irq..irq + 4].fill(0);
                instance.kw_resume();
            } else {
                instance._start();
            }
        }
    }

    fn worker(self, fork: Option<(i64, i64)>) {
        let events = self.events.clone();
        let error = match catch_unwind(AssertUnwindSafe(|| self.run(fork))) {
            Err(payload) if payload.is::<Retired>() => return,
            Err(payload) => payload
                .downcast_ref::<Wasm2RsTrap>()
                .copied()
                .map(Error::Trap)
                .unwrap_or(Error::Stopped),
            Ok(()) => Error::Stopped,
        };
        let _ = events.send(Event::Done(Err(error)));
    }
}

pub fn boot(
    bus: Arc<Bus>,
    ram: usize,
    verbose: bool,
    resume: Option<crate::Snapshot>,
) -> Result<(), Error> {
    let (tx, rx) = channel();
    let started = Instant::now();
    thread::scope(|scope| {
        let spawn = |state, fork, resume| {
            let task = Task {
                state,
                resume,
                bus: bus.clone(),
                started,
                events: tx.clone(),
            };
            thread::Builder::new()
                .stack_size(8 << 20)
                .spawn_scoped(scope, move || task.worker(fork))
        };
        spawn(
            State::new(ram, rust_linux_kernel::INITRD.to_vec(), verbose),
            None,
            resume,
        )?;
        let mut parked = HashMap::new();
        loop {
            match rx.recv().map_err(|_| Error::Stopped)? {
                Event::Done(result) => return result,
                Event::Switch {
                    next,
                    new,
                    resume,
                    cpu,
                } => {
                    if let Some(resume) = resume {
                        parked.insert(cpu.prev, resume);
                    }
                    if new {
                        if parked.len() >= MAX_TASKS {
                            return Err(Error::TaskLimit);
                        }
                        spawn(cpu.state, Some((cpu.prev, next)), None)?;
                    } else {
                        parked
                            .remove(&next)
                            .ok_or(Error::MissingTask(next))?
                            .send(cpu)
                            .map_err(|_| Error::Stopped)?;
                    }
                }
            }
        }
    })
}
