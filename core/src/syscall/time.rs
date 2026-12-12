//! Clocks and sleeping.

use crate::abi::{self, Packer, Timespec};
use crate::errno::Errno;
use crate::hal::Hal;
use crate::kernel::{Kernel, SysErr, SysResult};
use crate::task::{Block, Pid};

impl<H: Hal> Kernel<H> {
    /// The current value of clock `id` in nanoseconds.
    fn clock(&self, id: u64) -> Result<u64, Errno> {
        match id {
            abi::CLOCK_REALTIME | abi::CLOCK_REALTIME_COARSE => Ok(self.realtime_ns()),
            abi::CLOCK_MONOTONIC | abi::CLOCK_MONOTONIC_RAW | abi::CLOCK_MONOTONIC_COARSE | abi::CLOCK_BOOTTIME => Ok(self.hal.now_ns()),
            // CPU time is not accounted per task: the CPU-time clocks follow
            // the monotonic clock (an upper bound; see the limitations)
            abi::CLOCK_PROCESS_CPUTIME_ID | abi::CLOCK_THREAD_CPUTIME_ID => Ok(self.hal.now_ns()),
            _ => Err(Errno::EINVAL),
        }
    }

    pub(crate) fn sys_clock_gettime(&mut self, tid: Pid, id: u64, out: u64) -> SysResult {
        let now = self.clock(id)?;
        self.uwrite(tid, out, &Timespec::from_ns(now).to_bytes())?;
        Ok(0)
    }

    /// `clock_settime`: only the wall clock can be set. The machine's clock
    /// is left alone; the kernel remembers how far the wall clock is from it.
    pub(crate) fn sys_clock_settime(&mut self, tid: Pid, id: u64, new: u64) -> SysResult {
        if id != abi::CLOCK_REALTIME {
            return Err(Errno::EINVAL.into());
        }
        let b = self.uread(tid, new, 16)?;
        let ns = Timespec::from_bytes(b.as_slice().try_into().unwrap_or(&[0; 16])).to_ns().ok_or(Errno::EINVAL)?;
        let machine = self.hal.boot_epoch_ns() + self.hal.now_ns();
        self.wall_offset = i64::try_from(ns as i128 - machine as i128).map_err(|_| Errno::EINVAL)?;
        Ok(0)
    }

    pub(crate) fn sys_clock_getres(&mut self, tid: Pid, id: u64, out: u64) -> SysResult {
        self.clock(id)?;
        if out != 0 {
            self.uwrite(tid, out, &Timespec { sec: 0, nsec: 1 }.to_bytes())?;
        }
        Ok(0)
    }

    /// `nanosleep` and `clock_nanosleep`.
    pub(crate) fn sys_nanosleep(&mut self, tid: Pid, clock: u64, flags: u64, req: u64) -> SysResult {
        let now = self.clock(clock)?;
        let b = self.uread(tid, req, 16)?;
        let ns = Timespec::from_bytes(b.as_slice().try_into().unwrap_or(&[0; 16])).to_ns().ok_or(Errno::EINVAL)?;
        let delay = if flags & abi::TIMER_ABSTIME != 0 { ns.saturating_sub(now) } else { ns };
        if delay == 0 {
            return Ok(0);
        }
        // the scheduler completes the call with 0 at the deadline
        Err(SysErr::Block(Block::Sleep, Some(self.hal.now_ns().saturating_add(delay))))
    }

    pub(crate) fn sys_gettimeofday(&mut self, tid: Pid, tv: u64) -> SysResult {
        if tv != 0 {
            let t = Timespec::from_ns(self.realtime_ns());
            self.uwrite(tid, tv, &Packer::default().i64(t.sec).i64(t.nsec / 1000).done())?;
        }
        Ok(0)
    }

    pub(crate) fn sys_time(&mut self, tid: Pid, out: u64) -> SysResult {
        let secs = self.realtime_ns() / 1_000_000_000;
        if out != 0 {
            self.uwrite(tid, out, &secs.to_le_bytes())?;
        }
        Ok(secs)
    }
}
